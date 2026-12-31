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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;
use vibe_agent::Touched;
use vibe_config::agents::{AgentProtocol, AgentSpec};
use vibe_config::config::EXTERNAL_WORKTREES_DIR;
use vibe_config::{Config as FullConfig, HookFlavor};
use vibe_git::GitBackend;
use vibe_proto::{
    ArchivedSession, ChangedFile, ChatEntry, ChatEvent, ContentBlock, SessionInfo, SessionKind,
    SessionStatus, ViewMode,
};

use crate::acp::{AcpLaunch, AcpRuntime, Prompt};
use crate::chat::{AcpNotice, ChatLaunch, ChatNotice, ChatRuntime, ImportState};

use crate::config::Config;
use crate::error::{CoreError, Result};
use crate::fsutil::{load_json_with_backup, write_atomic, write_atomic_with_backup};
use crate::projects::ProjectManager;
use crate::pty::{Runtime, SpawnSpec};
use crate::ring::DEFAULT_RING_CAPACITY;
use crate::tools::{RUN_PREFIX, ToolTerminals, is_run_id, is_tool_id};

pub use crate::pty::{Attachment, BROADCAST_CAPACITY, Chunk};

mod lost;
pub use lost::claude_project_dir_name;

const SESSIONS_FILE: &str = "sessions.json";
/// Ended sessions, see [`SessionManager::archived`].
pub const ARCHIVE_FILE: &str = "archive.json";
/// Archive entries kept (oldest dropped first).
pub const ARCHIVE_MAX: usize = 1000;
/// Per-session files (`sessions/<id>/settings.json`) under the state dir.
const SESSION_DIRS: &str = "sessions";
const HOOK_SETTINGS_FILE: &str = "settings.json";
/// Where a first prompt too long for the command line goes, in the
/// session's private directory (see [`MAX_ARG_PROMPT`]).
pub const FIRST_PROMPT_FILE: &str = "first-prompt.md";
/// Longest first prompt passed as an argument (bytes). Windows caps a
/// whole command line at 32,767 characters, quoting included, and an Epic
/// coordinator's prompt (every sub-issue's brief) goes well past it, so a
/// longer prompt is written to [`FIRST_PROMPT_FILE`] and the agent is told
/// to read it.
pub const MAX_ARG_PROMPT: usize = 8_000;
/// How long a new session waits for its plugins' cache folders to be
/// cloned in ([`SessionManager::clone_plugin_caches`]) before starting
/// without the rest.
pub const CACHE_CLONE_TIMEOUT: Duration = Duration::from_secs(120);
/// Environment variables `vibe-hook` reads.
pub const ENV_HOOK_SOCK: &str = "VIBE_HOOK_SOCK";
pub const ENV_HOOK_TOKEN: &str = "VIBE_HOOK_TOKEN";
pub const ENV_SESSION_ID: &str = "VIBE_SESSION_ID";
/// Above this many uncommitted paths, Bash snapshots aren't stamped.
pub const BASH_SNAPSHOT_LIMIT: usize = 5000;
pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 40;
/// Flags that run Claude Code headless for the conversation view, before
/// the agent's own (resume) arguments, then [`chat_permission_args`].
/// Those in [`OPTIONAL_CHAT_ARGS`] are left out for a Claude Code too old
/// to know them (it would exit with "unknown option").
pub const CHAT_ARGS: [&str; 9] = [
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--replay-user-messages",
    "--forward-subagent-text",
];
/// Newer [`CHAT_ARGS`]: passed only when the agent's `--help` lists them.
pub const OPTIONAL_CHAT_ARGS: [&str; 1] = ["--forward-subagent-text"];
/// Flags `--help` doesn't list, passed (after [`CHAT_ARGS`]) when the agent
/// accepts them ([`crate::agent_env::accepts_hidden_flag`]). Without
/// `--thinking-display summarized` a headless Claude sends its thinking as
/// `""` (the `showThinkingSummaries` setting only counts interactively), so
/// the chat view had none to show, for the main thread or sub-agents.
pub const HIDDEN_CHAT_ARGS: [(&str, &str); 1] = [("--thinking-display", "summarized")];
/// The MCP server (`vibed permission-mcp`) answering the chat view's
/// permission prompts; Claude names its tool `mcp__vibe-ide__approve`.
pub const PERMISSION_SERVER: &str = "vibe-ide";
/// [`PERMISSION_SERVER`]'s tool, as `--permission-prompt-tool` names it.
pub const PERMISSION_TOOL: &str = "mcp__vibe-ide__approve";

/// Who answers the chat process's permission prompts. With `vibed`
/// (the hook command's program) the prompts go to `vibed permission-mcp`,
/// which asks the IDE (`AgentEvent::PermissionAsk`) and waits for the
/// answer; without, `--permission-prompts none`: a prompt nobody can
/// answer is denied rather than hanging the turn. Only matters when
/// permissions aren't skipped.
pub fn chat_permission_args(vibed: Option<&str>) -> Vec<String> {
    let Some(vibed) = vibed else {
        return vec!["--permission-prompts".into(), "none".into()];
    };
    let config = serde_json::json!({
        "mcpServers": {
            PERMISSION_SERVER: {
                "type": "stdio",
                "command": vibed,
                "args": ["permission-mcp"],
            }
        }
    });
    vec![
        "--permission-prompts".into(),
        "host".into(),
        format!("--permission-prompt-tool={PERMISSION_TOOL}"),
        // One `--flag=value` argument: `--mcp-config` is variadic.
        format!("--mcp-config={config}"),
    ]
}
/// How long a console agent gets to quit by itself (see [`quit_console`])
/// before it is hung up when the session switches to the chat view.
const CONSOLE_QUIT_GRACE: Duration = Duration::from_secs(3);
/// Pause between the Ctrl-C presses of [`quit_console`].
const CONSOLE_QUIT_PRESS: Duration = Duration::from_millis(250);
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
    /// agent flag); one longer than [`MAX_ARG_PROMPT`] goes in a file the
    /// agent is told to read. Not persisted: a restart resumes the
    /// conversation instead of sending the prompt again.
    pub prompt: Option<String>,
    pub cols: u16,
    pub rows: u16,
    /// What the session is for. `Plan` and `Spike` sessions start in the
    /// chat view.
    pub kind: SessionKind,
    /// GitHub issues the session works on (persisted).
    pub issues: Vec<u64>,
    /// The worktree's branch; `vibe/<id8>` when `None`.
    pub branch: Option<String>,
    /// The session's id, chosen by the caller (a UUID not in use), for
    /// callers that must know it before the agent first starts (e.g. to
    /// put it in `extra_args`); a fresh one when `None`.
    pub id: Option<String>,
    /// The session's title from the start (persisted).
    pub title: Option<String>,
    /// Environment of every start of the agent (persisted): `Some` sets a
    /// variable, `None` removes it from the inherited environment. Set
    /// after the hook variables, so it can't replace those.
    pub env: Vec<(String, Option<String>)>,
    /// Appended to the arguments of the session's plan tool server
    /// ([`HookSetup::session_mcp`]) on every start (persisted), e.g. an
    /// Epic session's `--role coordinator`.
    pub session_mcp_args: Vec<String>,
    /// A `Code` session starts in the chat view (headless, its prompt the
    /// first chat message) instead of the console; the user can switch.
    pub chat: bool,
    /// A scratch session: no project, no git. The agent runs in this
    /// folder (created if missing), which stands in for the worktree;
    /// `project_id` is only recorded, never looked up (e.g. `""`), and
    /// there is no branch, diff or plugins. Ending it with cleanup removes
    /// the folder. Used by Feedback sessions.
    pub workdir: Option<PathBuf>,
    /// Make the worktree on an existing remote branch instead of a new
    /// one: `branch` (required) tracking this remote-tracking ref (e.g.
    /// `origin/feature`, fetched by the caller), see
    /// [`vibe_git::GitBackend::create_worktree_tracking`]. `base` is then
    /// only recorded (what the branch merges into). A local branch that
    /// already existed is never deleted by a failed create.
    pub remote_ref: Option<String>,
    /// The agent's conversation `id` already exists (e.g. a teammate's
    /// transcript installed under it): the first start uses the agent's
    /// `resume_args` instead of its `args`. Chat sessions resume by
    /// themselves when the conversation is there.
    pub resume_existing: bool,
    /// Shown in [`SessionInfo::warnings`] for as long as the daemon runs,
    /// on top of each start's own (not persisted), e.g. why a teammate's
    /// conversation couldn't be brought in.
    pub warnings: Vec<String>,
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
            kind: SessionKind::Code,
            issues: Vec::new(),
            branch: None,
            id: None,
            title: None,
            env: Vec::new(),
            session_mcp_args: Vec::new(),
            chat: false,
            workdir: None,
            remote_ref: None,
            resume_existing: false,
            warnings: Vec::new(),
        }
    }
}

/// Keep `entry` (a directory, e.g. `/.vibe/`) out of git for the
/// repository `dir` belongs to, through the main checkout's
/// `.git/info/exclude` (local, never committed). Added once, after a
/// `# comment` line; nothing happens when the entry is there already,
/// spelt with or without its leading or trailing `/`.
pub fn git_exclude(dir: &Path, entry: &str, comment: &str) -> Result<()> {
    let root = vibe_git::main_repo_root(dir)?;
    let info = root.join(".git").join("info");
    let file = info.join("exclude");
    let current = match fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let bare = |l: &str| l.trim().trim_matches('/').to_string();
    let want = bare(entry);
    if current.lines().any(|l| bare(l) == want) {
        return Ok(());
    }
    fs::create_dir_all(&info)?;
    let mut text = current;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("# {comment}\n{entry}\n"));
    write_atomic(&file, text.as_bytes())?;
    Ok(())
}

/// A fresh session id (a v4 UUID), for [`CreateOpts::id`].
pub fn new_session_id() -> String {
    Uuid::new_v4().to_string()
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
    /// The GitHub login of the PR's author, for a PR the session picked
    /// up ([`SessionManager::adopt_pr`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr_author: Option<String>,
    /// The PR was picked up (someone else's, adopted) rather than opened
    /// by this session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pr_adopted: bool,
    /// Unix seconds the branch was merged (locally, or its PR).
    #[serde(default)]
    merged_at: Option<i64>,
    /// Changed-files summary taken when it was merged (after a merge the
    /// branch no longer differs from its base).
    #[serde(default)]
    merged_files: Option<FilesSummary>,
    /// The worktree's HEAD commit when it was merged: work after it is new
    /// and can be merged again.
    #[serde(default)]
    merged_head: Option<String>,
    /// Title of the merge commit or PR, kept for the archive when the
    /// session has no title of its own.
    #[serde(default)]
    merge_title: Option<String>,
    /// Which agents touched which (worktree-relative) files, from hooks.
    #[serde(default)]
    touched: BTreeMap<String, Touched>,
    /// The session is in the conversation view (see [`crate::chat`]).
    #[serde(default)]
    chat_view: bool,
    /// Run by an ACP agent ([`crate::acp`]): chat view only.
    #[serde(default)]
    acp: bool,
    /// What the session is for (Plan threads and spikes, see
    /// [`CreateOpts::kind`]).
    #[serde(default = "code_kind")]
    kind: SessionKind,
    /// GitHub issues the session works on (its merge closes them).
    #[serde(default)]
    issues: Vec<u64>,
    /// The agent's own environment ([`CreateOpts::env`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    env: Vec<(String, Option<String>)>,
    /// [`CreateOpts::session_mcp_args`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    session_mcp_args: Vec<String>,
    /// A scratch session ([`CreateOpts::workdir`]): `worktree_path` is a
    /// plain folder, not a git worktree of a project.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    scratch: bool,
}

