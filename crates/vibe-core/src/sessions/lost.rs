//! Lost sessions (issue #197): sessions no longer in `sessions.json` (a
//! lost state file, an old daemon that dropped them) whose work is still
//! on disk, found by [`SessionManager::find_lost`].
//!
//! A session leaves three traces, all named by its id:
//!
//! - its worktree folder, `<worktrees root>/<project>/<id>` or
//!   `<repo parent>/.vibe-worktrees/<project>/<id>` ([`worktree_dir`]);
//! - its registration in the repository (`git worktree list`), on its
//!   `vibe/<id8>` branch;
//! - Claude's transcript of it,
//!   `<transcript root>/<encoded worktree path>/<id>.jsonl` (Claude runs
//!   with `--session-id <id>`).
//!
//! Ids already listed or archived are not lost.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use uuid::Uuid;
use vibe_git::WorktreeEntry;
use vibe_proto::LostSession;

use super::*;

/// Lines of a transcript read for its first prompt.
const TITLE_SCAN_LINES: usize = 500;

/// Claude Code's folder name, under its transcript root, for the
/// conversations run in `cwd`: every character but ASCII letters and
/// digits becomes `-` (`/home/a/.x` → `-home-a--x`).
pub fn claude_project_dir_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// `s` if it is a session id as vibed writes them (a lowercase,
/// hyphenated UUID).
fn session_id(s: &str) -> Option<String> {
    let u = Uuid::parse_str(s).ok()?;
    let canonical = u.hyphenated().to_string();
    (canonical == s).then_some(canonical)
}

/// What is left of one lost session.
#[derive(Debug, Clone, Default)]
pub(super) struct Candidate {
    pub(super) id: String,
    /// Its worktree folder, when it still exists.
    pub(super) folder: Option<PathBuf>,
    /// Its registration in the repository.
    pub(super) registered: Option<WorktreeEntry>,
    /// Its branch, when there is one.
    pub(super) branch: Option<String>,
    /// Its Claude transcript.
    pub(super) transcript: Option<PathBuf>,
    pub(super) needs_repair: bool,
}

fn mtime(p: &Path) -> Option<i64> {
    let t = fs::metadata(p).ok()?.modified().ok()?;
    t.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// The first prompt of `transcript`, cut like a chat title.
fn transcript_title(transcript: &Path) -> Option<String> {
    let file = fs::File::open(transcript).ok()?;
    let lines: Vec<String> = BufReader::new(file)
        .lines()
        .take(TITLE_SCAN_LINES)
        .map_while(std::io::Result::ok)
        .collect();
    let prompt = vibe_agent::chat::first_user_prompt(lines.iter().map(String::as_str))?;
    first_line_title(&[ContentBlock::Text(prompt)])
}

/// The candidate for `id`, added when new.
fn entry<'a>(found: &'a mut BTreeMap<String, Candidate>, id: &str) -> &'a mut Candidate {
    found.entry(id.to_string()).or_insert_with(|| Candidate {
        id: id.to_string(),
        ..Candidate::default()
    })
}

/// A folder is (or was) a git worktree: it has a `.git` file or folder.
fn has_git_link(dir: &Path) -> bool {
    dir.join(".git").exists()
}

impl SessionManager {
    /// The folders `project_id`'s session worktrees are put in
    /// ([`worktree_dir`]): `<worktrees root>/<project>` and, next to the
    /// project, `.vibe-worktrees/<project>`.
    fn worktree_parents(&self, project_id: &str, repo: &Path) -> Vec<PathBuf> {
        let mut out = vec![self.config.worktrees_root().join(project_id)];
        if let Some(parent) = repo.parent().filter(|p| !p.as_os_str().is_empty()) {
            let next_to = parent.join(EXTERNAL_WORKTREES_DIR).join(project_id);
            if !out.contains(&next_to) {
                out.push(next_to);
            }
        }
        out
    }

    /// Ids listed or archived (of any project).
    fn known_ids(&self) -> BTreeSet<String> {
        let mut ids: BTreeSet<String> = self.lock().keys().cloned().collect();
        let _guard = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        match load_archive(&self.config.state_dir.join(ARCHIVE_FILE)) {
            Ok(file) => ids.extend(file.sessions.into_iter().map(|r| r.id)),
            Err(e) => eprintln!("vibe-core: lost sessions: archive not read: {e}"),
        }
        ids
    }

