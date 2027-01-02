//! Writes the gist cards ([`crate::gists`]): a cheap model (Haiku, one
//! `claude -p` per card) reads a session's first prompt, linked issues,
//! branch and latest answers (the host's [`ClientMsg::SessionDigest`]; a
//! Plan thread's issue drafts too) and writes two lines of intent and
//! some keywords.
//!
//! When: a session first seen (starting, or already running when Jarvis
//! starts: the backfill) gets its card after [`GistConfig::start_delay`];
//! it's written again when the session finishes a turn
//! (`NotifyKind::SessionDone`) or clearly changes direction (its title or
//! its issues change), at most every [`GistConfig::min_interval`]. An
//! ended session's card is kept, marked ended. Without a working `claude`
//! a plain card is made from the title, the first prompt and the branch
//! ([`fallback_card`]). Cards are written one at a time.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;
use vibe_client::jarvis::{DebugKind, GistCard, WorkKind, now_ms};
use vibe_proto::{
    ClientMsg, NotifyKind, ServerMsg, SessionDigest, SessionInfo, SessionKind, SessionStatus,
};

use crate::gists::{GistStore, words};
use crate::hosts::HostPool;
use crate::hub::{Hub, clip};

/// What the host pool tells the writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkSignal {
    /// A session as it is now (listed, created, updated).
    Seen {
        host: String,
        host_label: String,
        session: Box<SessionInfo>,
    },
    /// It finished a turn.
    Done { host: String, session_id: String },
    /// It ended (or vanished from the host's list).
    Ended { host: String, session_id: String },
}

/// The signal for `info` seen on `host`.
pub fn seen(host: &str, host_label: &str, info: SessionInfo) -> WorkSignal {
    if matches!(info.status, SessionStatus::Ended) {
        WorkSignal::Ended {
            host: host.into(),
            session_id: info.id,
        }
    } else {
        WorkSignal::Seen {
            host: host.into(),
            host_label: host_label.into(),
            session: Box::new(info),
        }
    }
}

/// The signals in a message `host` pushed.
pub fn signals_of(host: &str, host_label: &str, msg: &ServerMsg) -> Vec<WorkSignal> {
    match msg {
        ServerMsg::SessionUpdated(info) | ServerMsg::SessionCreated(info) => {
            vec![seen(host, host_label, info.clone())]
        }
        ServerMsg::Sessions(list) => list
            .iter()
            .map(|i| seen(host, host_label, i.clone()))
            .collect(),
        ServerMsg::NotificationPosted(n) if n.kind == NotifyKind::SessionDone => {
            crate::snapshot::linked_session(n.link.as_deref())
                .map(|id| WorkSignal::Done {
                    host: host.into(),
                    session_id: id,
                })
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

/// How cards are written.
#[derive(Debug, Clone)]
pub struct GistConfig {
    /// `--model` of the writer (an alias).
    pub model: String,
    /// A new session's card waits this long (for its first prompt and
    /// first answer to be there).
    pub start_delay: Duration,
    /// A refresh (turn done, direction change) waits this long, so a
    /// burst becomes one write.
    pub refresh_delay: Duration,
    /// At most one write per card this often.
    pub min_interval: Duration,
    /// Longest one write may take.
    pub timeout: Duration,
    /// More arguments for `claude` (tests).
    pub extra_args: Vec<String>,
}

impl Default for GistConfig {
    fn default() -> Self {
        Self {
            model: "haiku".into(),
            start_delay: Duration::from_secs(20),
            refresh_delay: Duration::from_secs(3),
            min_interval: Duration::from_secs(60),
            timeout: Duration::from_secs(90),
            extra_args: Vec::new(),
        }
    }
}

/// Which `claude` to run: `None` while not looked for yet, `Some(None)`
/// when it isn't installed.
pub type ClaudeFn = Arc<dyn Fn() -> Option<Option<PathBuf>> + Send + Sync>;

/// The writer's system prompt.
pub const WRITER_PROMPT: &str = "\
You write gist cards: tiny summaries of coding-agent sessions so a voice assistant can find \
them later by what they are about. Reply with one JSON object and nothing else.";

/// What the writer knows of a session.
#[derive(Debug, Clone)]
struct Known {
    host_label: String,
    info: SessionInfo,
}

/// Why a card is (re)written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    New,
    Backfill,
    TurnDone,
    DirectionChange,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Reason::New => "new session",
            Reason::Backfill => "already running",
            Reason::TurnDone => "turn done",
            Reason::DirectionChange => "changed direction",
        }
    }
}