/// `issues` with `add` appended (in order, skipping ones already there)
/// and `remove` taken out.
fn edit_issues(issues: &[u64], add: &[u64], remove: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = issues
        .iter()
        .copied()
        .filter(|n| !remove.contains(n))
        .collect();
    for &n in add {
        if !out.contains(&n) && !remove.contains(&n) {
            out.push(n);
        }
    }
    out
}

fn code_kind() -> SessionKind {
    SessionKind::Code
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
    /// See [`SessionManager::mark_merged`].
    pub merged_head: Option<String>,
    /// See [`SessionManager::adopt_pr`].
    pub pr_author: Option<String>,
    pub pr_adopted: bool,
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
    /// The conversation view's process and log.
    chat: Arc<ChatRuntime>,
    /// The ACP agent (sessions with `record.acp`; idle otherwise).
    acp: Arc<AcpRuntime>,
    /// Shared with the `Session` that replaces this one in
    /// `update_record`, so no concurrent title/touched update is lost.
    meta: Arc<Mutex<Meta>>,
    /// Token the running agent's hooks must present; `None` without hooks.
    hook_token: Arc<Mutex<Option<String>>>,
    /// A plugin cache clone that ran past [`CACHE_CLONE_TIMEOUT`] and is
    /// still stopping: joined before the worktree is removed.
    cache_clone: CacheClone,
    /// The worktree folder was missing when last checked (e.g. its drive
    /// isn't mounted yet): reported as [`SessionStatus::Unavailable`].
    /// Shared like `meta`.
    unavailable: Arc<AtomicBool>,
}

/// See [`Session::cache_clone`].
type CacheClone = Arc<Mutex<Option<vibe_git::clone::CloneStraggler>>>;

/// Wait for a timed-out plugin cache clone into a worktree to stop, so it
/// doesn't recreate files there while (or after) the worktree goes.
fn join_cache_clone(c: &CacheClone) {
    let straggler = c.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(s) = straggler {
        s.join();
    }
}

/// The mutable part of a session's record.
#[derive(Debug, Clone, Default)]
struct Meta {
    title: Option<String>,
    touched: BTreeMap<String, Touched>,
    chat_view: bool,
    /// Warnings from the agent's last start ([`SessionInfo::warnings`]);
    /// not persisted.
    warnings: Vec<String>,
    /// [`CreateOpts::warnings`]: kept across starts, listed first.
    sticky_warnings: Vec<String>,
}

impl Session {
    fn new(
        record: SessionRecord,
        rt: Arc<Runtime>,
        chat: Arc<ChatRuntime>,
        acp: Arc<AcpRuntime>,
    ) -> Self {
        let meta = Meta {
            title: record.title.clone(),
            touched: record.touched.clone(),
            chat_view: record.chat_view,
            warnings: Vec::new(),
            sticky_warnings: Vec::new(),
        };
        Self {
            record,
            rt,
            chat,
            acp,
            meta: Arc::new(Mutex::new(meta)),
            hook_token: Arc::new(Mutex::new(None)),
            cache_clone: Arc::default(),
            unavailable: Arc::default(),
        }
    }

    fn is_unavailable(&self) -> bool {
        self.unavailable.load(Ordering::SeqCst)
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
            chat_view: meta.chat_view,
            ..self.record.clone()
        }
    }

    fn chat_view(&self) -> bool {
        self.meta().chat_view
    }
}

/// The agents sessions can run, and which one is the default. Replaced
/// as a whole when `config.toml` is edited ([`SessionManager::set_agents`]).
#[derive(Debug, Clone)]
struct AgentTable {
    agents: BTreeMap<String, AgentSpec>,
    default_agent: String,
    acp_auto_approve: bool,
    /// `[claude]`: permission and model flags of Claude code sessions.
    claude: vibe_config::ClaudeConfig,
}

