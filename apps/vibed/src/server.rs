//! The daemon: lock, sockets, accept loops, session-update poller, shutdown.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinSet;
use vibe_agent::Touched;
use vibe_core::{AcpNotice, ChatNotice};
use vibe_core::{
    Config, CoreError, HookSetup, ProjectManager, SessionManager, prepare_socket_path,
};
use vibe_git::{CliGit, GitError};
use vibe_ipc::Listener;
use vibe_proto::{
    AgentEvent, ChangedFile, ChatEvent, ErrorCode, ProjectInfo, SessionInfo, SessionStatus,
};

use crate::conn;
use crate::hooks::{self, Telemetry};
use crate::lock::DaemonLock;

/// The `vibed` subcommand agents run as their hook.
pub const HOOK_SUBCOMMAND: &str = "hook";
/// The `vibed` subcommand issue sessions run as their plan tool server.
pub const SESSION_MCP_SUBCOMMAND: &str = "session-mcp";

/// How often sessions are polled for status/title/file changes.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// A live session whose output hasn't moved still has its changed files
/// re-read this often, so changes made without terminal output (e.g. a
/// commit from another shell) show up.
pub const FILES_REFRESH: Duration = Duration::from_secs(10);
/// Quiet time after a worktree change before its files are re-read.
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(150);
/// Pushes buffered per connection before it lags.
const UPDATES_CAPACITY: usize = 256;

/// Internal counters, for tests and diagnostics.
#[derive(Debug, Default)]
pub struct Stats {
    input_writers_started: AtomicU64,
}

impl Stats {
    /// PTY input writer threads started since the daemon was bound. There
    /// is one per (connection, session) that received input.
    pub fn input_writers_started(&self) -> u64 {
        self.input_writers_started.load(Ordering::SeqCst)
    }

    pub(crate) fn input_writer_started(&self) {
        self.input_writers_started.fetch_add(1, Ordering::SeqCst);
    }
}

/// Everything a connection needs. Shared behind an `Arc`.
pub(crate) struct State {
    pub config: Config,
    pub projects: Arc<ProjectManager>,
    pub sessions: Arc<SessionManager>,
    pub host: String,
    /// `SessionUpdated` / `AgentEvent` fan-out to every authenticated
    /// connection.
    pub updates: broadcast::Sender<Push>,
    /// Latest changed files per session (fills `ListSessions`).
    pub files: Mutex<FilesCache>,
    /// What was last broadcast per session, so the poller and the watcher
    /// never announce the same state twice. See [`State::publish`].
    pub published: Mutex<HashMap<String, SessionInfo>>,
    /// Worktree watcher; `None` if it couldn't start (polling only).
    pub watcher: Option<vibe_watch::Watcher>,
    pub stats: Arc<Stats>,
    /// Recently diffed file text, for `ExpandDiff`.
    pub diff_cache: crate::diff::DiffCache,
    /// Sessions with a merge in flight (one at a time per session).
    pub merging: crate::merge::MergeLocks,
    /// Hook-driven attribution and "editing now" state.
    pub telemetry: Telemetry,
    /// Serializes edits of `config.toml` (see `crate::agents`).
    pub config_edit: Mutex<()>,
    /// New app builds for the clients (see `crate::updates`).
    pub updater: Arc<crate::updates::Updater>,
    /// Server readiness, setup terminals and connectors (see
    /// `crate::setup`).
    pub setup: Arc<crate::setup::Setup>,
    /// Plan limits agents reported (see `crate::limits`).
    pub limits: Arc<crate::limits::Limits>,
    /// Token usage read from Claude's transcripts (see `crate::usage`).
    pub usage: Arc<crate::usage::store::UsageStore>,
    /// API prices for the usage history: built in, under `[usage.prices]`.
    pub pricing: crate::usage::pricing::Pricing,
    /// Sessions' runs (the Run button; see `crate::runs`).
    pub runs: Arc<crate::runs::Runs>,
    /// The issue planner's inbox, drafts and spikes (`<state>/plans`).
    pub plans: vibe_plan::PlanStore,
    /// Live plans of sessions started from issues (see
    /// `crate::session_plan`).
    pub session_plans: Arc<crate::session_plan::SessionPlans>,
    /// Claude Code's user-scope files the Claude page edits (see
    /// `crate::memory` and `crate::mcp`).
    pub claude_paths: Mutex<ClaudePaths>,
    /// Claude chat-view permission prompts waiting for an answer (see
    /// `crate::permissions`).
    pub permissions: crate::permissions::Permissions,
    /// Server load for the system pill, sampled while watched (see
    /// `crate::sysstats`).
    pub sysstats: crate::sysstats::SysStats,
    /// The notification hub (see `crate::notify`).
    pub notify: crate::notify::Hub,
    /// Recurring jobs and their runs (see `crate::schedules`).
    pub schedules: Arc<crate::schedules::Schedules>,
    /// Open pull requests per project, as last listed (see
    /// `crate::pull_requests`).
    pub pull_requests: crate::pull_requests::PrCache,
    /// "Import from GitHub": the cached repo list (see
    /// `crate::import_github`).
    pub imports: crate::import_github::Imports,
    /// Projects' filesystem, clone support and size, probed in the
    /// background (see `crate::storage`).
    pub storage: crate::storage::StorageCache,
}

/// Where Claude Code keeps its user-scope files.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClaudePaths {
    /// `~/.claude` (`$CLAUDE_CONFIG_DIR`): `CLAUDE.md` and the projects'
    /// memory folders. `None`: the memory requests fail.
    pub dir: Option<PathBuf>,
    /// `~/.claude.json`: the user-scope MCP servers.
    pub json: Option<PathBuf>,
}