type Key = (String, String);

pub struct GistWriter {
    cfg: GistConfig,
    store: Arc<GistStore>,
    pool: Arc<HostPool>,
    hub: Arc<Hub>,
    claude: ClaudeFn,
    /// Where `claude` runs (no project's CLAUDE.md).
    work_dir: PathBuf,
}

impl GistWriter {
    pub fn new(
        cfg: GistConfig,
        store: Arc<GistStore>,
        pool: Arc<HostPool>,
        hub: Arc<Hub>,
        claude: ClaudeFn,
        work_dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            store,
            pool,
            hub,
            claude,
            work_dir,
        })
    }

    /// Take `signals` until the pool is gone, writing cards as they fall
    /// due.
    pub async fn run(self: Arc<Self>, mut signals: UnboundedReceiver<WorkSignal>) {
        let mut known: HashMap<Key, Known> = HashMap::new();
        let mut due: HashMap<Key, (Instant, Reason)> = HashMap::new();
        let mut written: HashMap<Key, Instant> = HashMap::new();
        loop {
            let next = due.values().map(|(at, _)| *at).min();
            let wait = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                sig = signals.recv() => match sig {
                    Some(sig) => self.on_signal(sig, &mut known, &mut due, &written),
                    None => return,
                },
                _ = wait => {
                    let now = Instant::now();
                    let Some(key) = due
                        .iter()
                        .filter(|(_, (at, _))| *at <= now)
                        .min_by_key(|(_, (at, _))| *at)
                        .map(|(k, _)| k.clone())
                    else {
                        continue;
                    };
                    let (_, reason) = due.remove(&key).expect("due");
                    let Some(k) = known.get(&key).cloned() else {
                        continue;
                    };
                    match (self.claude)() {
                        // Not looked for yet: try again in a moment.
                        None => {
                            due.insert(key, (now + Duration::from_secs(2), reason));
                            continue;
                        }
                        Some(claude) => {
                            self.write(&key.0, &k, reason, claude).await;
                            written.insert(key, Instant::now());
                        }
                    }
                }
            }
        }
    }

    fn on_signal(
        &self,
        sig: WorkSignal,
        known: &mut HashMap<Key, Known>,
        due: &mut HashMap<Key, (Instant, Reason)>,
        written: &HashMap<Key, Instant>,
    ) {
        let now = Instant::now();
        // A refresh waits for `refresh_delay`, and for `min_interval`
        // since the last write.
        let refresh_at = |key: &Key| {
            let at = now + self.cfg.refresh_delay;
            match written.get(key) {
                Some(w) => at.max(*w + self.cfg.min_interval),
                None => at,
            }
        };
        match sig {
            WorkSignal::Seen {
                host,
                host_label,
                session,
            } => {
                let key = (host.clone(), session.id.clone());
                let before = known.insert(
                    key.clone(),
                    Known {
                        host_label,
                        info: (*session).clone(),
                    },
                );
                if due.contains_key(&key) {
                    return;
                }
                let card = self.store.get(&host, &session.id);
                match (&before, &card) {
                    (None, None) => {
                        let reason = if matches!(session.status, SessionStatus::Starting) {
                            Reason::New
                        } else {
                            Reason::Backfill
                        };
                        due.insert(key, (now + self.cfg.start_delay, reason));
                    }
                    (_, Some(c)) if changed_direction(c, &session) => {
                        let at = refresh_at(&key);
                        due.insert(key, (at, Reason::DirectionChange));
                    }
                    // A turn ended (Plan threads post no "done"
                    // notification: this is how theirs is seen).
                    (Some(b), Some(_)) if turn_ended(&b.info.status, &session.status) => {
                        let at = refresh_at(&key);
                        due.insert(key, (at, Reason::TurnDone));
                    }
                    _ => {}
                }
            }
            WorkSignal::Done { host, session_id } => {
                let key = (host, session_id);
                if !known.contains_key(&key) {
                    return;
                }
                let at = refresh_at(&key);
                let entry = due.entry(key).or_insert((at, Reason::TurnDone));
                entry.0 = entry.0.max(at);
            }
            WorkSignal::Ended { host, session_id } => {
                let key = (host.clone(), session_id.clone());
                due.remove(&key);
                known.remove(&key);
                if self.store.mark_ended(&host, &session_id) {
                    self.hub.debug(
                        DebugKind::Gist,
                        &format!(
                            "card of {} marked ended",
                            crate::context::short_id(&session_id)
                        ),
                        "",
                    );
                }
            }
        }
    }

    /// Write the card of `k` on `host` now.
    async fn write(&self, host: &str, k: &Known, reason: Reason, claude: Option<PathBuf>) {
        let digest = self.digest(host, &k.info).await;
        let drafts = self.drafts(host, &k.info).await;
        let input = CardInput {
            host: host.to_string(),
            host_label: k.host_label.clone(),
            info: k.info.clone(),
            project: self.project_name(host, &k.info.project_id),
            digest,
            drafts,
        };
        let (card, how) = match claude {
            Some(claude) => match self.ask_model(&claude, &input).await {
                Ok(card) => (card, format!("by {}", self.cfg.model)),
                Err(e) => (
                    fallback_card(&input),
                    format!("plain card ({} failed: {e})", self.cfg.model),
                ),
            },
            None => (
                fallback_card(&input),
                "plain card (Claude Code isn't installed)".into(),
            ),
        };
        let line = format!(
            "card for {} \"{}\" ({}), {how}",
            card.kind.noun(),
            display_name(&card),
            reason.text()
        );
        let detail = format!("{}\nkeywords: {}", card.intent, card.keywords.join(", "));
        match self.store.put(card) {
            Ok(()) => self.hub.debug(DebugKind::Gist, &line, &detail),
            Err(e) => self.hub.debug(
                DebugKind::Gist,
                &format!("couldn't save the {line}"),
                &e.to_string(),
            ),
        }
    }

    fn project_name(&self, host: &str, project_id: &str) -> String {
        self.pool
            .hosts()
            .into_iter()
            .find(|s| s.spec.key == host)
            .and_then(|s| {
                s.lock()
                    .projects
                    .iter()
                    .find(|p| p.id == project_id)
                    .map(|p| p.name.clone())
            })
            .unwrap_or_else(|| project_id.to_string())
    }

    async fn digest(&self, host: &str, info: &SessionInfo) -> SessionDigest {
        let Some(slot) = self.pool.hosts().into_iter().find(|s| s.spec.key == host) else {
            return SessionDigest::default();
        };
        match slot
            .request(ClientMsg::SessionDigest {
                session_id: info.id.clone(),
            })
            .await
        {
            Ok(ServerMsg::SessionDigest(d)) => *d,
            Ok(_) | Err(_) => SessionDigest::default(),
        }
    }

    /// A Plan thread's issue drafts (titles).
    async fn drafts(&self, host: &str, info: &SessionInfo) -> Vec<String> {
        if info.kind != SessionKind::Plan {
            return Vec::new();
        }
        let Some(slot) = self.pool.hosts().into_iter().find(|s| s.spec.key == host) else {
            return Vec::new();
        };
        match slot
            .request(ClientMsg::GetPlan {
                thread_id: info.id.clone(),
            })
            .await
        {
            Ok(ServerMsg::Plan(p)) => p.drafts.iter().map(|d| d.title.clone()).collect(),
            _ => Vec::new(),
        }
    }

    /// One `claude -p` for the card.
    async fn ask_model(
        &self,
        claude: &std::path::Path,
        input: &CardInput,
    ) -> Result<GistCard, String> {
        std::fs::create_dir_all(&self.work_dir).map_err(|e| e.to_string())?;
        let mut cmd = tokio::process::Command::new(claude);
        cmd.args(writer_args(&self.cfg))
            .current_dir(&self.work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for k in vibe_core::agent_env::PARENT_SESSION_ENV {
            cmd.env_remove(k);
        }
        for k in ["VIBE_HOOK_SOCK", "VIBE_HOOK_TOKEN", "VIBE_SESSION_ID"] {
            cmd.env_remove(k);
        }
        #[cfg(windows)]
        cmd.creation_flags(vibe_transport::CREATE_NO_WINDOW);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let prompt = card_prompt(input);
        let mut stdin = child.stdin.take().expect("piped");
        let run = async move {
            stdin.write_all(prompt.as_bytes()).await?;
            drop(stdin);
            child.wait_with_output().await
        };
        let out = match tokio::time::timeout(self.cfg.timeout, run).await {
            Err(_) => return Err(format!("no answer within {}s", self.cfg.timeout.as_secs())),
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(o)) => o,
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() && stdout.trim().is_empty() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(clip(&format!("{}: {}", out.status, stderr.trim()), 300));
        }
        let mut card = parse_reply(&stdout)
            .ok_or_else(|| format!("unreadable answer: {}", clip(stdout.trim(), 200)))?;
        fill(&mut card, input);
        card.written_by = self.cfg.model.clone();
        Ok(card)
    }
}

