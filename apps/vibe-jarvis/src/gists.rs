//! Gist cards ([`GistCard`]): what each session and Plan thread is about,
//! kept on this PC so Jarvis can find "the Dale work" without knowing any
//! session's name. One JSON file per card,
//! `<jarvis dir>/gists/<host>/<session>.json` (`%LOCALAPPDATA%\Vibe
//! IDE\jarvis\gists\...` on Windows), keyed by host and session id. Cards
//! of ended sessions are kept, marked ended. Never stored on the hosts.
//!
//! [`GistStore`] is the store; [`crate::gist_writer`] writes the cards,
//! [`crate::work`] searches them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use vibe_client::jarvis::GistCard;

/// The cards folder under Jarvis's folder ([`crate::app::default_work_dir`]).
pub fn default_dir() -> PathBuf {
    crate::app::default_work_dir().join("gists")
}

/// `s` as a file or folder name on every OS: ASCII letters, digits, `-`,
/// `_` and `.` kept, everything else (`:` of `wsl:Ubuntu`, slashes) `_`.
pub fn safe_name(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    match out.trim_matches('.') {
        "" => "_".into(),
        _ => out,
    }
}

/// Words that never tell one piece of work from another ("how we doing
/// on the Dale work?" is about "dale").
pub const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "an", "and", "any", "are", "as", "at", "be", "been",
    "boss", "but", "by", "can", "could", "did", "do", "does", "doing", "done", "for", "from",
    "going", "got", "had", "has", "have", "he", "her", "him", "his", "how", "i", "if", "in",
    "into", "is", "it", "its", "it's", "jarvis", "just", "let", "like", "make", "me", "my", "new",
    "no", "not", "now", "of", "off", "on", "one", "or", "our", "out", "please", "session",
    "sessions", "she", "so", "some", "stuff", "that", "the", "their", "them", "then", "there",
    "these", "they", "thing", "things", "this", "those", "thread", "to", "up", "us", "was", "we",
    "were", "what", "what's", "whats", "when", "where", "which", "who", "why", "will", "with",
    "work", "working", "would", "write", "you", "your",
];

/// The words of `text` worth matching on: lowercase, split on anything
/// but letters, digits and `'`, possessives and plurals folded ("Dale's"
/// and "dales" are "dale"), [`STOPWORDS`] and one-letter words dropped.
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !(c.is_alphanumeric() || c == '\'')) {
        let w = raw.trim_matches('\'').to_lowercase();
        if w.chars().count() < 2 || STOPWORDS.contains(&w.as_str()) {
            continue;
        }
        let w = stem(&w);
        if w.chars().count() >= 2 && !STOPWORDS.contains(&w.as_str()) {
            out.push(w);
        }
    }
    out
}

/// `dale's` → `dale`, `sprites` → `sprite` (not `class` or `bus`).
pub fn stem(w: &str) -> String {
    let w = w.strip_suffix("'s").unwrap_or(w);
    if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") {
        w[..w.len() - 1].to_string()
    } else {
        w.to_string()
    }
}

/// Every card, in memory and on disk.
pub struct GistStore {
    dir: PathBuf,
    /// By (host key, session id).
    cards: Mutex<BTreeMap<(String, String), GistCard>>,
}