/// Something every client should hear about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Push {
    Session(SessionInfo),
    Event {
        session_id: String,
        event: AgentEvent,
    },
    /// A chat log entry (`ServerMsg::ChatEvent`).
    Chat {
        session_id: String,
        seq: u64,
        event: ChatEvent,
    },
    /// `ServerMsg::Readiness` (boxed: it's large).
    Readiness(Box<vibe_proto::Readiness>),
    /// `ServerMsg::Connectors`.
    Connectors(Vec<vibe_proto::ConnectorStatus>),
    /// `ServerMsg::ToolUpdated`.
    Tool(vibe_proto::ToolTerminal),
    /// `ServerMsg::RunUpdated`.
    Run(vibe_proto::RunInfo),
    /// `ServerMsg::Inbox`.
    Inbox {
        project_id: String,
        ideas: Vec<vibe_proto::InboxIdea>,
    },
    /// `ServerMsg::PlanUpdated`.
    Plan(Box<vibe_proto::PlanState>),
    /// `ServerMsg::Issues`.
    Issues(Box<vibe_proto::IssueList>),
    /// `ServerMsg::SessionPlanChanged`.
    SessionPlan(Box<vibe_proto::SessionPlan>),
    /// `ServerMsg::PluginsChanged`.
    Plugins(Box<vibe_proto::PluginList>),
    /// `ServerMsg::FeedbackUpdated`.
    Feedback(Box<vibe_proto::FeedbackReport>),
    /// `ServerMsg::NotificationPosted`.
    Notification(Box<vibe_proto::Notification>),
    /// `ServerMsg::Schedules`.
    Schedules(Vec<vibe_proto::ScheduleInfo>),
    /// `ServerMsg::ScheduleRunStarted`.
    ScheduleRunStarted(Box<vibe_proto::ScheduleRun>),
    /// `ServerMsg::ScheduleRunFinished`.
    ScheduleRunFinished(Box<vibe_proto::ScheduleRun>),
    /// `ServerMsg::ProjectStorage`.
    ProjectStorage {
        project_id: String,
        storage: vibe_proto::ProjectStorage,
    },
}

impl State {
    /// `p` with its storage as last probed (a refresh queues when due).
    pub fn with_storage(&self, mut p: ProjectInfo) -> ProjectInfo {
        p.storage = self
            .storage
            .get(&p.id, std::path::Path::new(&p.path))
            .map(|probe| probe.to_proto());
        p
    }

