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

    /// Bring lost session `id` of `project_id` (one [`find_lost`] lists)
    /// back into the list, exited: [`restart`](Self::restart) then resumes
    /// its conversation (`--resume <id>`) in its worktree.
    ///
    /// - Its worktree folder is adopted as it is, after `git worktree
    ///   repair` when git lost track of it or its links are broken.
    /// - A gone folder whose branch is left is checked out again at the
    ///   usual place ([`worktree_path_for`](Self::worktree_path_for)).
    /// - With only the transcript left, a fresh worktree on `vibe/<id8>`
    ///   from the default branch, resuming the conversation.
    ///
    /// The transcript is copied where Claude looks for it from a new
    /// worktree path. Rebuilt: branch, base (the default branch), agent
    /// (Claude when there is a transcript, else the project's default),
    /// creation time (the transcript's or folder's) and title (the first
    /// prompt).
    ///
    /// [`find_lost`]: Self::find_lost
    pub fn recover(&self, project_id: &str, id: &str) -> Result<SessionInfo> {
        let id = session_id(&id.to_ascii_lowercase())
            .ok_or_else(|| CoreError::Invalid(format!("not a session id: {id:?}")))?;
        let _starting = self.projects.begin_session_start(project_id)?;
        if self.lock().contains_key(&id) {
            return Err(CoreError::AlreadyExists(format!("session {id}")));
        }
        let c = self
            .lost_candidates(project_id)?
            .into_iter()
            .find(|c| c.id == id)
            .ok_or_else(|| CoreError::NotFound(format!("lost session {id} of {project_id}")))?;
        let repo = self.projects.path_of(project_id)?;
        let base = self.git.default_branch(&repo)?;

        // (worktree, branch, whether it was made here, and its branch too)
        let (worktree, branch, made, made_branch) = match (&c.folder, &c.branch) {
            (Some(folder), _) => {
                if !has_git_link(folder) {
                    return Err(CoreError::Invalid(format!(
                        "{} is not a git worktree (it has no .git); move it aside to \
                         recover the session from its branch or transcript",
                        folder.display()
                    )));
                }
                if c.needs_repair {
                    eprintln!(
                        "vibe-core: recovering session {id}: git worktree repair {}",
                        folder.display()
                    );
                    self.git.repair_worktree(&repo, folder)?;
                }
                if !self.git.is_repo(folder) {
                    return Err(CoreError::Invalid(format!(
                        "{} is not a working git worktree, even after `git worktree repair`",
                        folder.display()
                    )));
                }
                let branch = self
                    .git
                    .current_branch(folder)?
                    .or_else(|| c.branch.clone())
                    .ok_or_else(|| {
                        CoreError::Invalid(format!(
                            "{} has no branch checked out (detached HEAD); check one out first",
                            folder.display()
                        ))
                    })?;
                (folder.clone(), branch, false, false)
            }
            (None, Some(branch)) => {
                // The gone folder's stale registration holds the branch.
                self.git.prune_worktrees(&repo)?;
                if let Some(at) = self.git.branch_worktree(&repo, branch)? {
                    return Err(vibe_git::GitError::BranchCheckedOut {
                        branch: branch.clone(),
                        worktree: at,
                    }
                    .into());
                }
                let wt = self.worktree_path_for(project_id, &id);
                self.git.checkout_worktree(&repo, &wt, branch)?;
                (wt, branch.clone(), true, false)
            }
            (None, None) => {
                let branch = format!("vibe/{}", &id[..8]);
                let wt = self.worktree_path_for(project_id, &id);
                self.git.create_worktree(&repo, &wt, &branch, &base)?;
                (wt, branch, true, true)
            }
        };
        let rollback = || {
            if made {
                let _ = self.git.remove_worktree(
                    &repo,
                    &worktree,
                    made_branch.then_some(branch.as_str()),
                    true,
                );
                remove_empty_worktree_dirs(&worktree);
            }
        };

        if let (Some(t), Some(root)) = (&c.transcript, self.transcript_root()) {
            let dir = root.join(claude_project_dir_name(&worktree));
            if let Err(e) = place_transcript(t, &dir, &id) {
                eprintln!(
                    "vibe-core: recovering session {id}: transcript not copied to {}: {e}",
                    dir.display()
                );
            }
        }

        let table = self.agent_table();
        let claude = || {
            table
                .agents
                .get("claude")
                .filter(|s| s.hooks == HookFlavor::Claude)
                .map(|s| s.name.clone())
                .or_else(|| {
                    table
                        .agents
                        .values()
                        .find(|s| s.hooks == HookFlavor::Claude && s.protocol != AgentProtocol::Acp)
                        .map(|s| s.name.clone())
                })
        };
        let agent = c
            .transcript
            .as_ref()
            .and_then(|_| claude())
            .or_else(|| {
                self.projects
                    .default_agent(project_id)
                    .filter(|a| table.agents.contains_key(a))
            })
            .unwrap_or_else(|| table.default_agent.clone());
        let Some(spec) = table.agents.get(&agent).cloned() else {
            rollback();
            return Err(CoreError::UnknownAgent(agent));
        };
        let acp = spec.protocol == AgentProtocol::Acp;
        let created_at = [c.transcript.as_deref(), c.folder.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(ctime)
            .min()
            .unwrap_or_else(now);
        let record = SessionRecord {
            id: id.clone(),
            project_id: project_id.to_string(),
            branch: branch.clone(),
            base,
            worktree_path: worktree.clone(),
            agent,
            extra_args: Vec::new(),
            created_at,
            title: c.transcript.as_deref().and_then(transcript_title),
            pr_url: None,
            pr_number: None,
            pr_author: None,
            pr_adopted: false,
            merged_at: None,
            merged_files: None,
            merged_head: None,
            merge_title: None,
            touched: BTreeMap::new(),
            chat_view: acp,
            acp,
            kind: SessionKind::Code,
            issues: Vec::new(),
            env: Vec::new(),
            session_mcp_args: Vec::new(),
            scratch: false,
        };
        if spec.hooks == HookFlavor::Claude {
            self.trust_worktree(&repo, &worktree);
        }
        let rt = match idle_runtime(&id, self.ring_capacity) {
            Ok(rt) => rt,
            Err(e) => {
                rollback();
                return Err(e);
            }
        };
        let chat = ChatRuntime::new(&id, self.session_dir(&id), self.chat_notices.clone());
        let acp_rt = AcpRuntime::new(
            &id,
            Arc::clone(&chat),
            self.session_dir(&id),
            self.acp_notices.clone(),
        );
        let session = Arc::new(Session::new(record, rt, chat, acp_rt));
        let mut map = self.lock();
        if map.contains_key(&id) {
            drop(map);
            rollback();
            return Err(CoreError::AlreadyExists(format!("session {id}")));
        }
        map.insert(id.clone(), Arc::clone(&session));
        if let Err(e) = self.persist(&map) {
            map.remove(&id);
            drop(map);
            rollback();
            return Err(e);
        }
        drop(map);
        eprintln!(
            "vibe-core: recovered session {id} of {project_id} in {} on {branch}",
            worktree.display()
        );
        Ok(info(&session))
    }
}