/// `claude`'s arguments for one card (the prompt goes on stdin).
pub fn writer_args(cfg: &GistConfig) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--model".into(),
        cfg.model.clone(),
        "--output-format".into(),
        "json".into(),
        "--no-session-persistence".into(),
        "--setting-sources".into(),
        String::new(),
        "--disable-slash-commands".into(),
        "--strict-mcp-config".into(),
        "--tools=".into(),
        "--system-prompt".into(),
        WRITER_PROMPT.into(),
    ];
    args.extend(cfg.extra_args.iter().cloned());
    args
}

/// Everything a card is written from.
#[derive(Debug, Clone)]
pub struct CardInput {
    pub host: String,
    pub host_label: String,
    pub info: SessionInfo,
    /// The project's name.
    pub project: String,
    pub digest: SessionDigest,
    /// A Plan thread's issue draft titles.
    pub drafts: Vec<String>,
}

/// What kind of work `info` is.
pub fn kind_of(info: &SessionInfo) -> WorkKind {
    match info.kind {
        SessionKind::Plan => WorkKind::PlanThread,
        SessionKind::Spike { .. } => WorkKind::Spike,
        _ => WorkKind::Session,
    }
}

/// The session's title when it has one.
fn title_of(info: &SessionInfo) -> String {
    info.title
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

/// What to call a card's work: its title, else the first line of its
/// intent, else its branch.
pub fn display_name(c: &GistCard) -> String {
    if !c.title.trim().is_empty() {
        return c.title.trim().to_string();
    }
    match c.intent.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(l) => clip(l.trim_end_matches('.'), 80),
        None => c.branch.clone(),
    }
}

