//! The daemon: lock, socket, accept loop, session-update poller, shutdown.

use std::collections::HashMap;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use std::{fs, io};

use anyhow::Context;
use tokio::net::UnixListener;
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use vibe_core::{Config, CoreError, ProjectManager, SessionManager, prepare_socket_path};
use vibe_git::{CliGit, GitError};
use vibe_proto::{ChangedFile, ErrorCode, SessionInfo, SessionStatus};

use crate::conn;
use crate::lock::DaemonLock;

/// How often sessions are polled for status/title/file changes.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// A live session whose output hasn't moved still has its changed files
/// re-read this often, so changes made without terminal output (e.g. a
/// commit from another shell) show up.
pub const FILES_REFRESH: Duration = Duration::from_secs(10);
/// `SessionUpdated` events buffered per connection before it lags.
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
    /// Effective uid of the daemon; only peers with the same uid may connect.
    pub uid: u32,
    /// `SessionUpdated` fan-out to every authenticated connection.
    pub updates: broadcast::Sender<SessionInfo>,
    /// Changed files per session from the last poll (fills `ListSessions`).
    pub files: Mutex<HashMap<String, Vec<ChangedFile>>>,
    pub stats: Arc<Stats>,
    /// Recently diffed file text, for `ExpandDiff`.
    pub diff_cache: crate::diff::DiffCache,
}

impl State {
    pub fn files(&self) -> MutexGuard<'_, HashMap<String, Vec<ChangedFile>>> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A bound, not-yet-running daemon. See [`Server::bind`] and [`Server::run`].
pub struct Server {
    state: Arc<State>,
    poll_interval: Duration,
    files_refresh: Duration,
    listener: UnixListener,
    socket_path: PathBuf,
    lock: DaemonLock,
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
        let (config, lock, socket_path) = tokio::task::spawn_blocking(move || {
            let config = Config::load(&state_dir)
                .with_context(|| format!("loading config from {}", state_dir.display()))?;
            let lock = DaemonLock::acquire(&state_dir)?;
            let socket_path =
                prepare_socket_path(&config.state_dir).context("preparing the socket directory")?;
            anyhow::Ok((config, lock, socket_path))
        })
        .await??;

        // We hold the lock, so any socket file left behind is stale.
        match fs::remove_file(&socket_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("removing {}", socket_path.display()));
            }
        }
        // Create the socket owner-only from the start (no window where it has
        // umask permissions); the chmod below just makes that explicit. The
        // umask is process-wide, so restore it right away.
        // SAFETY: umask has no preconditions and cannot fail.
        let old_umask = unsafe { libc::umask(0o077) };
        let bound = UnixListener::bind(&socket_path);
        // SAFETY: as above.
        unsafe { libc::umask(old_umask) };
        let listener = bound.with_context(|| format!("binding {}", socket_path.display()))?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod {}", socket_path.display()))?;

        let cfg = config.clone();
        let (projects, sessions) = tokio::task::spawn_blocking(move || {
            let git = Arc::new(CliGit);
            let projects = Arc::new(ProjectManager::new(cfg.clone(), git.clone())?);
            let mut sessions = SessionManager::new(cfg, Arc::clone(&projects), git)?;
            if let Some(path) = agent_path() {
                sessions = sessions.with_agent_path(path);
            }
            let sessions = Arc::new(sessions);
            Ok::<_, CoreError>((projects, sessions))
        })
        .await??;

        let (updates, _) = broadcast::channel(UPDATES_CAPACITY);
        let state = Arc::new(State {
            config,
            projects,
            sessions,
            host: hostname(),
            // SAFETY: geteuid has no preconditions and cannot fail.
            uid: unsafe { libc::geteuid() },
            updates,
            files: Mutex::new(HashMap::new()),
            stats: Arc::new(Stats::default()),
            diff_cache: Default::default(),
        });
        Ok(Self {
            state,
            poll_interval: POLL_INTERVAL,
            files_refresh: FILES_REFRESH,
            listener,
            socket_path,
            lock,
        })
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
            poll_interval,
            files_refresh,
            listener,
            socket_path,
            lock,
        } = self;
        let poller = tokio::spawn(poll_sessions(
            Arc::clone(&state),
            poll_interval,
            files_refresh,
        ));
        let mut conns = JoinSet::new();
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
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
        poller.abort();
        conns.shutdown().await;
        let sessions = Arc::clone(&state.sessions);
        let _ = tokio::task::spawn_blocking(move || sessions.shutdown()).await;
        let _ = fs::remove_file(&socket_path);
        drop(lock);
        Ok(())
    }
}