/// When `p` was made (its modification time where the creation time isn't
/// known).
fn ctime(p: &Path) -> Option<i64> {
    let m = fs::metadata(p).ok()?;
    let t = m.created().or_else(|_| m.modified()).ok()?;
    t.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// Make `transcript` (session `id`'s) `<dir>/<id>.jsonl`, with its
/// `<id>/` folder (subagents) next to it, so Claude's `--resume <id>` run
/// in the worktree `dir` stands for finds it. Nothing is overwritten.
fn place_transcript(transcript: &Path, dir: &Path, id: &str) -> std::io::Result<()> {
    let to = dir.join(format!("{id}.jsonl"));
    if to.exists() {
        return Ok(());
    }
    create_private_dir(dir).map_err(|e| std::io::Error::other(e.to_string()))?;
    fs::copy(transcript, &to)?;
    if let Some(from) = transcript.parent().map(|p| p.join(id))
        && from.is_dir()
    {
        copy_tree(&from, &dir.join(id))?;
    }
    Ok(())
}

/// Copy the folder `from` to `to` (files and folders; nothing else).
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let ty = e.file_type()?;
        let dest = to.join(e.file_name());
        if ty.is_dir() {
            copy_tree(&e.path(), &dest)?;
        } else if ty.is_file() && !dest.exists() {
            fs::copy(e.path(), dest)?;
        }
    }
    Ok(())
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
