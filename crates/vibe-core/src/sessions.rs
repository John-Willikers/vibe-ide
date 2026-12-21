//! Sessions: a git worktree on its own `vibe/<id8>` branch plus an agent CLI
//! running in a PTY inside it.
//!
//! Persistent state lives in `<state_dir>/sessions.json`. Processes don't
//! survive the daemon: sessions loaded at startup are `Exited { code: None }`
//! until [`SessionManager::restart`] resumes them.
//!
//! Hook telemetry: for agents with [`HookFlavor::Claude`], and once the
//! daemon configured [`HookSetup`], every start (resume included) writes
//! `<state_dir>/sessions/<id>/settings.json` registering the hook command
//! (`<vibed> hook`), passes
//! `--settings <it>`, and gives the agent `VIBE_HOOK_SOCK`,
//! `VIBE_SESSION_ID` and a fresh random `VIBE_HOOK_TOKEN` (kept only in
//! memory; see [`SessionManager::verify_hook_token`]).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vibe_agent::Touched;
use vibe_config::HookFlavor;
use vibe_config::agents::AgentSpec;
use vibe_git::GitBackend;
use vibe_proto::{ArchivedSession, ChangedFile, SessionInfo, SessionStatus, ViewMode};

use crate::config::Config;
use crate::error::{CoreError, Result};
use crate::fsutil::write_atomic;
use crate::projects::ProjectManager;
use crate::pty::{Runtime, SpawnSpec};
use crate::ring::DEFAULT_RING_CAPACITY;

pub use crate::pty::{Attachment, BROADCAST_CAPACITY, Chunk};

const SESSIONS_FILE: &str = "sessions.json";
/// Ended sessions, see [`SessionManager::archived`].
pub const ARCHIVE_FILE: &str = "archive.json";
/// Archive entries kept (oldest dropped first).
pub const ARCHIVE_MAX: usize = 1000;
/// Per-session files (`sessions/<id>/settings.json`) under the state dir.
const SESSION_DIRS: &str = "sessions";
const HOOK_SETTINGS_FILE: &str = "settings.json";
/// Environment variables `vibe-hook` reads.
pub const ENV_HOOK_SOCK: &str = "VIBE_HOOK_SOCK";
pub const ENV_HOOK_TOKEN: &str = "VIBE_HOOK_TOKEN";
pub const ENV_SESSION_ID: &str = "VIBE_SESSION_ID";
/// Above this many uncommitted paths, Bash snapshots aren't stamped.
pub const BASH_SNAPSHOT_LIMIT: usize = 5000;
pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 40;
/// Total time [`SessionManager::shutdown`] waits for agents after SIGHUP.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Options for [`SessionManager::create`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateOpts {
    /// Branch/ref the worktree starts from; the project's default branch
    /// when `None`.
    pub base: Option<String>,
    /// Agent name from the config; `Config::default_agent` when `None`.
    pub agent: Option<String>,
    /// Appended to the agent's arguments (persisted, reused on restart).
    pub extra_args: Vec<String>,
    /// Initial prompt, passed once as the last positional argument after a
    /// `--` separator (so a prompt starting with `-` can't be parsed as an
    /// agent flag). Not persisted: a restart resumes the conversation
    /// instead of sending the prompt again.
    pub prompt: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

impl Default for CreateOpts {
    fn default() -> Self {
        Self {
            base: None,
            agent: None,
            extra_args: Vec::new(),
            prompt: None,
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
        }
    }
}

/// One entry in `sessions.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionRecord {
    id: String,
    project_id: String,
    branch: String,
    base: String,
    worktree_path: PathBuf,
    agent: String,
    #[serde(default)]
    extra_args: Vec<String>,
    created_at: i64,
    #[serde(default)]
    title: Option<String>,
    /// The session's GitHub pull request, once opened.
    #[serde(default)]
    pr_url: Option<String>,
    #[serde(default)]
    pr_number: Option<u64>,
    /// Unix seconds the branch was merged (locally, or its PR).
    #[serde(default)]
    merged_at: Option<i64>,
    /// Changed-files summary taken when it was merged (after a merge the
    /// branch no longer differs from its base).
    #[serde(default)]
    merged_files: Option<FilesSummary>,
    /// Title of the merge commit or PR, kept for the archive when the
    /// session has no title of its own.
    #[serde(default)]
    merge_title: Option<String>,
    /// Which agents touched which (worktree-relative) files, from hooks.
    #[serde(default)]
    touched: BTreeMap<String, Touched>,
}

/// Count of changed files and lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesSummary {
    pub files: u32,
    pub additions: u32,
    pub deletions: u32,
}