    /// Everything left of `project_id`'s lost sessions, by id.
    pub(super) fn lost_candidates(&self, project_id: &str) -> Result<Vec<Candidate>> {
        let repo = self.projects.path_of(project_id)?;
        let parents = self.worktree_parents(project_id, &repo);
        let mut found: BTreeMap<String, Candidate> = BTreeMap::new();

        // Worktree folders named by a session id.
        for parent in &parents {
            let Ok(dir) = fs::read_dir(parent) else {
                continue;
            };
            for d in dir.flatten() {
                let path = d.path();
                if let Some(id) = d.file_name().to_str().and_then(session_id)
                    && path.is_dir()
                {
                    entry(&mut found, &id).folder = Some(path);
                }
            }
        }

        // Worktrees the repository knows, in those folders or on a
        // `vibe/*` branch.
        match self.git.list_worktrees(&repo) {
            Ok(list) => {
                for w in list.into_iter().skip(1) {
                    let Some(id) = w
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(session_id)
                    else {
                        continue;
                    };
                    let ours = w.branch.as_deref().is_some_and(|b| b.starts_with("vibe/"))
                        || w.path
                            .parent()
                            .is_some_and(|p| parents.iter().any(|q| q == p));
                    if !ours {
                        continue;
                    }
                    let c = entry(&mut found, &id);
                    if c.folder.is_none() && w.path.is_dir() {
                        c.folder = Some(w.path.clone());
                    }
                    c.registered = Some(w);
                }
            }
            Err(e) => {
                eprintln!("vibe-core: lost sessions of {project_id}: git worktree list failed: {e}")
            }
        }

        // Claude transcripts of worktrees in those folders.
        if let Some(root) = self.transcript_root() {
            let prefixes: Vec<String> = parents
                .iter()
                .map(|p| format!("{}-", claude_project_dir_name(p)))
                .collect();
            if let Ok(dir) = fs::read_dir(&root) {
                for d in dir.flatten() {
                    let Some(name) = d.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    for prefix in &prefixes {
                        let Some(id) = name.strip_prefix(prefix.as_str()).and_then(session_id)
                        else {
                            continue;
                        };
                        let t = d.path().join(format!("{id}.jsonl"));
                        if t.is_file() {
                            entry(&mut found, &id).transcript = Some(t);
                        }
                    }
                }
            }
        }

        let known = self.known_ids();
        let mut out = Vec::new();
        for (id, mut c) in found {
            if known.contains(&id) {
                continue;
            }
            // A leftover folder that never was (or no longer is) a worktree
            // is no session's, unless something else is left of it.
            if let Some(f) = &c.folder
                && !has_git_link(f)
                && c.registered.is_none()
                && c.transcript.is_none()
            {
                continue;
            }
            if c.transcript.is_none() {
                c.transcript = self.find_transcript(&id);
            }
            c.branch = c
                .registered
                .as_ref()
                .and_then(|w| w.branch.clone())
                .or_else(|| {
                    c.folder
                        .as_ref()
                        .filter(|f| has_git_link(f))
                        .and_then(|f| self.git.current_branch(f).ok().flatten())
                })
                .or_else(|| {
                    let b = format!("vibe/{}", &id[..8]);
                    self.git
                        .rev_parse(&repo, &format!("refs/heads/{b}"))
                        .is_ok()
                        .then_some(b)
                });
            c.needs_repair = c.folder.as_ref().is_some_and(|f| {
                has_git_link(f)
                    && (c.registered.as_ref().is_none_or(|w| w.prunable) || !self.git.is_repo(f))
            });
            out.push(c);
        }
        Ok(out)
    }

    /// Sessions of `project_id` that are neither listed nor archived but
    /// left a worktree, a branch or a Claude transcript behind (see
    /// [`recover`](Self::recover)), the most recently active first.
    pub fn find_lost(&self, project_id: &str) -> Result<Vec<LostSession>> {
        let repo = self.projects.path_of(project_id)?;
        let default = self.git.default_branch(&repo).ok();
        let mut out: Vec<LostSession> = self
            .lost_candidates(project_id)?
            .into_iter()
            .map(|c| {
                let unpushed = c.branch.as_deref().map_or(0, |b| {
                    let upstream = format!("{b}@{{upstream}}");
                    let from = match self.git.rev_parse(&repo, &upstream) {
                        Ok(_) => Some(upstream),
                        Err(_) => default.clone(),
                    };
                    from.and_then(|f| self.git.count_commits(&repo, &f, b).ok())
                        .unwrap_or(0)
                });
                LostSession {
                    last_active: c
                        .transcript
                        .as_deref()
                        .and_then(mtime)
                        .or_else(|| c.folder.as_deref().and_then(mtime)),
                    title: c.transcript.as_deref().and_then(transcript_title),
                    has_transcript: c.transcript.is_some(),
                    worktree_path: c.folder.as_ref().map(|f| f.display().to_string()),
                    branch: c.branch,
                    unpushed,
                    needs_repair: c.needs_repair,
                    id: c.id,
                }
            })
            .collect();
        out.sort_by(|a, b| (b.last_active, &a.id).cmp(&(a.last_active, &b.id)));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_names_like_claude() {
        assert_eq!(
            claude_project_dir_name(Path::new("/home/a/.vibe/wt/my_app/x")),
            "-home-a--vibe-wt-my-app-x"
        );
    }

    #[test]
    fn only_canonical_ids() {
        let id = "0b6c3a0e-1111-4222-8333-444455556666";
        assert_eq!(session_id(id).as_deref(), Some(id));
        assert_eq!(session_id(&id.to_uppercase()), None);
        assert_eq!(session_id("0b6c3a0e11114222833344445555666"), None);
        assert_eq!(session_id("app-0b6c3a0e-1111-4222-8333-444455556666"), None);
    }
}