impl GistStore {
    /// The store in `dir`, with every card already there loaded (files that
    /// don't read as a card are skipped).
    pub fn open(dir: PathBuf) -> Self {
        let mut cards = BTreeMap::new();
        for host in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(files) = std::fs::read_dir(host.path()) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                if p.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                match std::fs::read(&p)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<GistCard>(&b).ok())
                {
                    Some(c) if !c.session_id.is_empty() => {
                        cards.insert((c.host.clone(), c.session_id.clone()), c);
                    }
                    _ => log::warn!("gists: skipping {}", p.display()),
                }
            }
        }
        log::info!("gists: {} card(s) in {}", cards.len(), dir.display());
        Self {
            dir,
            cards: Mutex::new(cards),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String), GistCard>> {
        self.cards.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file of the card for `session` on `host`.
    pub fn path_of(&self, host: &str, session: &str) -> PathBuf {
        self.dir
            .join(safe_name(host))
            .join(format!("{}.json", safe_name(session)))
    }

    pub fn get(&self, host: &str, session: &str) -> Option<GistCard> {
        self.lock()
            .get(&(host.to_string(), session.to_string()))
            .cloned()
    }

    /// The card of `session` on `host`, else on any host (session ids are
    /// UUIDs: the same id on two hosts is one session seen twice).
    pub fn find(&self, host: Option<&str>, session: &str) -> Option<GistCard> {
        if let Some(h) = host
            && let Some(c) = self.get(h, session)
        {
            return Some(c);
        }
        self.lock()
            .values()
            .find(|c| c.session_id == session)
            .cloned()
    }

    /// Every card (by host, then session id).
    pub fn all(&self) -> Vec<GistCard> {
        self.lock().values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Keep `card` (replacing the one of its session), on disk too.
    pub fn put(&self, card: GistCard) -> std::io::Result<()> {
        let path = self.path_of(&card.host, &card.session_id);
        write_atomic(&path, &serde_json::to_vec_pretty(&card)?)?;
        self.lock()
            .insert((card.host.clone(), card.session_id.clone()), card);
        Ok(())
    }

    /// Mark the card of `session` on `host` ended (kept). False when there
    /// is none or it already was.
    pub fn mark_ended(&self, host: &str, session: &str) -> bool {
        let Some(mut card) = self.get(host, session) else {
            return false;
        };
        if card.ended {
            return false;
        }
        card.ended = true;
        if let Err(e) = self.put(card) {
            log::warn!("gists: marking {session} ended: {e}");
        }
        true
    }
}

/// Write `bytes` to `path` through a temp file and a rename, so a crash
/// never leaves half a card.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use vibe_client::jarvis::WorkKind;

    pub(crate) fn card(host: &str, id: &str, title: &str) -> GistCard {
        GistCard {
            host: host.into(),
            host_label: host.into(),
            session_id: id.into(),
            kind: WorkKind::Session,
            project_id: "aos-godot".into(),
            title: title.into(),
            branch: format!("vibe/{id}"),
            intent: format!("{title}.\nGoing well."),
            keywords: vec!["dale".into()],
            written_by: "haiku".into(),
            updated_ms: 1,
            ..Default::default()
        }
    }

    #[test]
    fn cards_are_kept_on_disk_by_host_and_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = GistStore::open(dir.path().join("gists"));
        assert!(store.is_empty());
        store
            .put(card("wsl:Ubuntu", "s1", "Dale dialogue"))
            .unwrap();
        store.put(card("devbox", "s2", "Dale sprite")).unwrap();
        // Replaced, not added.
        store.put(card("devbox", "s2", "Dale sprite v2")).unwrap();
        assert_eq!(store.len(), 2);
        assert!(dir.path().join("gists/wsl_Ubuntu/s1.json").is_file());
        assert!(!dir.path().join("gists/devbox/s2.json.tmp").exists());

        assert!(store.mark_ended("devbox", "s2"));
        assert!(!store.mark_ended("devbox", "s2"));
        assert!(!store.mark_ended("devbox", "nope"));

        // A junk file is skipped on load.
        std::fs::write(dir.path().join("gists/devbox/junk.json"), b"{not json").unwrap();
        let again = GistStore::open(dir.path().join("gists"));
        assert_eq!(again.len(), 2);
        let s2 = again.get("devbox", "s2").unwrap();
        assert_eq!(s2.title, "Dale sprite v2");
        assert!(s2.ended);
        assert_eq!(again.find(None, "s1").unwrap().host, "wsl:Ubuntu");
        assert_eq!(again.find(Some("other"), "s1").unwrap().host, "wsl:Ubuntu");
        assert!(again.find(None, "s3").is_none());
    }

    #[test]
    fn words_worth_matching() {
        assert_eq!(words("How we doing on the Dale work?"), ["dale"]);
        assert_eq!(
            words("Dale's sprites, the class bus & CI-fixes"),
            ["dale", "sprite", "class", "bus", "ci", "fixe"]
        );
        assert_eq!(words("#209 jarvis gist"), ["209", "gist"]);
    }

    #[test]
    fn names_are_safe_everywhere() {
        assert_eq!(safe_name("wsl:Ubuntu"), "wsl_Ubuntu");
        assert_eq!(safe_name("../x"), ".._x");
        assert_eq!(safe_name(".."), "_");
        assert_eq!(safe_name("a b/c"), "a_b_c");
    }
}