/// The title or issues moved on since the card was written.
fn changed_direction(card: &GistCard, info: &SessionInfo) -> bool {
    card.ended || card.title != title_of(info) || card.issues != info.issues
}

/// `before` → `now` is the end of a turn (working, then idle or waiting).
fn turn_ended(before: &SessionStatus, now: &SessionStatus) -> bool {
    matches!(before, SessionStatus::Working)
        && matches!(
            now,
            SessionStatus::Idle | SessionStatus::Standby { .. } | SessionStatus::NeedsInput
        )
}

/// The prompt for the writer.
pub fn card_prompt(i: &CardInput) -> String {
    let mut p = String::from(
        "Write the gist card of this piece of work.\n\
         Reply with JSON only: {\"intent\": \"<line 1>\\n<line 2>\", \"keywords\": [\"...\"]}\n\
         - intent: two short lines (at most 90 characters each): what it is for, then where it \
         stands now.\n\
         - keywords: 5 to 12 lowercase words someone might use to mean it: names of characters, \
         people, features, files, tools, the project, the area of the code.\n\n",
    );
    p.push_str(&format!("Kind: {}\n", kind_of(&i.info).noun()));
    p.push_str(&format!("Session: {}\n", i.info.id));
    p.push_str(&format!("Project: {}\n", i.project));
    p.push_str(&format!("Title: {}\n", title_of(&i.info)));
    p.push_str(&format!("Branch: {}\n", i.info.branch));
    if !i.info.issues.is_empty() {
        let refs: Vec<String> = i.info.issues.iter().map(|n| format!("#{n}")).collect();
        p.push_str(&format!("Issues: {}\n", refs.join(", ")));
    }
    if !i.drafts.is_empty() {
        p.push_str(&format!("Issue drafts: {}\n", i.drafts.join("; ")));
    }
    p.push_str(&format!(
        "Status: {}\n",
        crate::snapshot::status_text(&i.info.status)
    ));
    p.push_str("First prompt:\n");
    p.push_str(
        i.digest
            .first_prompt
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("(none yet)"),
    );
    p.push_str("\n\nRecent messages (oldest first):\n");
    if i.digest.recent.is_empty() {
        p.push_str("(none yet)\n");
    }
    for l in &i.digest.recent {
        p.push_str(if l.user { "User: " } else { "Agent: " });
        p.push_str(&clip(l.text.trim(), 600).replace('\n', " "));
        p.push('\n');
    }
    p
}