impl FilesSummary {
    pub fn of(files: &[ChangedFile]) -> Self {
        files.iter().fold(
            Self {
                files: u32::try_from(files.len()).unwrap_or(u32::MAX),
                ..Self::default()
            },
            |acc, f| Self {
                additions: acc.additions.saturating_add(f.additions),
                deletions: acc.deletions.saturating_add(f.deletions),
                ..acc
            },
        )
    }
}

/// Merge/PR facts about a session, see [`SessionManager::merge_state`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeState {
    pub pr_url: Option<String>,
    pub pr_number: Option<u64>,
    pub merged_at: Option<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionsFile {
    #[serde(default)]
    sessions: Vec<SessionRecord>,
}

/// `archive.json`: ended sessions, oldest first.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ArchiveFile {
    #[serde(default)]
    sessions: Vec<ArchiveRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveRecord {
    id: String,
    project_id: String,
    #[serde(default)]
    title: Option<String>,
    branch: String,
    base: String,
    agent: String,
    #[serde(default)]
    pr_url: Option<String>,
    #[serde(default)]
    merged_at: Option<i64>,
    created_at: i64,
    ended_at: i64,
    #[serde(default)]
    files: FilesSummary,
}

impl ArchiveRecord {
    fn to_info(&self) -> ArchivedSession {
        ArchivedSession {
            id: self.id.clone(),
            project_id: self.project_id.clone(),
            title: self.title.clone(),
            branch: self.branch.clone(),
            base: self.base.clone(),
            agent: self.agent.clone(),
            pr_url: self.pr_url.clone(),
            merged_at: self.merged_at,
            created_at: self.created_at,
            ended_at: self.ended_at,
            files_changed: self.files.files,
            additions: self.files.additions,
            deletions: self.files.deletions,
        }
    }
}

struct Session {
    /// As created/loaded. `title` and `touched` here are stale: the live
    /// values are in `meta`.
    record: SessionRecord,
    rt: Arc<Runtime>,
    /// Shared with the `Session` that replaces this one in
    /// `update_record`, so no concurrent title/touched update is lost.
    meta: Arc<Mutex<Meta>>,
    /// Token the running agent's hooks must present; `None` without hooks.
    hook_token: Arc<Mutex<Option<String>>>,
}

/// The mutable part of a session's record.
#[derive(Debug, Clone, Default)]
struct Meta {
    title: Option<String>,
    touched: BTreeMap<String, Touched>,
}

impl Session {
    fn new(record: SessionRecord, rt: Arc<Runtime>) -> Self {
        let meta = Meta {
            title: record.title.clone(),
            touched: record.touched.clone(),
        };
        Self {
            record,
            rt,
            meta: Arc::new(Mutex::new(meta)),
            hook_token: Arc::new(Mutex::new(None)),
        }
    }

    fn meta(&self) -> MutexGuard<'_, Meta> {
        self.meta.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The record as it should be persisted.
    fn current_record(&self) -> SessionRecord {
        let meta = self.meta().clone();
        SessionRecord {
            title: meta.title,
            touched: meta.touched,
            ..self.record.clone()
        }
    }
}

/// Where agents report hook events: the hook command (program and
/// arguments, normally `[<vibed>, "hook"]`) and the socket it connects to.
/// See [`SessionManager::with_hooks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookSetup {
    pub command: Vec<String>,
    pub socket: PathBuf,
}

/// Creates, runs, attaches to and ends sessions. Share it behind an `Arc`;
/// every method is blocking (async callers use `spawn_blocking`).
pub struct SessionManager {
    config: Config,
    projects: Arc<ProjectManager>,
    git: Arc<dyn GitBackend>,
    ring_capacity: usize,
    /// `PATH` agents are looked up in and run with; the daemon's own when
    /// `None`. See [`with_agent_path`](Self::with_agent_path).
    agent_path: Option<OsString>,
    hooks: RwLock<Option<HookSetup>>,
    /// Claude Code's `.claude.json`, for marking folders trusted; `None`
    /// never touches it. See [`crate::claude_trust`].
    claude_config: RwLock<Option<PathBuf>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    /// Serializes read-modify-write of `archive.json`.
    archive: Mutex<()>,
}

impl SessionManager {
    /// Loads `sessions.json`, dropping sessions whose worktree is gone. A
    /// corrupted file is an error; it is never overwritten.
    pub fn new(
        config: Config,
        projects: Arc<ProjectManager>,
        git: Arc<dyn GitBackend>,
    ) -> Result<Self> {
        fs::create_dir_all(&config.state_dir)?;
        let file = load_file(&config.state_dir.join(SESSIONS_FILE))?;
        let total = file.sessions.len();
        let mut sessions = BTreeMap::new();
        for record in file.sessions {
            if !record.worktree_path.is_dir() {
                continue;
            }
            let rt = idle_runtime(&record.id, DEFAULT_RING_CAPACITY)?;
            sessions.insert(record.id.clone(), Arc::new(Session::new(record, rt)));
        }
        let manager = Self {
            config,
            projects,
            git,
            ring_capacity: DEFAULT_RING_CAPACITY,
            agent_path: None,
            hooks: RwLock::new(None),
            claude_config: RwLock::new(None),
            sessions: Mutex::new(sessions),
            archive: Mutex::new(()),
        };
        if manager.lock().len() != total {
            manager.persist(&manager.lock())?;
        }
        Ok(manager)
    }