    pub fn claude_paths(&self) -> ClaudePaths {
        self.claude_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn files(&self) -> MutexGuard<'_, FilesCache> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn published(&self) -> MutexGuard<'_, HashMap<String, SessionInfo>> {
        self.published.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Broadcast the session's current state as `SessionUpdated` unless
    /// it equals what was last broadcast for it (blocking, briefly).
    ///
    /// Status, title and files are all read here, under the publish lock,
    /// rather than passed in: the poller and the watcher both publish, and
    /// a caller holding an older snapshot must never send it after a newer
    /// one went out. `false` if the session no longer exists.
    pub(crate) fn publish(&self, id: &str) -> bool {
        let mut published = self.published();
        let Ok(mut info) = self.sessions.get(id) else {
            return false;
        };
        info.editing = self.telemetry.editing(id);
        let touched = self.sessions.touched(id).unwrap_or_default();
        let before = published.get(id).map(|old| (old.status.clone(), old.view));
        let Some(sent) = announce(&mut published, &self.files(), &touched, info) else {
            return true;
        };
        // Status or view changed: the notification hub hears of it, after
        // the update it is about and outside the publish lock.
        let before = before.filter(|(s, v)| *s != sent.status || *v != sent.view);
        let after = before.is_some().then(|| sent.clone());
        let _ = self.updates.send(Push::Session(sent));
        drop(published);
        if let (Some((status, view)), Some(after)) = (before, after) {
            self.notify.session_changed(Some((&status, view)), &after);
        }
        true
    }

    /// Push an agent event to every client.
    pub(crate) fn push_event(&self, id: &str, event: AgentEvent) {
        self.notify.agent_event(id, &event);
        let _ = self.updates.send(Push::Event {
            session_id: id.to_string(),
            event,
        });
    }

    /// `info` (as vibe-core returns it) with the cached changed files,
    /// their attribution and the "editing now" paths filled in.
    pub(crate) fn with_cached_files(&self, mut info: SessionInfo) -> SessionInfo {
        if let Some(f) = self.files().get(&info.id) {
            info.files = f.clone();
        }
        if let Ok(touched) = self.sessions.touched(&info.id) {
            vibe_agent::tracker::annotate(&touched, &mut info.files);
        }
        info.editing = self.telemetry.editing(&info.id);
        info
    }

    /// Re-read one session's changed files (blocking). `true` if they
    /// were stored (no newer read had landed meanwhile).
    fn refresh_files(&self, id: &str) -> bool {
        let seq = self.files().begin();
        match self.sessions.changed_files(id) {
            Ok(files) => self.files().store(id, seq, files),
            // E.g. git busy or the worktree briefly gone: keep the old view.
            Err(_) => false,
        }
    }
}

/// `info` with the latest cached files, if that differs from what was last
/// announced (and record it as announced).
fn announce(
    published: &mut HashMap<String, SessionInfo>,
    files: &FilesCache,
    touched: &BTreeMap<String, Touched>,
    mut info: SessionInfo,
) -> Option<SessionInfo> {
    info.files = files.get(&info.id).cloned().unwrap_or_default();
    vibe_agent::tracker::annotate(touched, &mut info.files);
    let changed = published.get(&info.id).is_none_or(|old| {
        old.status != info.status
            || old.view != info.view
            || old.title != info.title
            || old.files != info.files
            || old.editing != info.editing
    });
    changed.then(|| {
        published.insert(info.id.clone(), info.clone());
        info
    })
}

/// Changed files per session. Reads can race (poller vs watcher), so each
/// read takes a sequence number before it starts and only replaces an
/// entry from an older read.
#[derive(Debug, Default)]
pub(crate) struct FilesCache {
    entries: HashMap<String, (u64, Vec<ChangedFile>)>,
    next_seq: u64,
}

impl FilesCache {
    pub fn get(&self, id: &str) -> Option<&Vec<ChangedFile>> {
        self.entries.get(id).map(|(_, f)| f)
    }

    /// Sequence number for a read about to start.
    fn begin(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    /// Store a read started at `seq`; false if a newer one already landed.
    fn store(&mut self, id: &str, seq: u64, files: Vec<ChangedFile>) -> bool {
        match self.entries.get(id) {
            Some((at, _)) if *at > seq => false,
            _ => {
                self.entries.insert(id.to_owned(), (seq, files));
                true
            }
        }
    }

    fn retain(&mut self, keep: &HashSet<String>) {
        self.entries.retain(|id, _| keep.contains(id));
    }
}

/// A bound, not-yet-running daemon. See [`Server::bind`] and [`Server::run`].
pub struct Server {
    state: Arc<State>,
    watch_events: Option<std::sync::mpsc::Receiver<vibe_watch::WatchEvent>>,
    poll_interval: Duration,
    files_refresh: Duration,
    listener: Listener,
    socket_path: PathBuf,
    hook_listener: Listener,
    hook_socket_path: PathBuf,
    lock: DaemonLock,
}

/// Bind an endpoint only we can use (a mode 0600 unix socket, replacing a
/// stale one: we hold the daemon lock; or a per-user named pipe).
fn bind_private(path: &Path) -> anyhow::Result<Listener> {
    Listener::bind(path).with_context(|| format!("binding {}", path.display()))
}

/// The running `vibed` (for `<vibed> hook`); `None` when this process
/// isn't `vibed` (e.g. a test binary running the server in-process).
fn default_hook_exe() -> Option<PathBuf> {
    vibed_exe(std::env::current_exe().ok()?)
}

/// `exe` if it is named `vibed`. On Linux, an executable replaced while
/// running (an upgrade) reads back as "<path> (deleted)"; the new file at
/// `<path>` is the one to run.
pub(crate) fn vibed_exe(exe: PathBuf) -> Option<PathBuf> {
    let text = exe.to_string_lossy();
    let exe = match text.strip_suffix(" (deleted)") {
        Some(live) if Path::new(live).is_file() => PathBuf::from(live),
        _ => exe.clone(),
    };
    // `vibed`, or `vibed.exe` on Windows.
    (exe.file_stem()? == "vibed").then_some(exe)
}

/// The hook command for `exe`: `[exe, "hook"]`, and the plan tool server
/// of issue sessions: `[exe, "session-mcp", "--socket", <daemon socket>]`.
fn hook_setup(exe: PathBuf, socket: PathBuf, daemon_socket: &Path) -> HookSetup {
    let exe = exe.to_string_lossy().into_owned();
    HookSetup {
        command: vec![exe.clone(), HOOK_SUBCOMMAND.into()],
        socket,
        session_mcp: vec![
            exe,
            SESSION_MCP_SUBCOMMAND.into(),
            "--socket".into(),
            daemon_socket.to_string_lossy().into_owned(),
        ],
    }
}

impl Server {
    /// Load the config from `state_dir`, take the single-instance lock and
    /// bind the socket (mode 0600): `<state_dir>/vibed.sock`, or a short
    /// fallback path when that is too long for a unix socket (see
    /// [`vibe_core::socket`]). Fails if another daemon holds the lock.
    pub async fn bind(state_dir: &Path) -> anyhow::Result<Self> {
        Self::bind_with_agent_path(state_dir, || None).await
    }

    /// [`bind`](Self::bind), then (once the lock is held, so a second
    /// daemon exits right away) call `agent_path` for the `PATH` agents are
    /// found in and run with; `None` keeps the daemon's own. `vibed serve`
    /// passes the login shell's (see [`vibe_core::agent_env`]).
    pub async fn bind_with_agent_path(
        state_dir: &Path,
        agent_path: impl FnOnce() -> Option<std::ffi::OsString> + Send + 'static,
    ) -> anyhow::Result<Self> {
        let state_dir = state_dir.to_path_buf();
        let (config, lock, socket_path, hook_socket_path) =
            tokio::task::spawn_blocking(move || {
                let config = Config::load(&state_dir)
                    .with_context(|| format!("loading config from {}", state_dir.display()))?;
                let lock = DaemonLock::acquire(&state_dir)?;
                let socket_path = prepare_socket_path(&config.state_dir)
                    .context("preparing the socket directory")?;
                let hook_socket_path = config
                    .hook_socket_path()
                    .context("preparing the hook socket directory")?;
                anyhow::Ok((config, lock, socket_path, hook_socket_path))
            })
            .await??;

        // We hold the lock, so any socket files left behind are stale.
        let listener = bind_private(&socket_path)?;
        let hook_listener = bind_private(&hook_socket_path)?;

        let cfg = config.clone();
        let hook_socket = hook_socket_path.clone();
        let daemon_socket = socket_path.clone();
        let (projects, sessions) = tokio::task::spawn_blocking(move || {
            let git = Arc::new(CliGit);
            let projects = Arc::new(ProjectManager::new(cfg.clone(), git.clone())?);
            let mut sessions = SessionManager::new(cfg, Arc::clone(&projects), git)?;
            if let Some(path) = agent_path() {
                sessions = sessions.with_agent_path(path);
            }
            if let Some(exe) = default_hook_exe() {
                sessions =
                    sessions.with_hooks(hook_setup(exe, hook_socket.clone(), &daemon_socket));
            }
            sessions.set_claude_config(vibe_core::claude_trust::default_config_file());
            sessions.set_transcript_root(hooks::default_transcript_root());
            let sessions = Arc::new(sessions);
            Ok::<_, CoreError>((projects, sessions))
        })
        .await??;

        // The plugins shipped next to this vibed (e.g. Unity), installed
        // once; projects still enable them themselves.
        {
            let dir = config.state_dir.join(crate::plugins::PLUGINS_DIR);
            let _ = tokio::task::spawn_blocking(move || crate::plugins::seed_bundled(&dir)).await;
        }

        let (updates, _) = broadcast::channel(UPDATES_CAPACITY);
        let (watcher, watch_events) = match vibe_watch::Watcher::new(WATCH_DEBOUNCE) {
            Ok((w, rx)) => (Some(w), Some(rx)),
            Err(e) => {
                eprintln!("vibed: file watcher unavailable, polling only: {e}");
                (None, None)
            }
        };
        // Builds already on disk are served; polling GitHub is opt-in for
        // embedders (`with_updates`), and `vibed serve` turns it on as
        // `[updates]` says.
        let mut update_opts =
            crate::updates::UpdaterOptions::from_config(&config.updates, &config.state_dir);
        update_opts.enabled = false;
        let updater = crate::updates::Updater::new(
            update_opts,
            sessions.agent_path().map(|p| p.to_os_string()),
        );
        let setup = crate::setup::Setup::new(
            sessions.agent_path().map(|p| p.to_os_string()),
            Arc::clone(sessions.tools()),
            updates.clone(),
        );
        {
            let projects = Arc::clone(&projects);
            setup.set_plugins(crate::setup::PluginSource {
                dir: config.state_dir.join(crate::plugins::PLUGINS_DIR),
                worktrees: Box::new(move || {
                    projects
                        .list()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|p| PathBuf::from(p.path))
                        .collect()
                }),
            });
        }
        let limits = Arc::new(crate::limits::Limits::open(&config.state_dir));
        let usage = Arc::new(crate::usage::store::UsageStore::open(
            hooks::default_transcript_root(),
            &config.state_dir,
        ));
        let pricing = crate::usage::pricing::Pricing::new(&config.usage.prices);
        let runs = crate::runs::Runs::new(
            crate::runs::RunOptions::from_config(&config.run, &config.state_dir),
            sessions.agent_path().map(|p| p.to_os_string()),
            Arc::clone(sessions.runs()),
            updates.clone(),
        );
        runs.set_launcher(default_hook_exe());
        let config_plans_root = config.state_dir.join("plans");
        let session_plans = crate::session_plan::SessionPlans::new(
            Arc::new(crate::session_plan::ServerGh {
                projects: Arc::clone(&projects),
                sessions: Arc::clone(&sessions),
            }),
            updates.clone(),
            Some(config.state_dir.join(crate::session_plan::STAGES_FILE)),
        );
        let sysstats = crate::sysstats::SysStats::new(Box::new(crate::sysstats::ServerSource {
            sessions: Arc::clone(&sessions),
            runs: Arc::clone(&runs),
            projects_root: config.projects_root.clone(),
        }));
        let notify = crate::notify::Hub::new(
            crate::platform::hostname(),
            crate::notify::settings_from_config(&config.notifications),
            Some(config.state_dir.join(crate::notify::FEED_FILE)),
        );
        notify.add_channel(Arc::new(crate::notify::GuiChannel {
            updates: updates.clone(),
        }));
        let names: crate::notify::ntfy::Names = {
            let projects = Arc::clone(&projects);
            Arc::new(move |id: &str| projects.get(id).ok().map(|p| p.name))
        };
        notify.add_channel(Arc::new(crate::notify::ntfy::NtfyChannel::new(
            notify.delivery(),
            names,
        )));
        let schedules = crate::schedules::Schedules::new(
            config.state_dir.join(crate::schedules::SCHEDULES_DIR),
            Arc::clone(&sessions),
            Arc::clone(&projects),
            updates.clone(),
        );
        let storage = {
            let updates = updates.clone();
            crate::storage::StorageCache::new(Box::new(move |id, probe| {
                let _ = updates.send(Push::ProjectStorage {
                    project_id: id.to_string(),
                    storage: probe.to_proto(),
                });
            }))
        };
        let state = Arc::new(State {
            storage,
            notify,
            config,
            projects,
            sessions,
            host: crate::platform::hostname(),
            updates,
            files: Mutex::new(FilesCache::default()),
            published: Mutex::new(HashMap::new()),
            watcher,
            stats: Arc::new(Stats::default()),
            diff_cache: Default::default(),
            merging: Default::default(),
            telemetry: Telemetry::new(hooks::default_transcript_root()),
            config_edit: Mutex::new(()),
            updater,
            setup,
            limits,
            usage,
            pricing,
            runs,
            plans: vibe_plan::PlanStore::new(config_plans_root),
            session_plans,
            permissions: Default::default(),
            sysstats,
            schedules,
            pull_requests: Default::default(),
            imports: Default::default(),
            claude_paths: Mutex::new(ClaudePaths {
                dir: crate::memory::default_claude_dir(),
                json: vibe_core::claude_trust::default_config_file(),
            }),
        });
        Ok(Self {
            state,
            watch_events,
            poll_interval: POLL_INTERVAL,
            files_refresh: FILES_REFRESH,
            listener,
            socket_path,
            hook_listener,
            hook_socket_path,
            lock,
        })
    }

    /// The `vibed` executable agents run as `<it> hook` (default: this
    /// process, when it is `vibed`); `None` turns hook telemetry off.
    /// Applies to agents started from now on.
    pub fn with_hook_exe(self, vibed: Option<PathBuf>) -> Self {
        let socket = self.hook_socket_path.clone();
        let daemon_socket = self.socket_path.clone();
        self.state
            .sessions
            .set_hooks(vibed.map(|exe| hook_setup(exe, socket, &daemon_socket)));
        self
    }

    /// The `vibed` executable run terminals run as `<it> run-launch`
    /// (default: this process, when it is `vibed`); `None`: runs can't
    /// start. Tests hosting the daemon pass the built `vibed`.
    pub fn with_run_launcher(self, vibed: Option<PathBuf>) -> Self {
        self.state.runs.set_launcher(vibed);
        self
    }

    /// Claude Code's config file to record folder trust in (default
    /// `~/.claude.json`, see `vibe_core::claude_trust`); `None` never
    /// touches it. Tests point it at a temp file.
    pub fn with_claude_config(self, file: Option<PathBuf>) -> Self {
        self.state.sessions.set_claude_config(file);
        self
    }

    /// Claude Code's user-scope dir (default `~/.claude`) and config file
    /// (default `~/.claude.json`) for the Claude page's memory and MCP
    /// requests. Tests point them at temp files.
    pub fn with_claude_paths(self, dir: Option<PathBuf>, json: Option<PathBuf>) -> Self {
        *self
            .state
            .claude_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ClaudePaths { dir, json };
        self
    }

    /// Where agent transcripts may be read from for titles and the usage
    /// history (default Claude Code's `~/.claude/projects`); `None`:
    /// never.
    pub fn with_transcript_root(self, root: Option<PathBuf>) -> Self {
        self.state.sessions.set_transcript_root(root.clone());
        self.state.usage.set_root(root.clone());
        self.state.telemetry.set_transcript_root(root);
        self
    }

    /// The socket `vibe-hook` connects to.
    pub fn hook_socket_path(&self) -> &Path {
        &self.hook_socket_path
    }

    /// Change how long a session waits for Claude's follow-up turn after
    /// its last background agent stopped (default [`hooks::WAKE_WAIT`]).
    /// Mostly for tests.
    pub fn with_wake_wait(self, wait: Duration) -> Self {
        self.state.telemetry.set_wake_wait(wait);
        self
    }

    /// Change how often sessions are polled for `SessionUpdated` (default
    /// [`POLL_INTERVAL`]). Mostly for tests.
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Change how long a live session with no new output may go without
    /// its changed files being re-read (default [`FILES_REFRESH`]).
    pub fn with_files_refresh(mut self, refresh: Duration) -> Self {
        self.files_refresh = refresh;
        self
    }

    /// Turn the worktree watcher off: changed files then only come from
    /// polling (see [`with_files_refresh`](Self::with_files_refresh)).
    pub fn without_watcher(mut self) -> Self {
        let state = Arc::get_mut(&mut self.state);
        debug_assert!(state.is_some(), "the state is shared before run()");
        if let Some(state) = state {
            state.watcher = None;
        }
        self.watch_events = None;
        self
    }

    /// Fetch app updates with `opts` (see [`crate::updates`]); replaces
    /// the default, which only serves builds already on disk.
    pub fn with_updates(mut self, opts: crate::updates::UpdaterOptions) -> Self {
        let state = Arc::get_mut(&mut self.state);
        debug_assert!(state.is_some(), "the state is shared before run()");
        if let Some(state) = state {
            let path = state.sessions.agent_path().map(|p| p.to_os_string());
            state.updater = crate::updates::Updater::new(opts, path);
        }
        self
    }

    /// [`with_updates`](Self::with_updates) as `[updates]` in
    /// `config.toml` says (`vibed serve`). `VIBED_UPDATES=off` in the
    /// environment turns polling off whatever the config says (tests and
    /// scripts that run the real binary set it).
    pub fn with_config_updates(self) -> Self {
        let mut opts = crate::updates::UpdaterOptions::from_config(
            &self.state.config.updates,
            &self.state.config.state_dir,
        );
        if std::env::var(crate::updates::OFF_ENV).is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        }) {
            opts.enabled = false;
        }
        self.with_updates(opts)
    }