/// The card in the writer's answer (`claude -p --output-format json`:
/// its `result`; or the bare text), fences and chatter around the JSON
/// object allowed.
pub fn parse_reply(stdout: &str) -> Option<GistCard> {
    let text = match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(v) if v.get("type").and_then(Value::as_str) == Some("result") => {
            if v["is_error"].as_bool() == Some(true) {
                return None;
            }
            v["result"].as_str()?.to_string()
        }
        _ => stdout.to_string(),
    };
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let v: Value = serde_json::from_str(text.get(start..=end)?).ok()?;
    let intent = v["intent"].as_str()?.trim();
    if intent.is_empty() {
        return None;
    }
    let intent: Vec<String> = intent
        .lines()
        .map(|l| clip(l.trim(), 160))
        .filter(|l| !l.is_empty())
        .take(2)
        .collect();
    let mut keywords: Vec<String> = Vec::new();
    for k in v["keywords"].as_array().into_iter().flatten() {
        if let Some(k) = k.as_str().map(|k| k.trim().to_lowercase())
            && !k.is_empty()
            && !keywords.contains(&k)
            && keywords.len() < 16
        {
            keywords.push(clip(&k, 40));
        }
    }
    Some(GistCard {
        intent: intent.join("\n"),
        keywords,
        ..Default::default()
    })
}

/// The session's own fields on `card`.
fn fill(card: &mut GistCard, i: &CardInput) {
    card.host = i.host.clone();
    card.host_label = i.host_label.clone();
    card.session_id = i.info.id.clone();
    card.kind = kind_of(&i.info);
    card.project_id = i.info.project_id.clone();
    card.title = title_of(&i.info);
    card.branch = i.info.branch.clone();
    card.issues = i.info.issues.clone();
    card.updated_ms = now_ms();
    card.ended = false;
}