    /// Ring buffer size for each session's output (default 8 MiB). Applies
    /// to sessions loaded by [`new`](Self::new) too, since none is running yet.
    pub fn with_ring_capacity(mut self, capacity: usize) -> Self {
        assert!(capacity > 0, "ring capacity must be non-zero");
        {
            let mut map = self.lock();
            for s in map.values_mut() {
                if !s.rt.is_running() {
                    let rt = idle_runtime(&s.record.id, capacity).expect("default size is valid");
                    *s = Arc::new(Session::new(s.current_record(), rt));
                }
            }
        }
        self.ring_capacity = capacity;
        self
    }

    /// `PATH` to find agent commands in and to give agents (vibed passes
    /// [`crate::agent_env::resolve_agent_path`]). Without it the daemon's
    /// own `PATH` is searched and inherited.
    pub fn with_agent_path(mut self, path: OsString) -> Self {
        self.agent_path = Some(path);
        self
    }

    /// Enable hook telemetry for agents that support it (see the module
    /// docs). Without it no agent gets hooks.
    pub fn with_hooks(self, hooks: HookSetup) -> Self {
        self.set_hooks(Some(hooks));
        self
    }

    /// [`with_hooks`](Self::with_hooks) on a shared manager; `None` turns
    /// hooks off. Applies to agents started from now on.
    pub fn set_hooks(&self, hooks: Option<HookSetup>) {
        *self.hooks.write().unwrap_or_else(|e| e.into_inner()) = hooks;
    }

    /// Claude Code's config file to record folder trust in (normally
    /// [`crate::claude_trust::default_config_file`]); `None` (the default)
    /// never touches it. Only used when `trust_projects` is on.
    pub fn set_claude_config(&self, file: Option<PathBuf>) {
        *self
            .claude_config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = file;
    }