    /// Sync the schedules into `backend` (the host's scheduler: cron, Task
    /// Scheduler), now and on every change; `None` (the default): they
    /// run only with "Run now".
    pub fn with_scheduler(
        self,
        backend: Option<Arc<dyn crate::schedules::SchedulerBackend>>,
    ) -> Self {
        self.state.schedules.set_backend(backend);
        self
    }

    /// The update fetcher (for tests and diagnostics).
    pub fn updater(&self) -> Arc<crate::updates::Updater> {
        Arc::clone(&self.state.updater)
    }

    /// Counters that stay readable after [`run`](Self::run) consumes `self`.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.state.stats)
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn lock_path(&self) -> &Path {
        self.lock.path()
    }

    /// Serve until `shutdown` resolves, then close every connection, hang
    /// up all agents, remove the socket and release the lock.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> anyhow::Result<()> {
        let Server {
            state,
            watch_events,
            poll_interval,
            files_refresh,
            mut listener,
            socket_path,
            hook_listener,
            hook_socket_path,
            lock,
        } = self;
        {
            // A session a schedule starts shows in the session list at
            // once. Installed here, not in `bind`: a `Weak` taken there
            // would make `Arc::get_mut` in the `with_*` builders fail.
            let weak = Arc::downgrade(&state);
            state.schedules.set_publisher(Box::new(move |id| {
                if let Some(st) = weak.upgrade() {
                    st.publish(id);
                }
            }));
            // Finished schedule runs go to the notification hub.
            let weak = Arc::downgrade(&state);
            state.schedules.set_notifier(Box::new(move |schedule, run| {
                if let Some(st) = weak.upgrade() {
                    st.notify.schedule_ran(schedule, run);
                }
            }));
        }
        let hook_task = tokio::spawn(hooks::serve(Arc::clone(&state), hook_listener));
        let chat_task = tokio::spawn(forward_chat(
            Arc::clone(&state),
            state.sessions.subscribe_chat(),
        ));
        let summaries_task = state.config.tool_summaries.then(|| {
            tokio::spawn(crate::tool_summaries::run(
                Arc::clone(&state),
                state.sessions.subscribe_chat(),
            ))
        });
        let acp_task = state
            .sessions
            .take_acp_notices()
            .map(|rx| tokio::spawn(forward_acp(Arc::clone(&state), rx)));
        let poller = tokio::spawn(poll_sessions(
            Arc::clone(&state),
            poll_interval,
            files_refresh,
        ));
        let syncer = tokio::spawn(sync_watches(Arc::clone(&state), poll_interval));
        let update_task = state.updater.spawn_loop();
        let probe_task = tokio::spawn(probe_runs(Arc::clone(&state)));
        let presence_task = tokio::spawn(tick_notifications(Arc::clone(&state)));
        // Dev Drives Vibe made that are missing (Windows only).
        let devdrive_task = tokio::spawn(crate::devdrive::watch::run(Arc::clone(&state)));
        {
            // Leftovers of an earlier daemon (only if runs were ever used).
            let runs = Arc::clone(&state.runs);
            tokio::task::spawn_blocking(move || runs.startup());
        }
        {
            // Spikes an earlier daemon left marked running (their agents
            // died with it), and publishes it left unfinished.
            let plans = state.plans.clone();
            tokio::task::spawn_blocking(move || crate::plans::startup(&plans));
        }
        let watch_task = watch_events.map(|rx| {
            // Bridge the watcher's std channel into tokio. The thread ends
            // when the watcher (owned by `state`) is dropped.
            let (tx, events) = mpsc::unbounded_channel();
            let _ = std::thread::Builder::new()
                .name("vibed-watch".into())
                .spawn(move || {
                    while let Ok(ev) = rx.recv() {
                        if tx.send(ev.root_id).is_err() {
                            break;
                        }
                    }
                });
            tokio::spawn(on_watch_events(Arc::clone(&state), events))
        });
        let mut conns = JoinSet::new();
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok(stream) => {
                        conns.spawn(conn::handle(Arc::clone(&state), stream));
                    }
                    Err(e) => {
                        eprintln!("vibed: accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                },
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }

        drop(listener);
        hook_task.abort();
        chat_task.abort();
        if let Some(t) = summaries_task {
            t.abort();
        }
        if let Some(t) = acp_task {
            t.abort();
        }
        poller.abort();
        syncer.abort();
        probe_task.abort();
        presence_task.abort();
        devdrive_task.abort();
        if let Some(t) = update_task {
            t.abort();
        }
        if let Some(t) = watch_task {
            t.abort();
        }
        conns.shutdown().await;
        let runs = Arc::clone(&state.runs);
        let _ = tokio::task::spawn_blocking(move || runs.shutdown()).await;
        let sessions = Arc::clone(&state.sessions);
        let _ = tokio::task::spawn_blocking(move || sessions.shutdown()).await;
        vibe_ipc::remove_endpoint(&socket_path);
        vibe_ipc::remove_endpoint(&hook_socket_path);
        drop(lock);
        Ok(())
    }
}