/// Every [`POLL_INTERVAL`], compare each session's status, title and changed
/// files with the previous poll and broadcast `SessionUpdated` on change.
/// Sessions that disappeared are announced once with status `Ended`.
///
/// `changed_files` costs a few git calls, so a live session is only re-read
/// when its PTY output offset moved since its last read (agents print while
/// they work), when it just stopped running (a final read), or at least
/// every `files_refresh` (changes made without output, e.g. from another
/// shell). Sessions that aren't running keep their last view.
///
/// Phase 1 stopgap: Phase 3/4 replace polling with file watchers and hooks.
async fn poll_sessions(state: Arc<State>, interval: Duration, files_refresh: Duration) {
    let mut last: HashMap<String, SessionInfo> = HashMap::new();
    // Session id -> (output offset, when) at its last `changed_files`.
    let mut read_at: HashMap<String, (u64, Instant)> = HashMap::new();
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let st = Arc::clone(&state);
        let prev: HashMap<String, (bool, Vec<ChangedFile>)> = last
            .iter()
            .map(|(id, s)| (id.clone(), (is_live(&s.status), s.files.clone())))
            .collect();
        let mut marks = std::mem::take(&mut read_at);
        let Ok((current, marks)) = tokio::task::spawn_blocking(move || {
            let mut out = st.sessions.list(None);
            let mut next_marks = HashMap::with_capacity(out.len());
            for s in &mut out {
                let (was_live, old_files) = match prev.get(&s.id) {
                    Some((live, files)) => (Some(*live), Some(files)),
                    None => (None, None),
                };
                let live = is_live(&s.status);
                let offset = st.sessions.output_offset(&s.id).unwrap_or(0);
                let mark = marks.remove(&s.id);
                let due = match (mark, old_files) {
                    (Some((at, when)), Some(_)) => {
                        (live && (at != offset || when.elapsed() >= files_refresh))
                            || (was_live == Some(true) && !live)
                    }
                    // First sight of the session: read once whatever its state.
                    _ => true,
                };
                let fresh = if due {
                    // On error (e.g. git busy or the worktree briefly gone)
                    // keep the old view and don't record the read, so the
                    // next tick tries again.
                    st.sessions.changed_files(&s.id).ok()
                } else {
                    None
                };
                match fresh {
                    Some(files) => {
                        s.files = files;
                        next_marks.insert(s.id.clone(), (offset, Instant::now()));
                    }
                    None => {
                        s.files = old_files.cloned().unwrap_or_default();
                        if let Some(m) = mark {
                            next_marks.insert(s.id.clone(), m);
                        }
                    }
                }
            }
            (out, next_marks)
        })
        .await
        else {
            continue;
        };
        read_at = marks;

        let mut seen = HashMap::with_capacity(current.len());
        for info in current {
            let changed = last.get(&info.id).is_none_or(|old| {
                old.status != info.status || old.title != info.title || old.files != info.files
            });
            if changed {
                let _ = state.updates.send(info.clone());
            }
            seen.insert(info.id.clone(), info);
        }
        for (id, mut gone) in last.drain() {
            if !seen.contains_key(&id) {
                gone.status = SessionStatus::Ended;
                let _ = state.updates.send(gone);
            }
        }
        *state.files() = seen
            .iter()
            .map(|(id, s)| (id.clone(), s.files.clone()))
            .collect();
        last = seen;
    }
}

pub(crate) fn is_live(status: &SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Starting
            | SessionStatus::Working
            | SessionStatus::NeedsInput
            | SessionStatus::Idle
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
        CoreError::AlreadyRunning(_) | CoreError::NotRunning(_) => ErrorCode::Conflict,
        CoreError::Io(_) | CoreError::Pty(_) => ErrorCode::Io,
        CoreError::Git(g) => match g {
            GitError::Conflicts(_)
            | GitError::DirtyWorktree(_)
            | GitError::BranchExists(_)
            | GitError::BranchNotMerged(_)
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

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates
    // on success when the name fits (we cap at the first NUL either way).
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "localhost".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}