    fn claude_config(&self) -> Option<PathBuf> {
        if !self.config.trust_projects {
            return None;
        }
        self.claude_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Mark the repository `dir` belongs to (its main checkout) trusted for
    /// Claude Code. Call only with the user's consent: a project created in
    /// the IDE, or added with "trust" ticked. A no-op with `trust_projects`
    /// off or no Claude config set.
    pub fn trust_project(&self, dir: &Path) -> Result<()> {
        let Some(file) = self.claude_config() else {
            return Ok(());
        };
        let root = vibe_git::main_repo_root(dir).unwrap_or_else(|_| dir.to_path_buf());
        crate::claude_trust::trust(&file, &[root])?;
        Ok(())
    }

    /// A new worktree of a project whose root Claude already trusts is
    /// trusted too (Claude normally resolves a worktree to its main repo;
    /// this is the fallback). Failures are logged, never fatal.
    fn trust_worktree(&self, repo: &Path, worktree: &Path) {
        let Some(file) = self.claude_config() else {
            return;
        };
        let root = vibe_git::main_repo_root(repo).unwrap_or_else(|_| repo.to_path_buf());
        if !crate::claude_trust::is_trusted(&file, &root) {
            return;
        }
        if let Err(e) = crate::claude_trust::trust(&file, &[worktree.to_path_buf()]) {
            eprintln!(
                "vibed: could not mark {} trusted for Claude Code: {e}",
                worktree.display()
            );
        }
    }

    /// The current hook setup, if any.
    pub fn hooks(&self) -> Option<HookSetup> {
        self.hooks.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The agent `PATH` set with [`with_agent_path`](Self::with_agent_path).
    pub fn agent_path(&self) -> Option<&OsStr> {
        self.agent_path.as_deref()
    }

    /// `command` as an absolute path (unless it already contains `/`),
    /// looked up in the agent `PATH`.
    fn resolve_command(&self, command: &str) -> Result<PathBuf> {
        let own;
        let path = match &self.agent_path {
            Some(p) => p.as_os_str(),
            None => {
                own = std::env::var_os("PATH").unwrap_or_default();
                own.as_os_str()
            }
        };
        crate::agent_env::find_in_path(command, path).ok_or_else(|| CoreError::AgentNotFound {
            command: command.to_string(),
            searched: path.to_string_lossy().into_owned(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// New worktree on branch `vibe/<first 8 hex of id>` from `opts.base`,
    /// with the agent started in it.
    pub fn create(&self, project_id: &str, opts: CreateOpts) -> Result<SessionInfo> {
        let agent = opts
            .agent
            .clone()
            .unwrap_or_else(|| self.config.default_agent.clone());
        let spec = self
            .config
            .agents
            .get(&agent)
            .cloned()
            .ok_or_else(|| CoreError::UnknownAgent(agent.clone()))?;
        let command = self.resolve_command(&spec.command)?;
        let repo = self.projects.path_of(project_id)?;

        let id = Uuid::new_v4().to_string();
        let rt = Runtime::new(
            &id,
            self.ring_capacity,
            opts.cols,
            opts.rows,
            SessionStatus::Starting,
        )?;
        let branch = format!("vibe/{}", &id[..8]);
        let base = match opts.base {
            Some(b) => b,
            None => self.git.default_branch(&repo)?,
        };
        let worktree = self.config.worktrees_root().join(project_id).join(&id);
        self.git.create_worktree(&repo, &worktree, &branch, &base)?;
        let rollback = || {
            let _ = self
                .git
                .remove_worktree(&repo, &worktree, Some(&branch), true);
            // Remove the per-project folder too if this was its only session.
            if let Some(parent) = worktree.parent() {
                let _ = fs::remove_dir(parent);
            }
        };

        let record = SessionRecord {
            id: id.clone(),
            project_id: project_id.to_string(),
            branch: branch.clone(),
            base,
            worktree_path: worktree.clone(),
            agent,
            extra_args: opts.extra_args,
            created_at: now(),
            title: None,
            pr_url: None,
            pr_number: None,
            merged_at: None,
            merged_files: None,
            merge_title: None,
            touched: BTreeMap::new(),
        };
        if spec.hooks == HookFlavor::Claude {
            self.trust_worktree(&repo, &worktree);
        }
        let session = Arc::new(Session::new(record, rt));
        if let Err(e) = self.launch(&session, &spec, &command, false, opts.prompt) {
            rollback();
            let _ = fs::remove_dir_all(self.session_dir(&id));
            return Err(e);
        }

        let mut map = self.lock();
        map.insert(id.clone(), Arc::clone(&session));
        if let Err(e) = self.persist(&map) {
            map.remove(&id);
            drop(map);
            let _ = session.rt.stop();
            rollback();
            let _ = fs::remove_dir_all(self.session_dir(&id));
            return Err(e);
        }
        drop(map);
        Ok(info(&session))
    }

    /// Subscribe to a session's output. See [`Attachment`].
    pub fn attach(&self, session_id: &str, since_offset: Option<u64>) -> Result<Attachment> {
        Ok(self.session(session_id)?.rt.attach(since_offset))
    }

    /// Bytes to the agent's PTY (keyboard input, pastes).
    pub fn write_input(&self, session_id: &str, bytes: &[u8]) -> Result<()> {
        self.session(session_id)?.rt.write_input(bytes)
    }

    /// Resize the PTY and the headless terminal.
    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.session(session_id)?.rt.resize(cols, rows)
    }

    /// Total bytes of output the session has produced so far (the ring's
    /// end offset). Cheap: one lock, no copying.
    pub fn output_offset(&self, session_id: &str) -> Result<u64> {
        Ok(self.session(session_id)?.rt.output_offset())
    }

    /// Current `(cols, rows)` of the session's terminal.
    pub fn term_size(&self, session_id: &str) -> Result<(u16, u16)> {
        Ok(self.session(session_id)?.rt.size())
    }

    /// Sessions, oldest first, optionally only those of one project.
    /// `files` is left empty; use [`changed_files`](Self::changed_files).
    pub fn list(&self, project_id: Option<&str>) -> Vec<SessionInfo> {
        let mut sessions: Vec<_> = self
            .lock()
            .values()
            .filter(|s| project_id.is_none_or(|p| s.record.project_id == p))
            .cloned()
            .collect();
        sessions.sort_by(|a, b| {
            (a.record.created_at, &a.record.id).cmp(&(b.record.created_at, &b.record.id))
        });
        sessions.iter().map(|s| info(s)).collect()
    }

    pub fn get(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        Ok(info(&s))
    }

    /// Number of the project's sessions with a running agent process.
    pub fn active_count(&self, project_id: &str) -> u32 {
        self.lock()
            .values()
            .filter(|s| s.record.project_id == project_id && s.rt.is_running())
            .count() as u32
    }

    /// Files changed in the session's worktree relative to its base.
    pub fn changed_files(&self, session_id: &str) -> Result<Vec<ChangedFile>> {
        let s = self.session(session_id)?;
        Ok(self
            .git
            .changed_files(&s.record.worktree_path, &s.record.base)?)
    }

    /// The base branch/ref the session was created from.
    pub fn base(&self, session_id: &str) -> Result<String> {
        Ok(self.session(session_id)?.record.base.clone())
    }

    /// The commit the session's diff is taken against: merge-base of its
    /// base ref and the worktree's `HEAD` (as in
    /// [`changed_files`](Self::changed_files)).
    pub fn diff_base(&self, session_id: &str) -> Result<String> {
        let s = self.session(session_id)?;
        Ok(self
            .git
            .merge_base(&s.record.worktree_path, &s.record.base, "HEAD")?)
    }

    /// Contents of `path` (worktree-root relative) at commit `rev` in the
    /// session's repository, unless bigger than `limit` (then not read);
    /// `None` if the path isn't a file there.
    pub fn file_at(
        &self,
        session_id: &str,
        rev: &str,
        path: &str,
        limit: u64,
    ) -> Result<Option<vibe_git::Blob>> {
        let s = self.session(session_id)?;
        Ok(self
            .git
            .file_at_limited(&s.record.worktree_path, rev, path, limit)?)
    }

    /// Path of the main checkout of the session's project.
    pub fn project_path(&self, session_id: &str) -> Result<PathBuf> {
        let s = self.session(session_id)?;
        self.projects.path_of(&s.record.project_id)
    }

    /// The session's PR and merge facts.
    pub fn merge_state(&self, session_id: &str) -> Result<MergeState> {
        let r = &self.session(session_id)?.record;
        Ok(MergeState {
            pr_url: r.pr_url.clone(),
            pr_number: r.pr_number,
            merged_at: r.merged_at,
        })
    }

    /// Remember the session's pull request (persisted).
    pub fn set_pr(&self, session_id: &str, url: &str, number: Option<u64>) -> Result<()> {
        self.update_record(session_id, |r| {
            r.pr_url = Some(url.to_string());
            r.pr_number = number;
        })
    }

    /// Remember the title used for the session's merge commit or PR; the
    /// archive shows it when the session has no title (persisted).
    pub fn set_merge_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.update_record(session_id, |r| r.merge_title = Some(title.to_string()))
    }

    /// Record that the session's branch was merged now, with the
    /// changed-files summary from just before the merge (persisted).
    pub fn mark_merged(&self, session_id: &str, files: FilesSummary) -> Result<()> {
        let at = now();
        self.update_record(session_id, |r| {
            r.merged_at = Some(at);
            r.merged_files = Some(files);
        })
    }

    /// Ended sessions of `project_id`, newest first.
    pub fn archived(&self, project_id: &str) -> Result<Vec<ArchivedSession>> {
        let _guard = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        let file = load_archive(&self.config.state_dir.join(ARCHIVE_FILE))?;
        Ok(file
            .sessions
            .iter()
            .rev()
            .filter(|r| r.project_id == project_id)
            .map(ArchiveRecord::to_info)
            .collect())
    }

    /// Replace the session's record with `f` applied to a copy and persist;
    /// the old record stays if persisting fails.
    fn update_record(&self, session_id: &str, f: impl FnOnce(&mut SessionRecord)) -> Result<()> {
        let mut map = self.lock();
        let old = map
            .get(session_id)
            .cloned()
            .ok_or_else(|| CoreError::SessionNotFound(session_id.to_string()))?;
        let mut record = old.record.clone();
        f(&mut record);
        // The live title / touched map and the running agent's hook token
        // are shared with the new record.
        map.insert(
            session_id.to_string(),
            Arc::new(Session {
                record,
                rt: Arc::clone(&old.rt),
                meta: Arc::clone(&old.meta),
                hook_token: Arc::clone(&old.hook_token),
            }),
        );
        if let Err(e) = self.persist(&map) {
            map.insert(session_id.to_string(), old);
            return Err(e);
        }
        Ok(())
    }

    /// Append an ended session to `archive.json` (best effort for the
    /// caller: the session is gone either way).
    fn archive_record(&self, record: ArchiveRecord) -> Result<()> {
        let _guard = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.config.state_dir.join(ARCHIVE_FILE);
        // A file we can't read is never overwritten; keep it for the user.
        let mut file = load_archive(&path)?;
        file.sessions.retain(|r| r.id != record.id);
        file.sessions.push(record);
        if file.sessions.len() > ARCHIVE_MAX {
            let excess = file.sessions.len() - ARCHIVE_MAX;
            file.sessions.drain(..excess);
        }
        let json = serde_json::to_vec_pretty(&file)
            .map_err(|e| CoreError::SessionState(format!("serialize archive: {e}")))?;
        write_atomic(&path, &json)?;
        Ok(())
    }

    /// Start the agent again with its `resume_args`. Errors with
    /// [`CoreError::AlreadyRunning`] if its process is alive.
    pub fn restart(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        if s.rt.is_running() {
            return Err(CoreError::AlreadyRunning(session_id.to_string()));
        }
        let r = &s.record;
        if !r.worktree_path.is_dir() {
            return Err(CoreError::NotFound(r.worktree_path.display().to_string()));
        }
        let spec = self
            .config
            .agents
            .get(&r.agent)
            .ok_or_else(|| CoreError::UnknownAgent(r.agent.clone()))?;
        let command = self.resolve_command(&spec.command)?;
        self.launch(&s, spec, &command, true, None)?;
        Ok(info(&s))
    }

    /// Kill the agent's whole process group(s): SIGHUP, then SIGKILL after
    /// a grace period. This includes background jobs (e.g. dev servers) left
    /// behind by an agent that already exited, even ones ignoring SIGHUP.
    pub fn stop(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        s.rt.stop()?;
        Ok(info(&s))
    }

    /// Stop the agent, archive the session (see
    /// [`archived`](Self::archived)) and forget it. With `cleanup`, also
    /// remove the worktree and delete branches, see
    /// [`end_with_notes`](Self::end_with_notes).
    pub fn end(&self, session_id: &str, cleanup: bool) -> Result<SessionInfo> {
        self.end_with_notes(session_id, cleanup)
            .map(|(info, _)| info)
    }

    /// [`end`](Self::end), plus a note for each branch `cleanup` kept.
    ///
    /// Cleanup removes the worktree. The session's branch is force-deleted
    /// when the session was never merged (ending it discards its work);
    /// once merged it's deleted only with `git branch -d` (merged into the
    /// main checkout's HEAD or its upstream), else kept. If the agent had
    /// switched the worktree to another branch, that branch is deleted with
    /// `git branch -d` only, never forced: unmerged work there survives.
    pub fn end_with_notes(
        &self,
        session_id: &str,
        cleanup: bool,
    ) -> Result<(SessionInfo, Vec<String>)> {
        let s = self.session(session_id)?;
        s.rt.stop()?;
        // Re-read: a merge may have updated the record meanwhile.
        let s = self.session(session_id)?;
        // Marking it ended first blocks a concurrent `restart`.
        let previous = s.rt.mark_ended()?;
        let result = self.finish_end(&s, cleanup);
        if result.is_err() {
            s.rt.unmark_ended(previous);
        }
        let notes = result?;
        Ok((info(&s), notes))
    }

    fn finish_end(&self, s: &Session, cleanup: bool) -> Result<Vec<String>> {
        // With the live title (hook/transcript-derived) for the archive.
        let r = &s.current_record();
        let _ = fs::remove_dir_all(self.session_dir(&r.id));
        // Summarize before the worktree goes away.
        let files = match r.merged_files {
            Some(f) => f,
            None => self
                .git
                .changed_files(&r.worktree_path, &r.base)
                .map(|f| FilesSummary::of(&f))
                .unwrap_or_default(),
        };
        let mut notes = Vec::new();
        if cleanup {
            let repo = self.projects.path_of(&r.project_id)?;
            // What the agent left checked out, before the worktree goes.
            let head_branch = match r.worktree_path.is_dir() {
                true => self
                    .git
                    .current_branch(&r.worktree_path)
                    .ok()
                    .flatten()
                    .filter(|b| *b != r.branch),
                false => None,
            };
            if r.merged_at.is_none() {
                self.git
                    .remove_worktree(&repo, &r.worktree_path, Some(&r.branch), true)?;
            } else {
                self.git
                    .remove_worktree(&repo, &r.worktree_path, None, true)?;
                if !self.git.delete_branch_if_merged(&repo, &r.branch)? {
                    notes.push(kept_note(&r.branch));
                }
            }
            if let Some(b) = head_branch
                && !self.git.delete_branch_if_merged(&repo, &b)?
            {
                notes.push(kept_note(&b));
            }
            if let Some(parent) = r.worktree_path.parent() {
                let _ = fs::remove_dir(parent); // only if now empty
            }
        }
        let mut map = self.lock();
        let removed = map.remove(&r.id);
        if let Err(e) = self.persist(&map) {
            if let Some(removed) = removed {
                map.insert(r.id.clone(), removed);
            }
            return Err(e);
        }
        drop(map);
        let archived = ArchiveRecord {
            id: r.id.clone(),
            project_id: r.project_id.clone(),
            title: r.title.clone().or_else(|| r.merge_title.clone()),
            branch: r.branch.clone(),
            base: r.base.clone(),
            agent: r.agent.clone(),
            pr_url: r.pr_url.clone(),
            merged_at: r.merged_at,
            created_at: r.created_at,
            ended_at: now(),
            files,
        };
        if let Err(e) = self.archive_record(archived) {
            // The session already ended; losing its archive entry is not
            // worth failing the request over.
            eprintln!("vibe-core: could not archive session {}: {e}", r.id);
        }
        Ok(notes)
    }

    /// True if `token` is the one the session's running agent was given.
    /// Always false for sessions without hooks.
    pub fn verify_hook_token(&self, session_id: &str, token: &str) -> bool {
        let Ok(s) = self.session(session_id) else {
            return false;
        };
        let held = s.hook_token.lock().unwrap_or_else(|e| e.into_inner());
        held.as_deref()
            .is_some_and(|t| constant_time_eq(t.as_bytes(), token.as_bytes()))
    }

    /// Status reported by the agent's hooks; ignored unless its process
    /// is running. True if the status changed.
    pub fn set_agent_status(&self, session_id: &str, status: SessionStatus) -> Result<bool> {
        Ok(self.session(session_id)?.rt.set_agent_status(status))
    }

    /// Set (and persist) the session's title. True if it changed.
    pub fn set_title(&self, session_id: &str, title: &str) -> Result<bool> {
        let s = self.session(session_id)?;
        {
            let mut meta = s.meta();
            if meta.title.as_deref() == Some(title) {
                return Ok(false);
            }
            meta.title = Some(title.to_string());
        }
        self.persist(&self.lock())?;
        Ok(true)
    }

    /// Which agents touched which files, as last stored.
    pub fn touched(&self, session_id: &str) -> Result<BTreeMap<String, Touched>> {
        Ok(self.session(session_id)?.meta().touched.clone())
    }

    /// Replace (and persist) the session's touched-files map.
    pub fn set_touched(&self, session_id: &str, touched: BTreeMap<String, Touched>) -> Result<()> {
        let s = self.session(session_id)?;
        s.meta().touched = touched;
        self.persist(&self.lock())
    }

    /// The resolved command of the session's agent if it speaks hooks
    /// (e.g. `claude`, for a `claude -p` title request); `None` otherwise.
    pub fn hook_agent_command(&self, session_id: &str) -> Result<Option<PathBuf>> {
        let s = self.session(session_id)?;
        let Some(spec) = self.config.agents.get(&s.record.agent) else {
            return Ok(None);
        };
        if spec.hooks == HookFlavor::None {
            return Ok(None);
        }
        Ok(Some(self.resolve_command(&spec.command)?))
    }

    /// A light snapshot of the session's uncommitted changes, before or
    /// after a shell command ([`vibe_git::status_snapshot`]; more than
    /// [`BASH_SNAPSHOT_LIMIT`] changed paths gives `TooMany`).
    pub fn bash_snapshot(&self, session_id: &str) -> Result<vibe_agent::BashSnapshot> {
        let s = self.session(session_id)?;
        Ok(
            match vibe_git::status_snapshot(&s.record.worktree_path, BASH_SNAPSHOT_LIMIT)? {
                vibe_git::StatusSnapshot::Stamps(v) => {
                    vibe_agent::BashSnapshot::Stamps(v.into_iter().collect())
                }
                vibe_git::StatusSnapshot::TooMany => vibe_agent::BashSnapshot::TooMany,
            },
        )
    }

    /// Uncommitted paths modified since `since` (the fallback when the
    /// "before" snapshot was too big).
    pub fn bash_changed_since(
        &self,
        session_id: &str,
        since: SystemTime,
    ) -> Result<vibe_agent::BashSnapshot> {
        let s = self.session(session_id)?;
        Ok(vibe_agent::BashSnapshot::ChangedSince(
            vibe_git::status_changed_since(&s.record.worktree_path, since)?,
        ))
    }

    /// `<state_dir>/sessions/<id>`: the session's private files.
    pub fn session_dir(&self, session_id: &str) -> PathBuf {
        self.config.state_dir.join(SESSION_DIRS).join(session_id)
    }

    /// Start `spec` in the session's PTY: `args` (or `resume_args`), the
    /// hook settings and environment when the agent speaks hooks, the
    /// session system prompt when the spec asks for it, then the initial
    /// prompt after `--`.
    fn launch(
        &self,
        s: &Session,
        spec: &AgentSpec,
        command: &Path,
        resume: bool,
        prompt: Option<String>,
    ) -> Result<()> {
        let r = &s.record;
        let mut args = spec.render_args(&r.id, resume, &r.extra_args);
        let mut env = Vec::new();
        let mut token = None;
        if let (HookFlavor::Claude, Some(hooks)) = (spec.hooks, self.hooks()) {
            let settings = self.write_hook_settings(&r.id, &hooks)?;
            args.push("--settings".into());
            args.push(settings.to_string_lossy().into_owned());
            let t = new_token()?;
            env.push((
                ENV_HOOK_SOCK.to_string(),
                hooks.socket.to_string_lossy().into_owned(),
            ));
            env.push((ENV_SESSION_ID.to_string(), r.id.clone()));
            env.push((ENV_HOOK_TOKEN.to_string(), t.clone()));
            token = Some(t);
        }
        // On resume too: the agent must keep to the session's branch.
        // TODO(phase-5 chat): pass the same flag to the chat agent process
        // when it lands (see `vibe_config::agents::session_prompt`).
        if spec.session_prompt {
            args.push("--append-system-prompt".into());
            args.push(vibe_config::agents::session_prompt(&r.branch, &r.base));
        }
        if let Some(prompt) = prompt {
            args.push("--".to_string());
            args.push(prompt);
        }
        // Set before the spawn: the agent's first hook can arrive at once.
        *s.hook_token.lock().unwrap_or_else(|e| e.into_inner()) = token;
        s.rt.spawn(SpawnSpec {
            command: command.as_os_str(),
            args: &args,
            cwd: &r.worktree_path,
            path_env: self.agent_path.as_deref(),
            env: &env,
        })
    }

    /// Write `sessions/<id>/settings.json` (owner-only) and return its path.
    fn write_hook_settings(&self, id: &str, hooks: &HookSetup) -> Result<PathBuf> {
        let dir = self.session_dir(id);
        create_private_dir(&dir)?;
        let path = dir.join(HOOK_SETTINGS_FILE);
        let json = vibe_agent::settings::claude_settings(&hooks.command);
        let bytes = serde_json::to_vec_pretty(&json)
            .map_err(|e| CoreError::SessionState(format!("hook settings: {e}")))?;
        write_atomic(&path, &bytes)?;
        Ok(path)
    }

    /// Hang up every running agent and wait briefly; SIGKILL stragglers.
    /// Also run on drop.
    pub fn shutdown(&self) {
        let runtimes: Vec<_> = self.lock().values().map(|s| Arc::clone(&s.rt)).collect();
        for rt in &runtimes {
            rt.hangup();
        }
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        for rt in &runtimes {
            if !rt.wait_stopped(deadline) {
                let _ = rt.stop();
            }
        }
    }

    // ------------------------------------------------------------ internals

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Session>>> {
        // The map is only mutated by single insert/remove calls.
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn session(&self, id: &str) -> Result<Arc<Session>> {
        self.lock()
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::SessionNotFound(id.to_string()))
    }

    /// Atomically replace `sessions.json`. Call with the map locked so
    /// writes are serialized and reflect the map.
    fn persist(&self, map: &BTreeMap<String, Arc<Session>>) -> Result<()> {
        let mut file = SessionsFile {
            sessions: map.values().map(|s| s.current_record()).collect(),
        };
        file.sessions
            .sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        let json = serde_json::to_vec_pretty(&file)
            .map_err(|e| CoreError::SessionState(format!("serialize: {e}")))?;
        write_atomic(&self.config.state_dir.join(SESSIONS_FILE), &json)?;
        Ok(())
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn idle_runtime(id: &str, ring_capacity: usize) -> Result<Arc<Runtime>> {
    Runtime::new(
        id,
        ring_capacity,
        DEFAULT_COLS,
        DEFAULT_ROWS,
        SessionStatus::Exited { code: None },
    )
}

/// What `end` says about a branch cleanup kept.
fn kept_note(branch: &str) -> String {
    format!("Kept branch {branch}: it has commits that aren't merged.")
}

fn info(s: &Session) -> SessionInfo {
    let r = &s.record;
    SessionInfo {
        id: r.id.clone(),
        project_id: r.project_id.clone(),
        title: s.meta().title.clone(),
        branch: r.branch.clone(),
        worktree_path: r.worktree_path.to_string_lossy().into_owned(),
        agent: r.agent.clone(),
        status: s.rt.status(),
        view: ViewMode::Console,
        files: Vec::new(),
        created_at: r.created_at,
        editing: Vec::new(),
    }
}

fn load_archive(path: &Path) -> Result<ArchiveFile> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| CoreError::SessionState(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ArchiveFile::default()),
        Err(e) => Err(e.into()),
    }
}

/// 32 random bytes from the OS, hex-encoded.
fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `mkdir -p` with new directories (and the leaf) owner-only.
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn load_file(path: &Path) -> Result<SessionsFile> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| CoreError::SessionState(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SessionsFile::default()),
        Err(e) => Err(e.into()),
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// `SessionManager` is shared across the daemon's tasks behind an `Arc`.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionManager>();
};