impl AgentTable {
    fn of(config: &FullConfig) -> Self {
        Self {
            agents: config.agents.clone(),
            default_agent: config.default_agent.clone(),
            acp_auto_approve: config.acp_auto_approve,
            claude: config.claude.clone(),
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
    /// The plan tool server Claude sessions started from issues get
    /// (program and arguments, normally `[<vibed>, "session-mcp",
    /// "--socket", <vibed.sock>]`; `--session <id>` is added). Empty: none.
    pub session_mcp: Vec<String>,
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
    /// Agents from the config, updated by [`set_agents`](Self::set_agents).
    agents: RwLock<AgentTable>,
    /// Claude Code's `.claude.json`, for marking folders trusted; `None`
    /// never touches it. See [`crate::claude_trust`].
    claude_config: RwLock<Option<PathBuf>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    /// Serializes read-modify-write of `archive.json`.
    archive: Mutex<()>,
    /// Chat events and status changes of every session.
    chat_notices: broadcast::Sender<ChatNotice>,
    /// ACP hooks, titles and events (lossless; see
    /// [`take_acp_notices`](Self::take_acp_notices)).
    acp_notices: tokio::sync::mpsc::UnboundedSender<AcpNotice>,
    acp_notices_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<AcpNotice>>>,
    /// Claude Code's transcript dir (`~/.claude/projects`), for importing
    /// console turns into the chat log; `None`: never read.
    transcript_root: RwLock<Option<PathBuf>>,
    /// Setup terminals; ids passing [`crate::tools::is_tool_id`] are
    /// routed there by `attach`, `write_input`, `resize`...
    tools: Arc<ToolTerminals>,
    /// Run terminals (the Run button's logs), routed like `tools` for ids
    /// passing [`crate::tools::is_run_id`].
    runs: Arc<ToolTerminals>,
}

impl SessionManager {
    /// Loads `sessions.json`. Sessions whose worktree folder is missing
    /// (say its drive isn't mounted yet after a reboot) are kept as
    /// [`SessionStatus::Unavailable`] and come back once it's there (see
    /// [`recheck_unavailable`](Self::recheck_unavailable)); loading never
    /// rewrites the file.
    pub fn new(
        config: Config,
        projects: Arc<ProjectManager>,
        git: Arc<dyn GitBackend>,
    ) -> Result<Self> {
        fs::create_dir_all(&config.state_dir)?;
        let file = load_file(&config.state_dir.join(SESSIONS_FILE))?;
        let (chat_notices, _) = broadcast::channel(crate::chat::CHAT_BROADCAST_CAPACITY);
        let (acp_notices, acp_notices_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut sessions = BTreeMap::new();
        for record in file.sessions {
            let missing = !record.worktree_path.is_dir();
            if missing {
                eprintln!(
                    "vibe-core: session {}: worktree {} is missing; kept as unavailable",
                    record.id,
                    record.worktree_path.display()
                );
            }
            let rt = idle_runtime(&record.id, DEFAULT_RING_CAPACITY)?;
            let dir = config.state_dir.join(SESSION_DIRS).join(&record.id);
            let chat = ChatRuntime::new(&record.id, dir.clone(), chat_notices.clone());
            let acp = AcpRuntime::new(&record.id, Arc::clone(&chat), dir, acp_notices.clone());
            let session = Session::new(record, rt, chat, acp);
            session.unavailable.store(missing, Ordering::SeqCst);
            sessions.insert(session.record.id.clone(), Arc::new(session));
        }
        let agents = RwLock::new(AgentTable::of(&config));
        let manager = Self {
            agents,
            config,
            projects,
            git,
            ring_capacity: DEFAULT_RING_CAPACITY,
            agent_path: None,
            hooks: RwLock::new(None),
            claude_config: RwLock::new(None),
            sessions: Mutex::new(sessions),
            archive: Mutex::new(()),
            chat_notices,
            acp_notices,
            acp_notices_rx: Mutex::new(Some(acp_notices_rx)),
            transcript_root: RwLock::new(None),
            tools: Arc::new(ToolTerminals::default()),
            runs: Arc::new(ToolTerminals::with_prefix(RUN_PREFIX)),
        };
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
                    let mut fresh = Session::new(
                        s.current_record(),
                        rt,
                        Arc::clone(&s.chat),
                        Arc::clone(&s.acp),
                    );
                    fresh.cache_clone = Arc::clone(&s.cache_clone);
                    *s = Arc::new(fresh);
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
    /// never touches it. Only used when `trust_projects` is on. Forgets
    /// the folders of sessions that ended while vibed wasn't watching
    /// ([`forget_ended_session_dirs`](Self::forget_ended_session_dirs)).
    pub fn set_claude_config(&self, file: Option<PathBuf>) {
        *self
            .claude_config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = file;
        self.forget_ended_session_dirs();
    }

    /// Remove from Claude's config the trust given to the private
    /// directories (`<state_dir>/sessions/<id>`, see
    /// [`FIRST_PROMPT_FILE`]) of sessions that no longer exist, so no
    /// trusted folder outlives its session. Failures are logged.
    pub fn forget_ended_session_dirs(&self) {
        let Some(file) = self.claude_config() else {
            return;
        };
        // Claude may spell a key with either separator (and, on Windows,
        // any case); compare them all as `/`-separated.
        let norm = |p: &str| {
            let p = p.replace('\\', "/");
            let p = p.trim_end_matches('/');
            if cfg!(windows) {
                p.to_lowercase()
            } else {
                p.to_string()
            }
        };
        let root = self.config.state_dir.join(SESSION_DIRS);
        let mut prefixes = vec![norm(&root.to_string_lossy())];
        if !cfg!(windows)
            && let Ok(c) = fs::canonicalize(&root)
        {
            prefixes.push(norm(&c.to_string_lossy()));
        }
        let live: Vec<String> = self.lock().keys().map(|id| norm(id)).collect();
        let ended = |key: &str| {
            let key = norm(key);
            prefixes.iter().any(|p| {
                key.strip_prefix(p.as_str())
                    .and_then(|rest| rest.strip_prefix('/'))
                    .and_then(|rest| rest.split('/').next())
                    .is_some_and(|id| !live.iter().any(|l| l == id))
            })
        };
        if let Err(e) = crate::claude_trust::forget(&file, ended) {
            eprintln!(
                "vibed: could not forget ended sessions' folders in Claude Code's config: {e}"
            );
        }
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

    /// A project moved from `old` to `new` stays trusted for Claude Code
    /// if it was. Failures are logged, never fatal.
    pub fn carry_trust(&self, old: &Path, new: &Path) {
        let Some(file) = self.claude_config() else {
            return;
        };
        if !crate::claude_trust::is_trusted(&file, old) {
            return;
        }
        if let Err(e) = crate::claude_trust::trust(&file, &[new.to_path_buf()]) {
            eprintln!(
                "vibed: could not mark {} trusted for Claude Code: {e}",
                new.display()
            );
        }
    }

    /// A new worktree of a project whose root Claude already trusts is
    /// trusted too (Claude normally resolves a worktree to its main repo;
    /// this is the fallback), and so is a session's private directory when
    /// the agent is given it with `--add-dir`. Failures are logged, never
    /// fatal.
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
    /// looked up like the Setup page does: the agent `PATH`, the common
    /// bin dirs and (Windows) the registry `Path` read now, so a tool
    /// installed after the daemon started is found.
    pub fn resolve_command(&self, command: &str) -> Result<PathBuf> {
        let own;
        let agent_path = match &self.agent_path {
            Some(p) => p.as_os_str(),
            None => {
                own = std::env::var_os("PATH").unwrap_or_default();
                own.as_os_str()
            }
        };
        let path = crate::agent_env::command_search_path(agent_path);
        crate::agent_env::find_in_path(command, &path).ok_or_else(|| CoreError::AgentNotFound {
            command: command.to_string(),
            searched: path.to_string_lossy().into_owned(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn agent_table(&self) -> AgentTable {
        self.agents
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Every configured agent, by name.
    pub fn agents(&self) -> BTreeMap<String, AgentSpec> {
        self.agent_table().agents
    }

    /// `[claude]`: how code sessions run Claude Code.
    pub fn claude_options(&self) -> vibe_config::ClaudeConfig {
        self.agent_table().claude
    }

    /// The agent sessions use when neither they nor their project name one.
    pub fn default_agent(&self) -> String {
        self.agent_table().default_agent
    }

    /// Take the agents, default agent, ACP and `[claude]` settings of
    /// `config` (after `config.toml` was edited). Applies to agents started
    /// from now on.
    pub fn set_agents(&self, config: &FullConfig) {
        *self.agents.write().unwrap_or_else(|e| e.into_inner()) = AgentTable::of(config);
    }

    /// Whether `spec`'s command is found on the agent `PATH`, and if not,
    /// why not.
    pub fn agent_availability(&self, spec: &AgentSpec) -> (bool, Option<String>) {
        if Path::new(&spec.command).is_absolute() {
            let ok = crate::agent_env::is_executable(Path::new(&spec.command), cfg!(windows));
            return if ok {
                (true, None)
            } else {
                (
                    false,
                    Some(format!(
                        "{} does not exist or is not executable",
                        spec.command
                    )),
                )
            };
        }
        match self.resolve_command(&spec.command) {
            // (A relative path with `/` resolves against the worktree:
            // assumed fine.)
            Ok(_) => (true, None),
            Err(_) => (
                false,
                Some(format!(
                    "`{}` was not found on the agent PATH",
                    spec.command
                )),
            ),
        }
    }

    /// The Claude Code CLI for one-off requests (dictation clean-up): the
    /// default agent's command when it is a Claude agent, else `claude`,
    /// found on the agent `PATH`.
    pub fn claude_command(&self) -> Result<PathBuf> {
        let table = self.agent_table();
        let command = table
            .agents
            .get(&table.default_agent)
            .filter(|s| s.hooks == HookFlavor::Claude)
            .map_or("claude", |s| s.command.as_str());
        self.resolve_command(command)
    }

    fn spec_named(&self, name: &str) -> Result<AgentSpec> {
        self.agent_table()
            .agents
            .get(name)
            .cloned()
            .ok_or_else(|| CoreError::UnknownAgent(name.to_string()))
    }

    /// New worktree on branch `vibe/<first 8 hex of id>` (or
    /// `opts.branch`) from `opts.base`, with the agent started in it.
    pub fn create(&self, project_id: &str, opts: CreateOpts) -> Result<SessionInfo> {
        let table = self.agent_table();
        // The session's own, else the project's (if it still exists), else
        // the daemon's default.
        let agent = opts
            .agent
            .clone()
            .or_else(|| {
                self.projects
                    .default_agent(project_id)
                    .filter(|a| table.agents.contains_key(a))
            })
            .unwrap_or_else(|| table.default_agent.clone());
        let spec = table
            .agents
            .get(&agent)
            .cloned()
            .ok_or_else(|| CoreError::UnknownAgent(agent.clone()))?;
        let command = self.resolve_command(&spec.command)?;
        let acp = spec.protocol == AgentProtocol::Acp;
        // Plan threads and spikes run headless from the start, and so do
        // code sessions asked to start in the chat view.
        let chat_only = opts.kind != SessionKind::Code || opts.chat;
        let scratch = opts.workdir.is_some();
        // A scratch session has no repository.
        // Its worktree would point into the folder being copied: no move
        // starts until the session is in the map (where a move looks).
        let _starting = match &opts.workdir {
            Some(_) => None,
            None => Some(self.projects.begin_session_start(project_id)?),
        };
        let repo = match &opts.workdir {
            Some(_) => PathBuf::new(),
            None => self.projects.path_of(project_id)?,
        };

        let id = match opts.id.clone() {
            Some(id) => {
                let parsed = Uuid::parse_str(&id)
                    .map_err(|_| CoreError::Invalid(format!("not a session id: {id:?}")))?;
                // Canonical (lowercase, hyphenated): it names folders.
                let id = parsed.hyphenated().to_string();
                if self.lock().contains_key(&id) {
                    return Err(CoreError::AlreadyExists(format!("session {id}")));
                }
                id
            }
            None => Uuid::new_v4().to_string(),
        };
        let rt = if acp || chat_only {
            // No PTY process: the agent talks ACP, or runs headless.
            idle_runtime(&id, self.ring_capacity)?
        } else {
            Runtime::new(
                &id,
                self.ring_capacity,
                opts.cols,
                opts.rows,
                SessionStatus::Starting,
            )?
        };
        // Whether a failed create may delete the branch: not when it was
        // there before (an existing branch picked up through `remote_ref`).
        let mut own_branch = true;
        let cache_clone = CacheClone::default();
        let (branch, base, worktree) = match &opts.workdir {
            Some(dir) => {
                fs::create_dir_all(dir)?;
                (String::new(), String::new(), dir.clone())
            }
            None => {
                let branch = match (&opts.branch, &opts.remote_ref) {
                    (Some(b), _) => b.clone(),
                    (None, Some(_)) => {
                        return Err(CoreError::Invalid(
                            "a session on a remote branch needs its branch name".into(),
                        ));
                    }
                    (None, None) => format!("vibe/{}", &id[..8]),
                };
                let base = match opts.base {
                    Some(b) => b,
                    None => self.git.default_branch(&repo)?,
                };
                let worktree = self.worktree_path_for(project_id, &id);
                match &opts.remote_ref {
                    Some(remote_ref) => {
                        own_branch = self
                            .git
                            .rev_parse(&repo, &format!("refs/heads/{branch}"))
                            .is_err();
                        self.git
                            .create_worktree_tracking(&repo, &worktree, &branch, remote_ref)?;
                    }
                    None => self.git.create_worktree(&repo, &worktree, &branch, &base)?,
                }
                *cache_clone.lock().unwrap_or_else(|e| e.into_inner()) =
                    self.clone_plugin_caches(&repo, &worktree);
                (branch, base, worktree)
            }
        };
        let rollback = || {
            if scratch {
                // The caller's folder: it may hold the caller's files.
                return;
            }
            join_cache_clone(&cache_clone);
            let _ = self.git.remove_worktree(
                &repo,
                &worktree,
                own_branch.then_some(branch.as_str()),
                true,
            );
            // Remove the per-project folder too if this was its only session.
            remove_empty_worktree_dirs(&worktree);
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
            title: opts.title.clone().filter(|t| !t.trim().is_empty()),
            pr_url: None,
            pr_number: None,
            pr_author: None,
            pr_adopted: false,
            merged_at: None,
            merged_files: None,
            merged_head: None,
            merge_title: None,
            touched: BTreeMap::new(),
            chat_view: acp || chat_only,
            acp,
            kind: opts.kind.clone(),
            issues: opts.issues.clone(),
            env: opts.env.clone(),
            session_mcp_args: opts.session_mcp_args.clone(),
            scratch,
        };
        if spec.hooks == HookFlavor::Claude && !scratch {
            self.trust_worktree(&repo, &worktree);
        }
        let chat = ChatRuntime::new(&id, self.session_dir(&id), self.chat_notices.clone());
        let acp_rt = AcpRuntime::new(
            &id,
            Arc::clone(&chat),
            self.session_dir(&id),
            self.acp_notices.clone(),
        );
        let mut session = Session::new(record, rt, chat, acp_rt);
        session.cache_clone = Arc::clone(&cache_clone);
        let session = Arc::new(session);
        session.meta().sticky_warnings = opts.warnings.clone();
        let launched = if acp {
            self.start_acp(&session, &spec, &command).and_then(|()| {
                match opts.prompt.clone().filter(|p| !p.trim().is_empty()) {
                    Some(p) => self.acp_send(&session, vec![ContentBlock::Text(p)]),
                    None => Ok(()),
                }
            })
        } else if chat_only {
            // Started by the first message (below, once it is listed).
            Ok(())
        } else {
            self.launch(
                &session,
                &spec,
                &command,
                opts.resume_existing,
                opts.prompt.clone(),
            )
        };
        if let Err(e) = launched {
            let _ = session.acp.stop();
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
            let _ = session.acp.stop();
            rollback();
            let _ = fs::remove_dir_all(self.session_dir(&id));
            return Err(e);
        }
        drop(map);
        if chat_only
            && !acp
            && let Some(p) = opts.prompt.filter(|p| !p.trim().is_empty())
        {
            // A failure is in the chat log already; the session stays.
            if let Err(e) = self.chat_send(&id, vec![ContentBlock::Text(p)]) {
                eprintln!("vibe-core: first message of {id}: {e}");
            }
        }
        Ok(info(&session))
    }

    /// The daemon's setup terminals.
    pub fn tools(&self) -> &Arc<ToolTerminals> {
        &self.tools
    }

    /// The daemon's run terminals.
    pub fn runs(&self) -> &Arc<ToolTerminals> {
        &self.runs
    }

    /// The setup or run terminals `id` belongs to, if it's one of theirs.
    fn terminals_for(&self, id: &str) -> Option<&Arc<ToolTerminals>> {
        if is_tool_id(id) {
            Some(&self.tools)
        } else if is_run_id(id) {
            Some(&self.runs)
        } else {
            None
        }
    }

    /// Subscribe to a session's (or setup terminal's) output. See
    /// [`Attachment`].
    pub fn attach(&self, session_id: &str, since_offset: Option<u64>) -> Result<Attachment> {
        if let Some(t) = self.terminals_for(session_id) {
            return t.attach(session_id, since_offset);
        }
        Ok(self.session(session_id)?.rt.attach(since_offset))
    }

    /// Bytes to the agent's PTY (keyboard input, pastes).
    pub fn write_input(&self, session_id: &str, bytes: &[u8]) -> Result<()> {
        if let Some(t) = self.terminals_for(session_id) {
            return t.write_input(session_id, bytes);
        }
        self.session(session_id)?.rt.write_input(bytes)
    }

    /// Resize the PTY and the headless terminal.
    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<()> {
        if let Some(t) = self.terminals_for(session_id) {
            return t.resize(session_id, cols, rows);
        }
        self.session(session_id)?.rt.resize(cols, rows)
    }

    /// Total bytes of output the session has produced so far (the ring's
    /// end offset). Cheap: one lock, no copying.
    pub fn output_offset(&self, session_id: &str) -> Result<u64> {
        if let Some(t) = self.terminals_for(session_id) {
            return t.output_offset(session_id);
        }
        Ok(self.session(session_id)?.rt.output_offset())
    }

    /// Current `(cols, rows)` of the session's terminal.
    pub fn term_size(&self, session_id: &str) -> Result<(u16, u16)> {
        if let Some(t) = self.terminals_for(session_id) {
            return t.term_size(session_id);
        }
        Ok(self.session(session_id)?.rt.size())
    }

    /// Sessions, oldest first, optionally only those of one project.
    /// `files` is left empty; use [`changed_files`](Self::changed_files).
    /// Re-checks unavailable sessions first
    /// ([`recheck_unavailable`](Self::recheck_unavailable)); the daemon
    /// lists every few seconds, which makes that periodic.
    pub fn list(&self, project_id: Option<&str>) -> Vec<SessionInfo> {
        self.recheck_unavailable();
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

    /// Sessions whose missing worktree folder is back (its drive got
    /// mounted) become plain `Exited { code: None }` again, restartable as
    /// usual. Returns their ids.
    pub fn recheck_unavailable(&self) -> Vec<String> {
        let waiting: Vec<_> = self
            .lock()
            .values()
            .filter(|s| s.is_unavailable())
            .cloned()
            .collect();
        let mut back = Vec::new();
        for s in waiting {
            // Outside the map lock: a stat on an absent drive can be slow.
            if s.record.worktree_path.is_dir() {
                s.unavailable.store(false, Ordering::SeqCst);
                eprintln!(
                    "vibe-core: session {}: worktree {} is back",
                    s.record.id,
                    s.record.worktree_path.display()
                );
                back.push(s.record.id.clone());
            }
        }
        back
    }

    pub fn get(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        Ok(info(&s))
    }

    /// Number of the project's sessions with a running agent process.
    pub fn active_count(&self, project_id: &str) -> u32 {
        self.lock()
            .values()
            .filter(|s| {
                s.record.project_id == project_id
                    && (s.rt.is_running() || s.chat.is_running() || s.acp.is_running())
            })
            .count() as u32
    }

    /// Files changed in the session's worktree relative to its base.
    pub fn changed_files(&self, session_id: &str) -> Result<Vec<ChangedFile>> {
        let s = self.session(session_id)?;
        if s.record.scratch {
            return Ok(Vec::new());
        }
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
        no_scratch(&s)?;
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
        no_scratch(&s)?;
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
            merged_head: r.merged_head.clone(),
            pr_author: r.pr_author.clone(),
            pr_adopted: r.pr_adopted,
        })
    }

    /// Attach someone else's pull request that the session picked up (its
    /// worktree is on the PR's branch): like [`set_pr`](Self::set_pr),
    /// plus the PR's author and that it was adopted, not opened here
    /// (persisted).
    pub fn adopt_pr(
        &self,
        session_id: &str,
        url: &str,
        number: u64,
        author: Option<&str>,
    ) -> Result<()> {
        self.update_record(session_id, |r| {
            r.pr_url = Some(url.to_string());
            r.pr_number = Some(number);
            r.pr_author = author.map(str::to_string);
            r.pr_adopted = true;
        })
    }

    /// Remember the session's pull request (persisted). One opened from
    /// the session is its own: a picked-up PR it replaces (merged, so new
    /// work got a new PR) is forgotten with its author.
    pub fn set_pr(&self, session_id: &str, url: &str, number: Option<u64>) -> Result<()> {
        self.update_record(session_id, |r| {
            if r.pr_url.as_deref() != Some(url) {
                r.pr_author = None;
                r.pr_adopted = false;
            }
            r.pr_url = Some(url.to_string());
            r.pr_number = number;
        })
    }

    /// Remember the title used for the session's merge commit or PR; the
    /// archive shows it when the session has no title (persisted).
    pub fn set_merge_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.update_record(session_id, |r| r.merge_title = Some(title.to_string()))
    }

    /// Change (and persist) the session's GitHub issues: `add` goes to the
    /// end in the order given, `remove` is taken out; adding one already
    /// there or removing one that isn't is a no-op. Refused (`Invalid`)
    /// for ended sessions and for sessions that aren't code sessions.
    /// Whether the numbers are issues at all is the caller's to check.
    pub fn set_issues(&self, session_id: &str, add: &[u64], remove: &[u64]) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        if s.rt.status() == SessionStatus::Ended {
            return Err(CoreError::Invalid(
                "This session has ended: its issues can't change.".into(),
            ));
        }
        if s.record.kind != SessionKind::Code {
            return Err(CoreError::Invalid(
                "Only a code session's issues can change.".into(),
            ));
        }
        if edit_issues(&s.record.issues, add, remove) != s.record.issues {
            // Edited from the record as it is under the lock.
            self.update_record(session_id, |r| {
                r.issues = edit_issues(&r.issues, add, remove)
            })?;
        }
        self.get(session_id)
    }

    /// Record that the session's branch was merged now, with the
    /// changed-files summary from just before the merge (persisted).
    pub fn mark_merged(
        &self,
        session_id: &str,
        files: FilesSummary,
        head: Option<String>,
    ) -> Result<()> {
        let at = now();
        self.update_record(session_id, |r| {
            r.merged_at = Some(at);
            r.merged_files = Some(files);
            r.merged_head = head;
        })
    }

    /// New work after a merge got its own pull request: the session is
    /// unmerged again (until that one merges).
    pub fn clear_merged(&self, session_id: &str) -> Result<()> {
        self.update_record(session_id, |r| {
            r.merged_at = None;
            r.merged_head = None;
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
                chat: Arc::clone(&old.chat),
                acp: Arc::clone(&old.acp),
                meta: Arc::clone(&old.meta),
                hook_token: Arc::clone(&old.hook_token),
                cache_clone: Arc::clone(&old.cache_clone),
                unavailable: Arc::clone(&old.unavailable),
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
        // An unreadable file was saved aside (and the backup loaded).
        let mut file = load_archive(&path)?;
        file.sessions.retain(|r| r.id != record.id);
        file.sessions.push(record);
        if file.sessions.len() > ARCHIVE_MAX {
            let excess = file.sessions.len() - ARCHIVE_MAX;
            file.sessions.drain(..excess);
        }
        let json = serde_json::to_vec_pretty(&file)
            .map_err(|e| CoreError::SessionState(format!("serialize archive: {e}")))?;
        write_atomic_with_backup(&path, &json)?;
        Ok(())
    }

    /// Start the agent again with its `resume_args` (a Claude-hooked agent
    /// whose transcript doesn't exist: its `args`, a fresh conversation
    /// under the same id). Errors with [`CoreError::AlreadyRunning`] if
    /// its process is alive.
    ///
    /// In the chat view this starts the chat process instead (it otherwise
    /// starts with the first message).
    pub fn restart(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        if s.is_unavailable() {
            if !s.record.worktree_path.is_dir() {
                return Err(CoreError::NotFound(
                    s.record.worktree_path.display().to_string(),
                ));
            }
            s.unavailable.store(false, Ordering::SeqCst);
        }
        if s.record.acp {
            if s.acp.is_running() {
                return Err(CoreError::AlreadyRunning(session_id.to_string()));
            }
            if !s.record.worktree_path.is_dir() {
                return Err(CoreError::NotFound(
                    s.record.worktree_path.display().to_string(),
                ));
            }
            let spec = self.agent_spec(&s)?;
            let command = self.resolve_command(&spec.command)?;
            self.start_acp(&s, &spec, &command)?;
            return Ok(info(&s));
        }
        if s.chat_view() {
            if s.chat.is_running() {
                return Err(CoreError::AlreadyRunning(session_id.to_string()));
            }
            let launch = self.chat_launch(&s)?;
            s.chat.start(&launch)?;
            return Ok(info(&s));
        }
        if s.rt.is_running() || s.chat.is_running() {
            return Err(CoreError::AlreadyRunning(session_id.to_string()));
        }
        let r = &s.record;
        if !r.worktree_path.is_dir() {
            return Err(CoreError::NotFound(r.worktree_path.display().to_string()));
        }
        let spec = self.spec_named(&r.agent)?;
        let command = self.resolve_command(&spec.command)?;
        // A Claude conversation that was never written (stopped before its
        // first turn, or recovered without a transcript) can't be resumed:
        // it starts afresh under the same id.
        let resume = spec.hooks != HookFlavor::Claude || self.conversation_exists(&r.id);
        self.launch(&s, &spec, &command, resume, None)?;
        Ok(info(&s))
    }

    /// Kill the agent's whole process group(s): SIGHUP, then SIGKILL after
    /// a grace period. This includes background jobs (e.g. dev servers) left
    /// behind by an agent that already exited, even ones ignoring SIGHUP.
    /// In the chat view this stops the chat process (the next message
    /// starts it again).
    pub fn stop(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        // A stopped agent stays stopped: no console starts after the turn.
        s.chat.set_pending_console(false);
        s.acp.stop()?;
        s.chat.stop()?;
        s.rt.stop()?;
        Ok(info(&s))
    }

    /// Stop the agent, archive the session (see
    /// [`archived`](Self::archived)) and forget it. With `cleanup`, also
    /// remove the worktree and delete branches, see
    /// [`end_with_notes`](Self::end_with_notes).
    pub fn end(&self, session_id: &str, cleanup: bool) -> Result<SessionInfo> {
        self.end_with_notes(session_id, cleanup, false)
            .map(|(info, _)| info)
    }

    /// Commits on the session's branch that ending it with cleanup would
    /// delete: those not on its base, or 0 once the session was merged
    /// (cleanup then deletes the branch only if it's merged). For a
    /// picked-up PR ([`adopt_pr`](Self::adopt_pr)), those not on the
    /// branch's upstream: the teammate's commits are safe on the remote.
    pub fn unmerged_commits(&self, session_id: &str) -> Result<u32> {
        let r = self.session(session_id)?.current_record();
        if r.merged_at.is_some() || r.scratch {
            return Ok(0);
        }
        let repo = self.projects.path_of(&r.project_id)?;
        // A picked-up PR's branch holds the teammate's commits, safe on the
        // remote: only what isn't on its upstream would be lost.
        if r.pr_adopted {
            let upstream = format!("{}@{{upstream}}", r.branch);
            if self.git.rev_parse(&repo, &upstream).is_ok() {
                return Ok(self.git.count_commits(&repo, &upstream, &r.branch)?);
            }
        }
        Ok(self.git.count_commits(&repo, &r.base, &r.branch)?)
    }

    /// The session was merged (locally or its PR): ending it keeps its
    /// work.
    pub fn is_merged(&self, session_id: &str) -> Result<bool> {
        Ok(self
            .session(session_id)?
            .current_record()
            .merged_at
            .is_some())
    }

    /// [`end`](Self::end), plus a note for each branch `cleanup` kept.
    ///
    /// Cleanup removes the worktree. The session's branch is force-deleted
    /// when the session was never merged (ending it discards its work),
    /// unless `keep_branch`; once merged it's deleted only with
    /// `git branch -d` (merged into the main checkout's HEAD or its
    /// upstream), else kept. If the agent had switched the worktree to
    /// another branch, that branch is deleted with `git branch -d` only,
    /// never forced: unmerged work there survives.
    pub fn end_with_notes(
        &self,
        session_id: &str,
        cleanup: bool,
        keep_branch: bool,
    ) -> Result<(SessionInfo, Vec<String>)> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        s.chat.set_pending_console(false);
        s.acp.stop()?;
        s.chat.stop()?;
        s.rt.stop()?;
        // Re-read: a merge may have updated the record meanwhile.
        let s = self.session(session_id)?;
        // Marking it ended first blocks a concurrent `restart`.
        let previous = s.rt.mark_ended()?;
        let result = self.finish_end(&s, cleanup, keep_branch);
        if result.is_err() {
            s.rt.unmark_ended(previous);
        }
        let notes = result?;
        Ok((info(&s), notes))
    }

    /// Drop an unavailable session ([`SessionStatus::Unavailable`]): its
    /// record goes to the archive like [`end`](Self::end) without cleanup,
    /// and nothing at the worktree's path is touched (no worktree removal,
    /// no branch deletion). `Invalid` if the worktree folder is there:
    /// end the session instead.
    pub fn forget(&self, session_id: &str) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        if !s.is_unavailable() || s.record.worktree_path.is_dir() {
            return Err(CoreError::Invalid(format!(
                "session {session_id}'s worktree {} is there: end the session instead",
                s.record.worktree_path.display()
            )));
        }
        let previous = s.rt.mark_ended()?;
        let result = self.finish_end(&s, false, false);
        if result.is_err() {
            s.rt.unmark_ended(previous);
        }
        result?;
        Ok(info(&s))
    }

    fn finish_end(&self, s: &Session, cleanup: bool, keep_branch: bool) -> Result<Vec<String>> {
        // With the live title (hook/transcript-derived) for the archive.
        let r = &s.current_record();
        // Summarize before the worktree goes away.
        let files = match r.merged_files {
            Some(f) => f,
            None if r.scratch || !r.worktree_path.is_dir() => FilesSummary::default(),
            None => self
                .git
                .changed_files(&r.worktree_path, &r.base)
                .map(|f| FilesSummary::of(&f))
                .unwrap_or_default(),
        };
        let mut notes = Vec::new();
        if cleanup && r.scratch {
            if let Err(e) = fs::remove_dir_all(&r.worktree_path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        } else if cleanup {
            let repo = self.projects.path_of(&r.project_id)?;
            join_cache_clone(&s.cache_clone);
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
            let left = if keep_branch {
                let left = self
                    .git
                    .remove_worktree(&repo, &r.worktree_path, None, true)?;
                notes.push(format!("Kept branch {}.", r.branch));
                left
            } else if r.merged_at.is_none() {
                self.git
                    .remove_worktree(&repo, &r.worktree_path, Some(&r.branch), true)?
            } else {
                let left = self
                    .git
                    .remove_worktree(&repo, &r.worktree_path, None, true)?;
                if !self.git.delete_branch_if_merged(&repo, &r.branch)? {
                    notes.push(kept_note(&r.branch));
                }
                left
            };
            if !left.is_empty() {
                notes.push(left_files_note(&left));
            }
            if let Some(b) = head_branch
                && !self.git.delete_branch_if_merged(&repo, &b)?
            {
                notes.push(kept_note(&b));
            }
            remove_empty_worktree_dirs(&r.worktree_path); // only if now empty
        }
        // Only now: a failed worktree removal leaves the session whole.
        let _ = fs::remove_dir_all(self.session_dir(&r.id));
        let mut map = self.lock();
        let removed = map.remove(&r.id);
        if let Err(e) = self.persist(&map) {
            if let Some(removed) = removed {
                map.insert(r.id.clone(), removed);
            }
            return Err(e);
        }
        drop(map);
        self.forget_ended_session_dirs();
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
        let s = self.session(session_id)?;
        Ok(if s.chat_view() {
            s.chat.set_agent_status(status)
        } else {
            s.rt.set_agent_status(status)
        })
    }

    /// The pid of the session's terminal agent, while one runs (`None` in
    /// the chat view: its runtime reports background shells itself).
    pub fn terminal_agent_pid(&self, session_id: &str) -> Result<Option<u32>> {
        let s = self.session(session_id)?;
        Ok(if s.chat_view() {
            None
        } else {
            s.rt.agent_pid()
        })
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
        let Ok(spec) = self.spec_named(&s.record.agent) else {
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
        no_scratch(&s)?;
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
        no_scratch(&s)?;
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
        let (hook_args, env, env_remove) = self.hook_args(s, spec, command)?;
        args.extend(hook_args);
        if let Some(prompt) = prompt {
            let prompt = if prompt.len() > MAX_ARG_PROMPT {
                let dir = self.session_dir(&r.id);
                fs::create_dir_all(&dir)?;
                let path = dir.join(FIRST_PROMPT_FILE);
                fs::write(&path, &prompt)?;
                if spec.protocol == AgentProtocol::Claude {
                    // Trusted like the worktree, so Claude doesn't stop to
                    // ask; forgotten when the session ends.
                    if let Ok(repo) = self.projects.path_of(&r.project_id) {
                        self.trust_worktree(&repo, &dir);
                    }
                    // One `--flag=value` argument: `--add-dir` is variadic.
                    // Lets it read the file without a permission prompt.
                    args.push(format!("--add-dir={}", dir.display()));
                }
                format!(
                    "Your instructions are too long for the command line, so they are in \
                     {}. Read the whole file now (in several reads if it is long) and \
                     follow it exactly, as if I had sent it as this message.",
                    path.display()
                )
            } else {
                prompt
            };
            args.push("--".to_string());
            args.push(prompt);
        }
        s.rt.spawn(SpawnSpec {
            command: command.as_os_str(),
            args: &args,
            cwd: &r.worktree_path,
            path_env: self.agent_path.as_deref(),
            env: &env,
            env_remove: &env_remove,
            hold_while_tree: false,
        })
    }

    /// Arguments and environment every start of the agent gets (console,
    /// resume and chat): `--settings` and the environment for its hooks,
    /// with a new token that replaces the session's (set now: the agent's
    /// first hook can arrive as soon as it starts), and the session prompt
    /// (`--append-system-prompt`) when the agent wants it, and for Claude
    /// the Claude Code plugins of the project's enabled Vibe plugins
    /// ([`plugin_args`](Self::plugin_args)). The session's own environment
    /// ([`CreateOpts::env`]) comes last. `command` is the resolved agent
    /// binary.
    fn hook_args(&self, s: &Session, spec: &AgentSpec, command: &Path) -> Result<HookLaunch> {
        let r = &s.record;
        let mut args = Vec::new();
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
        // `[claude]`: a code session's permission and model flags. Plan
        // threads and spikes keep skipping permissions (their chat can't
        // ask; their tools are limited by their own `extra_args`) and run
        // Claude's default model.
        if spec.protocol == AgentProtocol::Claude {
            if r.kind == SessionKind::Code {
                args.extend(self.agent_table().claude.session_args());
            } else {
                args.push(vibe_config::config::SKIP_PERMISSIONS_FLAG.into());
            }
            if !r.scratch {
                args.extend(self.plugin_args(s, spec, command));
            }
        } else {
            s.meta().warnings.clear();
        }
        // On resume and in the chat process too: the agent must keep to
        // the session's branch.
        // Plan threads and spikes bring their own prompt (in `extra_args`).
        let mut system = (spec.session_prompt && r.kind == SessionKind::Code)
            .then(|| vibe_config::agents::session_prompt(&r.branch, &r.base));
        // Every Claude code session gets its plan tool server, issues or
        // not (they can be added while it runs), on top of the user's own
        // MCP servers: no `--strict-mcp-config`.
        if let Some(config) = self.session_mcp_config(s, spec) {
            let server = vibe_config::agents::SESSION_MCP_SERVER;
            args.push(format!("--mcp-config={config}"));
            args.push(format!("--allowedTools=mcp__{server}"));
            let plan = vibe_config::agents::SESSION_PLAN_PROMPT;
            system = Some(match system {
                // One line, like `session_prompt`: it is passed as an
                // argument, and shims (cmd.exe) may cut it at a newline.
                Some(p) => format!("{p} {plan}"),
                None => plan.to_string(),
            });
        }
        if let Some(prompt) = system {
            args.push("--append-system-prompt".into());
            args.push(prompt);
        }
        *s.hook_token.lock().unwrap_or_else(|e| e.into_inner()) = token;
        let (set, remove) = own_env(&r.env);
        env.extend(set);
        Ok((args, env, remove))
    }

    /// `--plugin-dir <dir>` for each Claude Code plugin of the Vibe plugins
    /// the session's worktree enables (`.vibe/plugins.toml`; when it has
    /// none, the project's main checkout's, where Settings → Plugins writes
    /// it), on every start. Under `--strict-mcp-config` (plan threads, spikes) Claude
    /// skips plugin MCP servers, so they are passed with `--mcp-config` as
    /// well. Problems never stop the start: they are logged and become the
    /// session's [`SessionInfo::warnings`] (replaced on every start).
    fn plugin_args(&self, s: &Session, spec: &AgentSpec, command: &Path) -> Vec<String> {
        let r = &s.record;
        let plugins_dir = self.config.state_dir.join(crate::plugins::PLUGINS_DIR);
        let main = self.projects.path_of(&r.project_id).ok();
        let root = vibe_plugin::plugins_root(&r.worktree_path, main.as_deref());
        let plugins = crate::plugins::ClaudePlugins::for_worktree(&plugins_dir, root);
        let mut warnings = plugins.warnings.clone();
        let mut args = Vec::new();
        if !plugins.dirs.is_empty() {
            if crate::agent_env::supports_flag(command, crate::plugins::PLUGIN_DIR_FLAG) {
                args = plugins.args();
                let strict = r
                    .extra_args
                    .iter()
                    .chain(&spec.args)
                    .any(|a| a == "--strict-mcp-config");
                if strict && let Some(config) = plugins.mcp_config(&mut warnings) {
                    args.push(format!("--mcp-config={config}"));
                }
            } else {
                warnings.push(format!(
                    "This Claude Code ({}) has no {} flag, so the project's plugins \
                     were left out. Update Claude Code (`claude update`).",
                    command.display(),
                    crate::plugins::PLUGIN_DIR_FLAG
                ));
            }
        }
        for w in &warnings {
            eprintln!("vibe-core: session {}: {w}", r.id);
        }
        s.meta().warnings = warnings;
        args
    }

    /// The `--mcp-config` JSON registering the session's plan tool server
    /// (see [`HookSetup::session_mcp`]): for every Claude code session,
    /// with issues or not (they can be added while it runs), once the
    /// daemon set it up.
    fn session_mcp_config(&self, s: &Session, spec: &AgentSpec) -> Option<String> {
        let r = &s.record;
        if spec.hooks != HookFlavor::Claude || r.kind != SessionKind::Code {
            return None;
        }
        let hooks = self.hooks()?;
        let (command, rest) = hooks.session_mcp.split_first()?;
        let mut args = rest.to_vec();
        args.extend(["--session".to_string(), r.id.clone()]);
        args.extend(r.session_mcp_args.iter().cloned());
        let config = serde_json::json!({
            "mcpServers": {
                vibe_config::agents::SESSION_MCP_SERVER: {
                    "type": "stdio",
                    "command": command,
                    "args": args,
                }
            }
        });
        Some(config.to_string())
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

    /// Claude Code's transcript dir (normally `~/.claude/projects`), read
    /// to import console turns into the chat log; `None` (the default)
    /// never reads it.
    pub fn set_transcript_root(&self, root: Option<PathBuf>) {
        *self
            .transcript_root
            .write()
            .unwrap_or_else(|e| e.into_inner()) = root;
    }

    /// The ACP sessions' hooks, titles and client events, in order and
    /// never dropped (the daemon applies hooks through its telemetry). Can
    /// be taken once; `None` after that.
    pub fn take_acp_notices(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<AcpNotice>> {
        self.acp_notices_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Chat events and chat status changes of every session, from now on.
    pub fn subscribe_chat(&self) -> broadcast::Receiver<ChatNotice> {
        self.chat_notices.subscribe()
    }

    /// Claude Code's transcript dir, as set by
    /// [`set_transcript_root`](Self::set_transcript_root).
    pub fn transcript_root(&self) -> Option<PathBuf> {
        self.transcript_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Clone the cache folders the project's enabled plugins list in
    /// `worktree_clone` (Unity's `Library`, Godot's `.godot`) from the main
    /// checkout `repo` into the new `worktree`, before the agent starts.
    /// Only where the two can share blocks ([`vibe_git::clone::can_clone`]):
    /// elsewhere nothing is copied, as a full copy of a cache would cost
    /// more than the engine rebuilding it. Folders main doesn't have are
    /// skipped; a folder that fails or isn't done in
    /// [`CACHE_CLONE_TIMEOUT`] is left out whole. Never fails the create:
    /// it only logs. Returns the clone's thread when it timed out and is
    /// still stopping: join it before removing `worktree`.
    pub fn clone_plugin_caches(
        &self,
        repo: &Path,
        worktree: &Path,
    ) -> Option<vibe_git::clone::CloneStraggler> {
        let plugins_dir = self.config.state_dir.join(crate::plugins::PLUGINS_DIR);
        let root = vibe_plugin::plugins_root(worktree, Some(repo));
        let paths = crate::plugins::worktree_clone_paths(&plugins_dir, root);
        if paths.is_empty() {
            return None;
        }
        let wt = worktree.display();
        if !vibe_git::clone::can_clone(repo, worktree) {
            eprintln!(
                "vibe-core: worktree {wt}: plugin caches {} not cloned (no block cloning \
                 here, and they are never copied)",
                paths.join(", ")
            );
            return None;
        }
        let started = Instant::now();
        let (results, straggler) =
            vibe_git::clone::clone_trees_joinable(repo, worktree, &paths, CACHE_CLONE_TIMEOUT);
        for (rel, outcome) in results {
            use vibe_git::clone::TreeOutcome;
            match outcome {
                TreeOutcome::Cloned(s) => eprintln!(
                    "vibe-core: worktree {wt}: cloned plugin cache {rel}: {} files, \
                     {:.1} MiB ({} symlinks or special files left out)",
                    s.files,
                    s.bytes as f64 / (1024.0 * 1024.0),
                    s.skipped
                ),
                // Nothing to clone: quietly so.
                TreeOutcome::Missing => {}
                TreeOutcome::Exists => eprintln!(
                    "vibe-core: worktree {wt}: plugin cache {rel} already exists there, left alone"
                ),
                TreeOutcome::Failed(e) => eprintln!(
                    "vibe-core: worktree {wt}: plugin cache {rel} not cloned (skipped, not \
                     copied): {e}"
                ),
                TreeOutcome::TimedOut => eprintln!(
                    "vibe-core: worktree {wt}: plugin cache {rel} not cloned within {}s; \
                     starting without it",
                    CACHE_CLONE_TIMEOUT.as_secs()
                ),
            }
        }
        eprintln!(
            "vibe-core: worktree {wt}: plugin caches done in {:.1}s",
            started.elapsed().as_secs_f64()
        );
        straggler
    }

    /// Where [`create`](Self::create) puts the worktree of session `id` of
    /// project `project_id` (not a scratch session):
    /// `<worktrees root>/<project>/<id>`, except for a project on another
    /// volume that can clone files, whose worktrees go next to it (see
    /// [`worktree_dir`]) so they can share its blocks.
    pub fn worktree_path_for(&self, project_id: &str, id: &str) -> PathBuf {
        let root = self.config.worktrees_root();
        match self.projects.path_of(project_id) {
            Ok(repo) => worktree_dir(&root, &repo, project_id, id, |repo, dir| {
                !vibe_git::clone::same_volume(repo, &root) && vibe_git::clone::can_clone(repo, dir)
            }),
            Err(_) => root.join(project_id).join(id),
        }
    }

    /// Count what the session's transcript holds now as already in the
    /// chat log (e.g. a teammate's conversation the caller put there
    /// itself): a later switch to the chat view imports only what comes
    /// after.
    pub fn transcript_imported(&self, session_id: &str) -> Result<()> {
        let s = self.session(session_id)?;
        self.mark_transcript_imported(&s);
        Ok(())
    }

    /// The session's transcript: `<root>/<any project dir>/<id>.jsonl`.
    /// `None` if not found or no root is set.
    pub fn find_transcript(&self, session_id: &str) -> Option<PathBuf> {
        let root = self
            .transcript_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let name = format!("{session_id}.jsonl");
        fs::read_dir(&root)
            .ok()?
            .flatten()
            .map(|d| d.path().join(&name))
            .find(|p| p.is_file())
    }

    /// Whether the conversation can be resumed: its transcript exists (or
    /// can't be checked).
    fn conversation_exists(&self, session_id: &str) -> bool {
        let known = self
            .transcript_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        !known || self.find_transcript(session_id).is_some()
    }

    /// Move the session between the console (PTY) and the conversation
    /// view. See `ClientMsg::SwitchView`: to the console while a chat turn
    /// runs, the switch waits for the turn to end
    /// ([`finish_pending_switch`](Self::finish_pending_switch) makes it).
    pub fn switch_view(&self, session_id: &str, view: ViewMode) -> Result<SessionInfo> {
        self.switch_view_inner(session_id, view, false)
    }

    /// [`switch_view`](Self::switch_view) without waiting: a running chat
    /// turn is interrupted (`ClientMsg::SwitchViewNow`).
    pub fn switch_view_now(&self, session_id: &str, view: ViewMode) -> Result<SessionInfo> {
        self.switch_view_inner(session_id, view, true)
    }

    /// Make a switch to the console that waited for a chat turn, once that
    /// turn is over. `Some` (the new info) when it switched.
    pub fn finish_pending_switch(&self, session_id: &str) -> Result<Option<SessionInfo>> {
        let s = self.session(session_id)?;
        if !s.chat.pending_console() || s.chat.turn_active() {
            return Ok(None);
        }
        let _op = lock_op(&s.chat);
        if !s.chat.pending_console() || s.chat.turn_active() {
            return Ok(None);
        }
        s.chat.set_pending_console(false);
        if s.rt.status() == SessionStatus::Ended || s.record.acp || !s.chat_view() {
            s.chat.notify_status();
            return Ok(None);
        }
        eprintln!("vibe-core: {session_id}: the chat turn ended, switching to the console");
        let r = self.to_console(&s, session_id);
        s.chat.notify_status();
        r.map(|()| Some(info(&s)))
    }

    /// Whether a pending switch of `session_id` could be made now (cheap,
    /// no lock held: [`finish_pending_switch`](Self::finish_pending_switch)
    /// checks again).
    pub fn pending_switch_due(&self, session_id: &str) -> bool {
        self.session(session_id)
            .is_ok_and(|s| s.chat.pending_console() && !s.chat.turn_active())
    }

    fn switch_view_inner(
        &self,
        session_id: &str,
        view: ViewMode,
        now: bool,
    ) -> Result<SessionInfo> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        if s.rt.status() == SessionStatus::Ended {
            return Err(CoreError::SessionNotFound(session_id.to_string()));
        }
        if s.record.acp {
            return match view {
                ViewMode::Chat => Ok(info(&s)),
                ViewMode::Console => Err(CoreError::Invalid(format!(
                    "{} is an ACP agent: its sessions have no console view",
                    s.record.agent
                ))),
            };
        }
        match view {
            ViewMode::Chat if s.chat_view() => {
                if s.chat.set_pending_console(false) {
                    eprintln!(
                        "vibe-core: {session_id}: the pending switch to the console is cancelled"
                    );
                    s.chat.notify_status();
                }
            }
            ViewMode::Chat => {
                let spec = self.agent_spec(&s)?;
                if spec.hooks != HookFlavor::Claude {
                    return Err(CoreError::Invalid(format!(
                        "agent {} has no conversation view",
                        spec.name
                    )));
                }
                // The view first, so the console agent's exit never shows
                // as the session's status.
                self.set_chat_view(&s, true)?;
                quit_console(&s.rt);
                if let Err(e) = s.rt.stop() {
                    let _ = self.set_chat_view(&s, false);
                    return Err(e);
                }
                if let Err(e) = self.import_transcript(&s) {
                    eprintln!("vibe-core: importing the transcript of {session_id}: {e}");
                }
                s.chat.notify_status();
            }
            ViewMode::Console if s.chat_view() => {
                if !now && s.chat.turn_active() {
                    // Never cut the user's turn short: switch once it ends.
                    if s.chat.set_pending_console(true) {
                        eprintln!(
                            "vibe-core: {session_id}: a chat turn is running, switching to the console when it ends"
                        );
                        s.chat.notify_status();
                    }
                    return Ok(info(&s));
                }
                if s.chat.turn_active() {
                    eprintln!(
                        "vibe-core: {session_id}: switching to the console now, interrupting the chat turn"
                    );
                }
                s.chat.set_pending_console(false);
                let r = self.to_console(&s, session_id);
                s.chat.notify_status();
                r?;
            }
            ViewMode::Console => {}
        }
        Ok(info(&s))
    }

    /// Stop the chat process and restart the agent in the terminal, then
    /// flip the view. The caller holds `op` and announces the change.
    fn to_console(&self, s: &Session, session_id: &str) -> Result<()> {
        s.chat.stop()?;
        self.mark_transcript_imported(s);
        // Start the console before flipping the view, so the old console's
        // exit status never shows. (`op` keeps a chat process from starting
        // meanwhile.)
        let launched = if s.rt.is_running() {
            Ok(())
        } else {
            self.agent_spec(s).and_then(|spec| {
                let command = self.resolve_command(&spec.command)?;
                let resume = self.conversation_exists(session_id);
                self.launch(s, &spec, &command, resume, None)
            })
        };
        self.set_chat_view(s, false)?;
        launched
    }

    /// Append events to a session's chat log and announce them.
    pub fn chat_record(&self, session_id: &str, events: Vec<ChatEvent>) -> Result<()> {
        self.session(session_id)?.chat.record(events).map(drop)
    }

    /// Send a user message to a chat-view session (starting Claude if
    /// needed). The `UserMessage` is logged before Claude sees it.
    pub fn chat_send(&self, session_id: &str, blocks: Vec<ContentBlock>) -> Result<()> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        if !s.chat_view() {
            return Err(CoreError::WrongView(format!(
                "session {session_id} is in the console view"
            )));
        }
        if s.record.acp {
            return self.acp_send(&s, blocks);
        }
        let worktree = s.record.worktree_path.clone();
        let line = vibe_agent::chat::user_message_line(&blocks, |p| attachment_path(&worktree, p))
            .map_err(CoreError::Invalid)?;
        if !s.chat.is_running() {
            if s.rt.is_running() {
                // Never two writers on one conversation.
                return Err(CoreError::AlreadyRunning(session_id.to_string()));
            }
            let launch = self.chat_launch(&s)?;
            s.chat.start(&launch)?;
        }
        s.chat.record(vec![ChatEvent::UserMessage {
            id: Uuid::new_v4().to_string(),
            blocks,
        }])?;
        if let Err(e) = s.chat.send(&line) {
            let _ = s.chat.record(vec![ChatEvent::Error {
                message: e.to_string(),
            }]);
            return Err(e);
        }
        Ok(())
    }

    /// Stop the current turn: Claude's interrupt in the chat view, Escape
    /// in the console. Fine when nothing runs.
    pub fn interrupt(&self, session_id: &str) -> Result<()> {
        let s = self.session(session_id)?;
        let _op = lock_op(&s.chat);
        if s.record.acp {
            s.acp.interrupt();
        } else if s.chat_view() {
            s.chat.interrupt("client request (Interrupt)");
        } else if s.rt.is_running() {
            s.rt.write_input(b"\x1b")?;
        }
        Ok(())
    }

    /// A page of the session's chat log (see `ClientMsg::ChatHistory`).
    pub fn chat_history(
        &self,
        session_id: &str,
        before: Option<u64>,
        limit: u32,
    ) -> Result<(Vec<ChatEntry>, bool)> {
        self.session(session_id)?.chat.history(before, limit)
    }

    /// Keep `.vibe/` (chat attachments) out of git for the session's
    /// repository, through its `.git/info/exclude`.
    pub fn exclude_vibe_dir(&self, session_id: &str) -> Result<()> {
        let s = self.session(session_id)?;
        if s.record.scratch {
            return Ok(());
        }
        git_exclude(
            &s.record.worktree_path,
            "/.vibe/",
            "Vibe IDE chat attachments",
        )
    }

    fn agent_spec(&self, s: &Session) -> Result<AgentSpec> {
        self.spec_named(&s.record.agent)
    }

    /// Start the session's ACP agent (resuming its ACP session if it can).
    /// The caller holds `op`.
    fn start_acp(&self, s: &Session, spec: &AgentSpec, command: &Path) -> Result<()> {
        let r = &s.record;
        let (env, env_remove) = own_env(&r.env);
        let launch = AcpLaunch {
            command: command.to_path_buf(),
            args: spec.render_acp_args(&r.id, &r.extra_args),
            cwd: r.worktree_path.clone(),
            path_env: self.agent_path.clone(),
            env,
            env_remove,
            agent: r.agent.clone(),
            auto_approve: self.agent_table().acp_auto_approve,
            setup_timeout: crate::acp::SETUP_TIMEOUT,
        };
        s.acp.start(&launch)
    }

    /// Send a user message to an ACP session, starting its agent if
    /// needed. The caller holds `op`.
    fn acp_send(&self, s: &Session, blocks: Vec<ContentBlock>) -> Result<()> {
        let worktree = s.record.worktree_path.clone();
        // Same checks as for Claude (image types and sizes, attachments
        // inside the worktree).
        vibe_agent::chat::user_message_line(&blocks, |p| attachment_path(&worktree, p))
            .map_err(CoreError::Invalid)?;
        let mut resolved = blocks.clone();
        for b in &mut resolved {
            if let ContentBlock::File { path, .. } = b {
                *path = attachment_path(&worktree, path).map_err(CoreError::Invalid)?;
            }
        }
        if !s.acp.is_running() {
            let spec = self.agent_spec(s)?;
            let command = self.resolve_command(&spec.command)?;
            self.start_acp(s, &spec, &command)?;
        }
        if s.meta().title.is_none()
            && let Some(title) = first_line_title(&blocks)
        {
            s.meta().title = Some(title);
            let _ = self.persist(&self.lock());
        }
        s.chat.record(vec![ChatEvent::UserMessage {
            id: Uuid::new_v4().to_string(),
            blocks,
        }])?;
        if let Err(e) = s.acp.prompt(Prompt { blocks: resolved }) {
            let _ = s.chat.record(vec![ChatEvent::Error {
                message: e.to_string(),
            }]);
            return Err(e);
        }
        Ok(())
    }

    /// Answer a permission request an ACP agent asked (see
    /// `acp_auto_approve`). `NotFound` if it isn't waiting.
    pub fn permission_reply(&self, session_id: &str, request_id: &str, allow: bool) -> Result<()> {
        let s = self.session(session_id)?;
        if s.acp.permission_reply(request_id, allow) {
            Ok(())
        } else {
            Err(CoreError::NotFound(format!(
                "permission request {request_id}"
            )))
        }
    }

    fn set_chat_view(&self, s: &Session, on: bool) -> Result<()> {
        s.meta().chat_view = on;
        if let Err(e) = self.persist(&self.lock()) {
            s.meta().chat_view = !on;
            return Err(e);
        }
        Ok(())
    }

    /// How to run the session's agent headless (`claude -p` stream-json),
    /// with the hook settings and a fresh hook token.
    fn chat_launch(&self, s: &Session) -> Result<ChatLaunch> {
        let spec = self.agent_spec(s)?;
        let command = self.resolve_command(&spec.command)?;
        let r = &s.record;
        let (hook_args, env, env_remove) = self.hook_args(s, &spec, &command)?;
        // Prompts reach the IDE only for a Claude code session that doesn't
        // skip permissions and has the hook socket (`permission-mcp` uses
        // the hook environment to reach the daemon).
        let hooks = self.hooks();
        let vibed = hooks
            .as_ref()
            .filter(|_| {
                spec.protocol == AgentProtocol::Claude
                    && spec.hooks == HookFlavor::Claude
                    && r.kind == SessionKind::Code
                    && !self.agent_table().claude.skip_permissions
            })
            .and_then(|h| h.command.first())
            .map(String::as_str);
        let permission_args = chat_permission_args(vibed);
        let mut base: Vec<String> = CHAT_ARGS
            .iter()
            .filter(|a| {
                !OPTIONAL_CHAT_ARGS.contains(a) || crate::agent_env::supports_flag(&command, a)
            })
            .map(|a| a.to_string())
            .collect();
        if spec.protocol == AgentProtocol::Claude {
            for (flag, value) in HIDDEN_CHAT_ARGS {
                if crate::agent_env::accepts_hidden_flag(&command, flag) {
                    base.extend([flag.to_string(), value.to_string()]);
                }
            }
        }
        let chat_args = |resume: bool| {
            let mut args = base.clone();
            args.extend(permission_args.iter().cloned());
            args.extend(spec.render_args(&r.id, resume, &r.extra_args));
            args.extend(hook_args.iter().cloned());
            args
        };
        Ok(ChatLaunch {
            command,
            resume_args: chat_args(true),
            fresh_args: chat_args(false),
            cwd: r.worktree_path.clone(),
            path_env: self.agent_path.clone(),
            env,
            env_remove,
        })
    }

    /// Bring console turns typed since the last import into the chat log
    /// (the whole conversation the first time, capped).
    fn import_transcript(&self, s: &Session) -> Result<()> {
        let id = &s.record.id;
        let Some(path) = self.find_transcript(id) else {
            return Ok(());
        };
        let dir = self.session_dir(id);
        let mut state = ImportState::load(&dir);
        if state.path.as_ref() != Some(&path) {
            state = ImportState {
                path: Some(path.clone()),
                offset: 0,
            };
        }
        let (text, offset) =
            crate::chat::read_new_lines(&path, state.offset, crate::chat::IMPORT_TAIL_BYTES)?;
        let events = vibe_agent::chat::import_transcript(text.lines());
        s.chat.record_quietly(events)?;
        state.offset = offset;
        state.save(&dir)
    }

    /// The chat log already has everything in the transcript (the chat
    /// process wrote it): later imports start after it.
    fn mark_transcript_imported(&self, s: &Session) {
        let id = &s.record.id;
        let Some(path) = self.find_transcript(id) else {
            return;
        };
        let dir = self.session_dir(id);
        let mut state = ImportState::load(&dir);
        if state.path.as_ref() != Some(&path) {
            state.path = Some(path.clone());
            state.offset = 0;
        }
        if let Ok((_, offset)) = crate::chat::read_new_lines(&path, state.offset, 1 << 20) {
            state.offset = offset;
            if let Err(e) = state.save(&dir) {
                eprintln!("vibe-core: chat import state of {id}: {e}");
            }
        }
    }

    /// Hang up every running agent and wait briefly; SIGKILL stragglers.
    /// Also run on drop.
    pub fn shutdown(&self) {
        self.tools.shutdown(SHUTDOWN_GRACE);
        self.runs.shutdown(SHUTDOWN_GRACE);
        let sessions: Vec<_> = self.lock().values().cloned().collect();
        for s in &sessions {
            s.rt.hangup();
            s.chat.hangup();
            s.acp.hangup();
        }
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        for s in &sessions {
            if !s.rt.wait_stopped(deadline) {
                let _ = s.rt.stop();
            }
            s.chat.reap(deadline);
            s.acp.reap(deadline);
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
        write_atomic_with_backup(&self.config.state_dir.join(SESSIONS_FILE), &json)?;
        Ok(())
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Extra agent arguments, environment, and variables to remove from it.
type HookLaunch = (Vec<String>, Vec<(String, String)>, Vec<String>);

/// [`CreateOpts::env`] as variables to set and variables to remove.
fn own_env(env: &[(String, Option<String>)]) -> (Vec<(String, String)>, Vec<String>) {
    let mut set = Vec::new();
    let mut remove = Vec::new();
    for (k, v) in env {
        match v {
            Some(v) => set.push((k.clone(), v.clone())),
            None => remove.push(k.clone()),
        }
    }
    (set, remove)
}

/// Ask a console Claude to quit the way a user would: Ctrl-C presses
/// (the first stops a running turn, the next ones exit), so it saves its
/// transcript before going. Then waits up to [`CONSOLE_QUIT_GRACE`]; the
/// caller stops whatever is left.
fn quit_console(rt: &Runtime) {
    for _ in 0..3 {
        if !rt.is_running() || rt.write_input(b"\x03").is_err() {
            return;
        }
        if rt.wait_stopped(Instant::now() + CONSOLE_QUIT_PRESS) {
            return;
        }
    }
    rt.wait_stopped(Instant::now() + CONSOLE_QUIT_GRACE);
}

/// Hold the session's view/process lock (see [`ChatRuntime::op`]).
fn lock_op(chat: &ChatRuntime) -> MutexGuard<'_, ()> {
    chat.op.lock().unwrap_or_else(|e| e.into_inner())
}

/// `rel` (a chat `File` block's worktree-relative path) as an absolute
/// path of an existing file inside `worktree`.
fn attachment_path(worktree: &Path, rel: &str) -> std::result::Result<String, String> {
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "attachment path must be inside the worktree: {rel}"
        ));
    }
    let root = worktree
        .canonicalize()
        .map_err(|e| format!("{}: {e}", worktree.display()))?;
    let full = root
        .join(p)
        .canonicalize()
        .map_err(|e| format!("attachment {rel}: {e}"))?;
    if !full.starts_with(&root) || !full.is_file() {
        return Err(format!("attachment {rel} is not a file in the worktree"));
    }
    Ok(full.to_string_lossy().into_owned())
}

/// Longest title taken from a first message.
const MESSAGE_TITLE_MAX: usize = 60;

/// A session title from the first line of a message's text, if any.
fn first_line_title(blocks: &[ContentBlock]) -> Option<String> {
    let text = blocks.iter().find_map(|b| match b {
        ContentBlock::Text(t) => t.lines().map(str::trim).find(|l| !l.is_empty()),
        _ => None,
    })?;
    if text.chars().count() <= MESSAGE_TITLE_MAX {
        return Some(text.to_string());
    }
    let cut: String = text.chars().take(MESSAGE_TITLE_MAX - 1).collect();
    Some(format!("{}…", cut.trim_end()))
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

/// Where session `id`'s worktree of the project at `repo` goes:
/// `<repo's parent>/.vibe-worktrees/<project>/<id>` when `next_to(repo,
/// that folder)` says so (vibed: the project is on another volume than
/// `root`, and that volume clones files), else `<root>/<project>/<id>`.
/// A project at a volume's root (no parent) always uses `root`.
pub fn worktree_dir(
    root: &Path,
    repo: &Path,
    project_id: &str,
    id: &str,
    next_to: impl FnOnce(&Path, &Path) -> bool,
) -> PathBuf {
    if let Some(parent) = repo.parent().filter(|p| !p.as_os_str().is_empty()) {
        let dir = parent.join(EXTERNAL_WORKTREES_DIR);
        if next_to(repo, &dir) {
            return dir.join(project_id).join(id);
        }
    }
    root.join(project_id).join(id)
}

/// After a worktree is gone: remove its project folder if that is now
/// empty, and the `.vibe-worktrees` folder above it too when it was the
/// last project there. Never anything that still holds files.
fn remove_empty_worktree_dirs(worktree: &Path) {
    let Some(project_dir) = worktree.parent() else {
        return;
    };
    if fs::remove_dir(project_dir).is_err() {
        return;
    }
    if let Some(top) = project_dir.parent()
        && top.file_name() == Some(OsStr::new(EXTERNAL_WORKTREES_DIR))
    {
        let _ = fs::remove_dir(top);
    }
}

/// What `end` says about a branch cleanup kept.
fn kept_note(branch: &str) -> String {
    format!("Kept branch {branch}: it has commits that aren't merged.")
}

/// Files of a removed worktree that stayed on disk, locked by another
/// process (Windows); the first few are named.
fn left_files_note(left: &[PathBuf]) -> String {
    const SHOWN: usize = 5;
    let mut names: Vec<String> = left
        .iter()
        .take(SHOWN)
        .map(|p| p.display().to_string())
        .collect();
    if left.len() > SHOWN {
        names.push(format!("and {} more", left.len() - SHOWN));
    }
    format!(
        "Couldn't delete some of the worktree's files (another program has them open); delete them by hand: {}",
        names.join(", ")
    )
}

fn info(s: &Session) -> SessionInfo {
    let r = &s.record;
    let chat_view = s.chat_view();
    let status = match s.rt.status() {
        SessionStatus::Ended => SessionStatus::Ended,
        _ if s.is_unavailable() => SessionStatus::Unavailable {
            missing: r.worktree_path.to_string_lossy().into_owned(),
        },
        _ if chat_view => s.chat.status(),
        other => other,
    };
    // One guard: a second `s.meta()` in the literal below would deadlock
    // (temporaries live to the end of the statement).
    let (title, warnings) = {
        let meta = s.meta();
        let mut warnings = meta.sticky_warnings.clone();
        warnings.extend(meta.warnings.iter().cloned());
        (meta.title.clone(), warnings)
    };
    SessionInfo {
        id: r.id.clone(),
        project_id: r.project_id.clone(),
        title,
        branch: r.branch.clone(),
        worktree_path: r.worktree_path.to_string_lossy().into_owned(),
        agent: r.agent.clone(),
        status,
        view: if chat_view {
            ViewMode::Chat
        } else {
            ViewMode::Console
        },
        files: Vec::new(),
        created_at: r.created_at,
        editing: Vec::new(),
        pending_view: s.chat.pending_console().then_some(ViewMode::Console),
        kind: r.kind.clone(),
        issues: r.issues.clone(),
        warnings,
    }
}

/// `Invalid` for a scratch session ([`CreateOpts::workdir`]): it has no
/// git.
fn no_scratch(s: &Session) -> Result<()> {
    match s.record.scratch {
        true => Err(CoreError::Invalid(format!(
            "session {} has no git worktree",
            s.record.id
        ))),
        false => Ok(()),
    }
}

/// `archive.json`; an unreadable one falls back to its backup, see
/// [`load_json_with_backup`].
fn load_archive(path: &Path) -> Result<ArchiveFile> {
    Ok(load_json_with_backup(path)?.value)
}

/// 244 random bits from the OS (two v4 UUIDs), hex-encoded.
fn new_token() -> Result<String> {
    Ok(format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    ))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `mkdir -p` with new directories (and the leaf) owner-only. On Windows
/// a plain `mkdir -p`: the dirs live in the user's profile, which other
/// users can't read.
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)?;
    Ok(())
}

/// `sessions.json`; an unreadable one (a crash can leave it truncated)
/// is saved aside and the backup loaded, see [`load_json_with_backup`].
fn load_file(path: &Path) -> Result<SessionsFile> {
    Ok(load_json_with_backup(path)?.value)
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

#[cfg(test)]
mod worktree_place_tests {
    use super::*;

    #[test]
    fn worktrees_go_next_to_a_project_only_when_asked() {
        let root = Path::new("/p/.worktrees");
        let repo = Path::new("/mnt/e/Games/MyGame");
        let mut seen = None;
        let next = worktree_dir(root, repo, "MyGame-1", "s1", |r, d| {
            seen = Some((r.to_path_buf(), d.to_path_buf()));
            true
        });
        assert_eq!(
            next,
            PathBuf::from("/mnt/e/Games/.vibe-worktrees/MyGame-1/s1")
        );
        assert_eq!(
            seen,
            Some((repo.into(), PathBuf::from("/mnt/e/Games/.vibe-worktrees")))
        );
        let usual = worktree_dir(root, repo, "MyGame-1", "s1", |_, _| false);
        assert_eq!(usual, PathBuf::from("/p/.worktrees/MyGame-1/s1"));
        // A project at a volume's root has no folder to sit next to.
        let at_root = worktree_dir(root, Path::new("/"), "x", "s1", |_, _| true);
        assert_eq!(at_root, PathBuf::from("/p/.worktrees/x/s1"));
    }

    #[test]
    fn cleanup_removes_only_empty_worktree_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join(EXTERNAL_WORKTREES_DIR);
        let a = top.join("proj").join("s1");
        let b = top.join("proj").join("s2");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::remove_dir(&a).unwrap();
        remove_empty_worktree_dirs(&a);
        assert!(b.is_dir(), "a sibling session keeps the project folder");
        fs::remove_dir(&b).unwrap();
        remove_empty_worktree_dirs(&b);
        assert!(!top.exists(), "the last one takes .vibe-worktrees along");
        assert!(tmp.path().is_dir());

        // Under the projects root, .worktrees itself stays.
        let root = tmp.path().join(".worktrees");
        let c = root.join("proj").join("s3");
        fs::create_dir_all(&c).unwrap();
        fs::remove_dir(&c).unwrap();
        remove_empty_worktree_dirs(&c);
        assert!(!root.join("proj").exists());
        assert!(root.is_dir());
    }
}