/// A card without a model: the title or first prompt, the latest answer,
/// and words of the title, prompt and drafts.
pub fn fallback_card(i: &CardInput) -> GistCard {
    let first = i.digest.first_prompt.as_deref().unwrap_or_default();
    let title = title_of(&i.info);
    let line1 = if !title.is_empty() {
        title.clone()
    } else if let Some(l) = first.lines().map(str::trim).find(|l| !l.is_empty()) {
        clip(l, 90)
    } else {
        format!("Work on {}", i.info.branch)
    };
    let line2 = i
        .digest
        .recent
        .iter()
        .rev()
        .find(|l| !l.user)
        .and_then(|l| l.text.lines().map(str::trim).find(|x| !x.is_empty()))
        .map(|l| format!("Latest: {}", clip(l, 90)))
        .unwrap_or_else(|| crate::snapshot::status_text(&i.info.status));
    let mut keywords: Vec<String> = Vec::new();
    let source = format!("{title} {first} {} {}", i.drafts.join(" "), i.project);
    for w in words(&source) {
        if w.len() >= 3 && !keywords.contains(&w) && keywords.len() < 12 {
            keywords.push(w);
        }
    }
    let mut card = GistCard {
        intent: format!("{line1}\n{line2}"),
        keywords,
        written_by: "fallback".into(),
        ..Default::default()
    };
    fill(&mut card, i);
    card
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::tests::session;
    use vibe_proto::DigestLine;

    fn input() -> CardInput {
        let mut info = session("s1", "", SessionStatus::Working);
        info.title = None;
        info.issues = vec![42];
        CardInput {
            host: "devbox".into(),
            host_label: "server-1".into(),
            info,
            project: "AOS-Godot".into(),
            digest: SessionDigest {
                session_id: "s1".into(),
                first_prompt: Some("Write Dale's tavern dialogue\nMake it grumpy.".into()),
                recent: vec![
                    DigestLine {
                        user: false,
                        text: "Wrote 12 lines for Dale.".into(),
                    },
                    DigestLine {
                        user: true,
                        text: "great".into(),
                    },
                ],
            },
            drafts: vec![],
        }
    }

    #[test]
    fn the_prompt_has_what_the_card_is_written_from() {
        let p = card_prompt(&input());
        assert!(
            p.contains("Kind: session\nSession: s1\nProject: AOS-Godot\n"),
            "{p}"
        );
        assert!(p.contains("Branch: vibe/s1\nIssues: #42\n"), "{p}");
        assert!(
            p.contains("First prompt:\nWrite Dale's tavern dialogue"),
            "{p}"
        );
        assert!(
            p.contains("Agent: Wrote 12 lines for Dale.\nUser: great\n"),
            "{p}"
        );
    }

    #[test]
    fn replies_are_read_from_claude_json_or_plain_text() {
        let json = serde_json::json!({
            "type": "result",
            "is_error": false,
            "result": "```json\n{\"intent\": \"Dale's tavern dialogue.\\nDrafted, being polished.\", \"keywords\": [\"Dale\", \"dialogue\", \"dale\", \"tavern\"]}\n```"
        })
        .to_string();
        let c = parse_reply(&json).unwrap();
        assert_eq!(
            c.intent,
            "Dale's tavern dialogue.\nDrafted, being polished."
        );
        assert_eq!(c.keywords, ["dale", "dialogue", "tavern"]);
        assert!(parse_reply(r#"{"intent": "x", "keywords": []}"#).is_some());
        assert!(parse_reply(r#"{"type":"result","is_error":true,"result":"limit"}"#).is_none());
        assert!(parse_reply("no json here").is_none());
        assert!(parse_reply(r#"{"intent": "", "keywords": ["a"]}"#).is_none());
    }

    #[test]
    fn a_fallback_card_comes_from_the_prompt_and_the_latest_answer() {
        let c = fallback_card(&input());
        assert_eq!(
            c.intent,
            "Write Dale's tavern dialogue\nLatest: Wrote 12 lines for Dale."
        );
        assert!(c.keywords.contains(&"dale".to_string()), "{:?}", c.keywords);
        assert!(c.keywords.contains(&"tavern".to_string()));
        assert!(
            !c.keywords.contains(&"write".to_string()),
            "{:?}",
            c.keywords
        );
        assert_eq!(c.written_by, "fallback");
        assert_eq!((c.host.as_str(), c.session_id.as_str()), ("devbox", "s1"));
        assert_eq!(c.issues, [42]);
    }

    #[test]
    fn signals_from_pushed_messages() {
        let info = session("s1", "Dale", SessionStatus::Working);
        let s = signals_of("h", "H", &ServerMsg::SessionUpdated(info.clone()));
        assert!(matches!(&s[..], [WorkSignal::Seen { session, .. }] if session.id == "s1"));
        let mut ended = info;
        ended.status = SessionStatus::Ended;
        let s = signals_of("h", "H", &ServerMsg::SessionUpdated(ended));
        assert_eq!(
            s,
            [WorkSignal::Ended {
                host: "h".into(),
                session_id: "s1".into()
            }]
        );
        // A SessionDone notification linking the session: its turn is done.
        let note = |kind| {
            ServerMsg::NotificationPosted(Box::new(vibe_proto::Notification {
                id: "n".into(),
                at: 1,
                host: "h".into(),
                project_id: None,
                kind,
                title: "Dale".into(),
                body: "Finished its turn".into(),
                link: Some("vibe://session/s1".into()),
                priority: vibe_proto::NotifyPriority::Normal,
                read: false,
            }))
        };
        assert_eq!(
            signals_of("h", "H", &note(NotifyKind::SessionDone)),
            [WorkSignal::Done {
                host: "h".into(),
                session_id: "s1".into()
            }]
        );
        assert!(signals_of("h", "H", &note(NotifyKind::SessionInput)).is_empty());
    }
}