/// Relay chat events to every client, and publish a session whose chat
/// status or view changed. A client that misses events (lag) sees a gap
/// in `seq` and re-reads the history.
async fn forward_chat(state: Arc<State>, mut rx: broadcast::Receiver<ChatNotice>) {
    loop {
        match rx.recv().await {
            Ok(ChatNotice::Event { session_id, entry }) => {
                let _ = state.updates.send(Push::Chat {
                    session_id,
                    seq: entry.seq,
                    event: entry.event,
                });
            }
            Ok(ChatNotice::Status { session_id }) => {
                if state.sessions.pending_switch_due(&session_id) {
                    // The turn a `SwitchView` waited for is over. Not
                    // awaited: stopping the chat process takes a moment.
                    let (st, sid) = (Arc::clone(&state), session_id.clone());
                    tokio::task::spawn_blocking(move || finish_pending_switch(&st, &sid));
                }
                let st = Arc::clone(&state);
                let _ = tokio::task::spawn_blocking(move || st.publish(&session_id)).await;
            }
            Ok(ChatNotice::RateLimit { session_id, limit }) => {
                let st = Arc::clone(&state);
                let _ = tokio::task::spawn_blocking(move || {
                    // Keyed by the session's agent; for a session gone by
                    // now, the default agent's.
                    let agent = st
                        .sessions
                        .get(&session_id)
                        .map(|i| i.agent)
                        .unwrap_or_else(|_| st.config.default_agent.clone());
                    let now = crate::limits::now_secs();
                    let alerts = st.limits.apply(&agent, &limit, now);
                    if let Some(topic) = &st.config.usage.ntfy_topic {
                        crate::limits::notify(topic, &alerts, now);
                    }
                })
                .await;
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                eprintln!("vibed: {n} chat notices dropped (clients re-sync from history)");
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Make a switch to the console that waited for a chat turn (blocking),
/// and publish the session.
fn finish_pending_switch(st: &State, session_id: &str) {
    match st.sessions.finish_pending_switch(session_id) {
        Ok(Some(_)) => {
            st.publish(session_id);
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("vibed: switching {session_id} to the console after its turn: {e}");
            st.publish(session_id);
        }
    }
}

/// A session's ACP hooks on their way to its hook queue.
type HookRelay = mpsc::UnboundedSender<(serde_json::Value, Option<oneshot::Sender<()>>)>;

/// Apply what ACP sessions report (see [`AcpNotice`]). Nothing is dropped:
/// each session's hooks go through its own unbounded relay into its hook
/// queue, in order, so one session waiting on a slow snapshot (a full
/// queue) never holds up another's hooks or permission requests.
async fn forward_acp(state: Arc<State>, mut rx: mpsc::UnboundedReceiver<AcpNotice>) {
    let mut relays: HashMap<String, HookRelay> = HashMap::new();
    while let Some(notice) = rx.recv().await {
        match notice {
            AcpNotice::Hook {
                session_id,
                payload,
                applied,
            } => {
                let relay = relays.entry(session_id.clone()).or_insert_with(|| {
                    let (tx, mut rx) = mpsc::unbounded_channel();
                    let (st, sid) = (Arc::clone(&state), session_id.clone());
                    tokio::spawn(async move {
                        while let Some((payload, applied)) = rx.recv().await {
                            hooks::submit(&st, &sid, payload, applied).await;
                        }
                    });
                    tx
                });
                let _ = relay.send((payload, applied));
            }
            AcpNotice::Title { session_id, title } => {
                let st = Arc::clone(&state);
                let _ =
                    tokio::task::spawn_blocking(move || hooks::set_title(&st, &session_id, &title))
                        .await;
            }
            AcpNotice::Agent { session_id, event } => state.push_event(&session_id, event),
        }
        // Forget the relays of sessions that are gone (their tasks end).
        if relays.len() > 16 {
            let st = Arc::clone(&state);
            let ids: Vec<String> = relays.keys().cloned().collect();
            let alive = tokio::task::spawn_blocking(move || {
                ids.into_iter()
                    .filter(|id| st.sessions.get(id).is_ok())
                    .collect::<HashSet<_>>()
            })
            .await
            .unwrap_or_default();
            relays.retain(|id, _| alive.contains(id));
        }
    }
}

/// Every [`POLL_INTERVAL`], publish each session's status, title and
/// changed files ([`State::publish`] broadcasts `SessionUpdated` on change).
/// Sessions that disappeared are announced once with status `Ended`.
///
/// Changed files normally come from the worktree watcher
/// ([`on_watch_events`]) within [`WATCH_DEBOUNCE`] of a change. The poller
/// is the safety net: a live session is re-read when its PTY output offset
/// moved since its last read (agents print while they work), when it just
/// stopped running (a final read), and at least every `files_refresh`
/// (changes the watcher can't see, e.g. past its watch budget, or with the
/// watcher off). Sessions that aren't running keep their last view unless
/// the watcher reports a change.
/// Send the phone pushes held while the user was at the computer once
/// they are due (see `crate::notify::presence`).
async fn tick_notifications(state: Arc<State>) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        state.notify.tick();
    }
}

/// Probe live runs' ports every second until each accepts connections
/// (see `crate::runs::Runs::probe`).
async fn probe_runs(state: Arc<State>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let runs = Arc::clone(&state.runs);
        let _ = tokio::task::spawn_blocking(move || runs.probe()).await;
    }
}

async fn poll_sessions(state: Arc<State>, interval: Duration, files_refresh: Duration) {
    // Session id -> (output offset, when) at its last `changed_files`.
    let mut read_at: HashMap<String, (u64, Instant)> = HashMap::new();
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let st = Arc::clone(&state);
        let marks = std::mem::take(&mut read_at);
        let Ok(marks) =
            tokio::task::spawn_blocking(move || poll_once(&st, marks, files_refresh)).await
        else {
            continue;
        };
        read_at = marks;
    }
}

/// One poller tick (blocking). Returns the read marks for the next one.
fn poll_once(
    st: &State,
    mut marks: HashMap<String, (u64, Instant)>,
    files_refresh: Duration,
) -> HashMap<String, (u64, Instant)> {
    let was_live: HashMap<String, bool> = st
        .published()
        .iter()
        .map(|(id, s)| (id.clone(), is_live(&s.status)))
        .collect();
    let sessions = st.sessions.list(None);
    let mut next_marks = HashMap::with_capacity(sessions.len());
    for s in &sessions {
        let live = is_live(&s.status);
        let offset = st.sessions.output_offset(&s.id).unwrap_or(0);
        let mark = marks.remove(&s.id);
        let due = match (mark, was_live.get(&s.id)) {
            (Some((at, when)), Some(&was)) => {
                (live && (at != offset || when.elapsed() >= files_refresh)) || (was && !live)
            }
            // First sight of the session: read once whatever its state.
            _ => true,
        };
        if s.pending_view.is_some() && st.sessions.pending_switch_due(&s.id) {
            // Missed notice (lag), or a queued message that never got a
            // turn of its own.
            finish_pending_switch(st, &s.id);
        }
        // An unavailable session's worktree isn't there to read.
        let readable = !matches!(s.status, SessionStatus::Unavailable { .. });
        if due && readable && st.refresh_files(&s.id) {
            next_marks.insert(s.id.clone(), (offset, Instant::now()));
        } else if let Some(m) = mark {
            // Not read (or the read failed): the next tick tries again.
            next_marks.insert(s.id.clone(), m);
        }
        st.publish(&s.id);
    }

    let ids: HashSet<String> = sessions.into_iter().map(|s| s.id).collect();
    let gone: Vec<SessionInfo> = {
        let mut published = st.published();
        let gone_ids: Vec<String> = published
            .keys()
            .filter(|id| !ids.contains(*id))
            .cloned()
            .collect();
        gone_ids
            .iter()
            .filter_map(|id| published.remove(id))
            .collect()
    };
    for mut s in gone {
        s.status = SessionStatus::Ended;
        let _ = st.updates.send(Push::Session(s));
    }
    st.files().retain(&ids);
    st.telemetry.retain(&ids);
    next_marks
}

/// Keep the watcher's roots in step with the session list, every
/// `interval`, on its own task so tree walks never delay status polling.
/// Every known session's worktree is watched (running or not: a stopped
/// session's worktree can still be edited), ended ones are unwatched. A
/// failed watch is retried on the next pass; a root cut short by the watch
/// budget is logged once and left to the poller's periodic refresh.
async fn sync_watches(state: Arc<State>, interval: Duration) {
    if state.watcher.is_none() {
        return;
    }
    let mut logged: HashSet<String> = HashSet::new();
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let st = Arc::clone(&state);
        let seen = std::mem::take(&mut logged);
        let Ok(seen) = tokio::task::spawn_blocking(move || sync_once(&st, seen)).await else {
            continue;
        };
        logged = seen;
    }
}

/// One watch sync pass (blocking). `logged`: ids already logged about.
fn sync_once(state: &State, mut logged: HashSet<String>) -> HashSet<String> {
    let Some(w) = &state.watcher else {
        return logged;
    };
    let sessions = state.sessions.list(None);
    let watched: HashSet<String> = w.roots().into_iter().collect();
    for s in &sessions {
        if watched.contains(&s.id) {
            continue;
        }
        match w.watch(&s.id, Path::new(&s.worktree_path)) {
            Ok(vibe_watch::Watched { truncated: true }) => {
                if logged.insert(s.id.clone()) {
                    eprintln!(
                        "vibed: session {}: inotify watch budget reached, part of its \
                         worktree is only re-read every {}s",
                        s.id,
                        FILES_REFRESH.as_secs()
                    );
                }
            }
            Ok(_) => {}
            Err(e) => {
                if logged.insert(s.id.clone()) {
                    eprintln!("vibed: not watching session {} yet (will retry): {e}", s.id);
                }
            }
        }
    }
    let ids: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    for id in watched {
        if !ids.contains(id.as_str()) {
            w.unwatch(&id);
        }
    }
    logged.retain(|id| ids.contains(id.as_str()));
    logged
}

/// Re-read changed files for sessions the watcher reports and publish the
/// result right away. Reports that arrive while a batch is being read are
/// coalesced into the next one.
async fn on_watch_events(state: Arc<State>, mut events: mpsc::UnboundedReceiver<String>) {
    while let Some(first) = events.recv().await {
        let mut ids = HashSet::from([first]);
        while let Ok(more) = events.try_recv() {
            ids.insert(more);
        }
        let st = Arc::clone(&state);
        let _ = tokio::task::spawn_blocking(move || {
            for id in ids {
                // Only sessions the poller has announced: an unknown id is
                // being created or was just ended.
                // Bind it first: the lock must not be held across the
                // git calls in `refresh_files`.
                let announced = st.published().contains_key(&id);
                if announced && st.refresh_files(&id) {
                    st.publish(&id);
                }
            }
        })
        .await;
    }
}

pub(crate) fn is_live(status: &SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Starting
            | SessionStatus::Working
            | SessionStatus::NeedsInput
            | SessionStatus::Idle
            | SessionStatus::Standby { .. }
    )
}

/// Map a core error onto the wire's error categories.
pub(crate) fn error_code(e: &CoreError) -> ErrorCode {
    match e {
        CoreError::InvalidName(_)
        | CoreError::NotAGitRepo(_)
        | CoreError::InvalidPath { .. }
        | CoreError::UnknownAgent(_)
        | CoreError::AgentNotFound { .. } => ErrorCode::InvalidRequest,
        CoreError::AlreadyExists(_) => ErrorCode::AlreadyExists,
        CoreError::NotFound(_) | CoreError::SessionNotFound(_) => ErrorCode::NotFound,
        CoreError::AlreadyRunning(_)
        | CoreError::NotRunning(_)
        | CoreError::WrongView(_)
        | CoreError::Busy(_) => ErrorCode::Conflict,
        CoreError::Invalid(_) => ErrorCode::InvalidRequest,
        CoreError::Io(_) | CoreError::Pty(_) => ErrorCode::Io,
        // Before the rest: a damaged repo also fails as "not a repo".
        CoreError::Git(g) if vibe_git::health::is_corruption(g) => ErrorCode::RepoDamaged,
        CoreError::Git(g) => match g {
            GitError::Conflicts(_)
            | GitError::DirtyWorktree(_)
            | GitError::BranchExists(_)
            | GitError::BranchNotMerged(_)
            | GitError::BranchCheckedOut { .. }
            | GitError::BranchDiverged { .. }
            | GitError::WrongBranch { .. } => ErrorCode::Conflict,
            GitError::NotARepo(_) | GitError::RelativePath(_) | GitError::InvalidRef(_) => {
                ErrorCode::InvalidRequest
            }
            _ => ErrorCode::Io,
        },
        CoreError::Config(_) | CoreError::Registry(_) | CoreError::SessionState(_) => {
            ErrorCode::Internal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{FileStatus, SessionKind, ViewMode};

    #[test]
    fn hook_exe_is_vibed_even_after_an_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let vibed = tmp.path().join("vibed");
        std::fs::write(&vibed, "").unwrap();
        assert_eq!(vibed_exe(vibed.clone()), Some(vibed.clone()));
        let deleted = PathBuf::from(format!("{} (deleted)", vibed.display()));
        assert_eq!(vibed_exe(deleted), Some(vibed));
        assert_eq!(vibed_exe(tmp.path().join("daemon-1234abcd")), None);
        let setup = hook_setup("/x/vibed".into(), "/s".into(), Path::new("/d.sock"));
        assert_eq!(setup.command, ["/x/vibed", "hook"]);
        assert_eq!(
            setup.session_mcp,
            ["/x/vibed", "session-mcp", "--socket", "/d.sock"]
        );
    }

    fn file(path: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            agents: vec![],
            uncertain: false,
            stamp: 1,
        }
    }

    fn info(files: Vec<ChangedFile>) -> SessionInfo {
        SessionInfo {
            id: "s".into(),
            project_id: "p".into(),
            title: None,
            branch: "b".into(),
            worktree_path: "/w".into(),
            agent: "a".into(),
            status: SessionStatus::Working,
            view: ViewMode::Console,
            files,
            created_at: 0,
            editing: vec![],
            pending_view: None,
            kind: SessionKind::Code,
            issues: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// A caller holding an older files snapshot (the poller, after the
    /// watcher stored and published newer files) must not re-announce it.
    #[test]
    fn stale_files_are_never_announced() {
        let mut cache = FilesCache::default();
        let mut published = HashMap::new();
        let old_seq = cache.begin();
        let new_seq = cache.begin();
        assert!(cache.store("s", new_seq, vec![file("new.rs")]));
        // The older read lands late and is refused.
        assert!(!cache.store("s", old_seq, vec![file("old.rs")]));

        // Watcher publishes: the cache's files go out.
        let sent = announce(&mut published, &cache, &BTreeMap::new(), info(vec![]))
            .expect("first publish");
        assert_eq!(sent.files, vec![file("new.rs")]);
        // Poller publishes its stale snapshot: the cache wins, nothing new.
        assert_eq!(
            announce(
                &mut published,
                &cache,
                &BTreeMap::new(),
                info(vec![file("old.rs")])
            ),
            None
        );
        // A status change goes out, still with the latest files.
        let mut idle = info(vec![file("old.rs")]);
        idle.status = SessionStatus::Idle;
        let sent = announce(&mut published, &cache, &BTreeMap::new(), idle).expect("status change");
        assert_eq!(sent.files, vec![file("new.rs")]);
    }

    /// An edit that keeps the line counts (or any binary edit) only moves
    /// the stamp: that alone must be announced.
    #[test]
    fn stamp_only_changes_are_announced() {
        let mut cache = FilesCache::default();
        let mut published = HashMap::new();
        let seq = cache.begin();
        cache.store("s", seq, vec![file("a.png")]);
        assert!(announce(&mut published, &cache, &BTreeMap::new(), info(vec![])).is_some());
        assert_eq!(
            announce(&mut published, &cache, &BTreeMap::new(), info(vec![])),
            None
        );
        let mut edited = file("a.png");
        edited.stamp = 2;
        let seq = cache.begin();
        cache.store("s", seq, vec![edited.clone()]);
        let sent =
            announce(&mut published, &cache, &BTreeMap::new(), info(vec![])).expect("stamp change");
        assert_eq!(sent.files, vec![edited]);
    }
}
