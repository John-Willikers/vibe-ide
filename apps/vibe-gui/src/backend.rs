//! Bridge between gpui (main thread, its own executor) and `vibe-transport`
//! (tokio).
//!
//! - [`start_runtime`] builds a dedicated multi-thread tokio runtime whose
//!   worker threads run every connection's reader/writer and every request.
//!   Keep the returned `Runtime` alive for the life of the app.
//! - [`Backend::connect`] connects and handshakes on that runtime and spawns
//!   a drain task that forwards **every** [`ClientEvent`] into an unbounded
//!   `async_channel`, so the transport's event buffer never fills (see the
//!   `vibe-transport` crate docs). The GUI consumes the channel from a
//!   `cx.spawn` loop.
//! - [`Backend::request`] runs a request on the runtime; the returned future
//!   can be awaited from gpui's executor.
//!
//! Nothing here touches gpui, so it is testable with plain tokio.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::runtime::{Handle, Runtime};
use vibe_proto::{
    AgentInfo, ClientMsg, ForeignSchedule, ProjectInfo, PullRequestInfo, Schedule, ScheduleDraft,
    ScheduleInfo, ScheduleRun, ScheduleTrigger, SchedulerStatus, ServerMsg, SessionInfo,
};
use vibe_transport::{Client, ClientEvent, TransportError};

use crate::bootstrap::{self, Step, VibedVersion};
use crate::cli::{self, Target};

/// How long the `Hello`/`Welcome` handshake may take. Generous: `vibed
/// attach` may have to start the daemon, and ssh has to log in.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The tokio runtime backing all daemon connections.
pub fn start_runtime() -> io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("vibe-backend")
        .enable_all()
        .build()
}

/// The daemon's `Welcome`, unpacked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub version: u32,
    pub daemon_version: String,
    pub host: String,
    pub projects_root: String,
    pub agents: Vec<AgentInfo>,
    pub default_agent: String,
}

impl Welcome {
    pub fn from_msg(msg: ServerMsg) -> Option<Self> {
        match msg {
            ServerMsg::Welcome {
                version,
                daemon_version,
                host,
                projects_root,
                agents,
                default_agent,
            } => Some(Self {
                version,
                daemon_version,
                host,
                projects_root,
                agents,
                default_agent,
            }),
            _ => None,
        }
    }
}

/// A live, handshaken connection to `vibed`. Cheap to clone.
#[derive(Clone)]
pub struct Backend {
    rt: Handle,
    client: Client,
    welcome: Arc<Welcome>,
    /// The ssh host of a remote connection (for port forwards).
    ssh_host: Option<Arc<str>>,
    /// The `vibed` it was connected with (for [`Backend::connect_sibling`]).
    vibed: Arc<Path>,
}

/// When [`Backend::connect_with`] runs the remote bootstrap
/// ([`crate::bootstrap`]; ssh hosts and WSL distros). Local targets never
/// bootstrap, except on Windows, where the same modes decide whether the
/// local daemon is checked against the bundled `vibed.exe`
/// ([`connect_local_bundled`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BootstrapMode {
    /// Never: just connect.
    #[default]
    Never,
    /// Probe (and install/upgrade if needed) before connecting: the first
    /// connection to a host.
    Always,
    /// Only if the handshake fails with a protocol `VersionMismatch`
    /// (reconnects: the daemon may have been swapped meanwhile).
    OnVersionMismatch,
}

/// Options for [`Backend::connect_with`].
#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    pub bootstrap: BootstrapMode,
    /// Receives each [`Step`] as it starts, for the Connecting screen.
    pub progress: Option<async_channel::Sender<Step>>,
}

/// What [`Backend::connect`] returns: the backend plus the stream of
/// everything the daemon pushes. The receiver yields
/// [`ClientEvent::Disconnected`] last, then closes.
pub struct Connection {
    pub backend: Backend,
    pub events: async_channel::Receiver<ClientEvent>,
    /// A non-fatal problem from the bootstrap to show the user (e.g. the
    /// old daemon could not be restarted, or the server's vibed is newer).
    pub warning: Option<String>,
}

/// Aborts the task when dropped: dropping a connect future (a newer
/// attempt, "Switch host") cancels the attempt instead of letting it run
/// on in the background.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Backend {
    /// Connect to `target` and handshake, on runtime `rt`. Safe to await
    /// from any executor.
    ///
    /// Local: the daemon socket for the state dir; if nothing answers there,
    /// `<vibed> attach --state-dir <dir>` over stdio, which starts the daemon
    /// (on Windows always the latter).
    /// Remote: `ssh -T -o BatchMode=yes -- <host> ~/.vibe/bin/vibed attach`.
    /// WSL: `wsl.exe -d <distro> --exec sh -c 'exec ~/.vibe/bin/vibed attach'`.
    pub fn connect(
        rt: Handle,
        target: Target,
        vibed: PathBuf,
    ) -> impl Future<Output = anyhow::Result<Connection>> + Send + 'static {
        Self::connect_with(rt, target, vibed, ConnectOptions::default())
    }

    /// [`connect`](Self::connect), running the remote bootstrap as
    /// `opts.bootstrap` says: before connecting, and/or once more (forcing
    /// a daemon restart) when the handshake reports a protocol mismatch.
    pub fn connect_with(
        rt: Handle,
        target: Target,
        vibed: PathBuf,
        opts: ConnectOptions,
    ) -> impl Future<Output = anyhow::Result<Connection>> + Send + 'static {
        let task = rt.spawn({
            let rt = rt.clone();
            async move {
                let report = |step: Step| {
                    if let Some(tx) = &opts.progress {
                        let _ = tx.try_send(step);
                    }
                };
                if let (true, Target::Local { state_dir }) = (cfg!(windows), &target) {
                    return connect_local_bundled(&rt, &target, state_dir, &vibed, &opts).await;
                }
                let shell = bootstrap_shell(&target);
                let mut may_bootstrap = shell.is_some() && opts.bootstrap != BootstrapMode::Never;
                let mut warning = None;
                if let (Some(shell), BootstrapMode::Always) = (&shell, opts.bootstrap) {
                    warning = run_bootstrap(Arc::clone(shell), false, opts.progress.clone())
                        .await?
                        .warning();
                }
                loop {
                    report(Step::Connecting);
                    match handshaken(&rt, &target, &vibed).await {
                        Err(e) if may_bootstrap && is_version_mismatch(&e) => {
                            log::warn!("{e:#}: updating the server's vibed");
                            may_bootstrap = false;
                            let shell = Arc::clone(shell.as_ref().expect("remote"));
                            warning = run_bootstrap(shell, true, opts.progress.clone())
                                .await?
                                .warning();
                        }
                        Ok(mut conn) => {
                            conn.warning = warning;
                            return Ok(conn);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        });
        let mut task = AbortOnDrop(task);
        async move { (&mut task.0).await.context("connect task failed")? }
    }

    /// A second connection, to another host, on the same runtime and
    /// without the bootstrap: a host whose `vibed` speaks another protocol
    /// fails (connecting to it from the host picker updates it).
    pub fn connect_sibling(
        &self,
        target: Target,
    ) -> impl Future<Output = anyhow::Result<Connection>> + Send + 'static {
        Self::connect(self.rt.clone(), target, self.vibed.to_path_buf())
    }

    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// The ssh host when connected to a remote daemon; `None` when local
    /// (WSL too: WSL 2 forwards the distro's ports to this computer).
    pub fn ssh_host(&self) -> Option<&str> {
        self.ssh_host.as_deref()
    }

    /// Download artifact `index` of client run `run_id` to `dest`
    /// (resumable, checked against `sha256`), on the backend runtime.
    /// Progress goes to `progress` as `(done, total)`.
    pub fn download_artifact(
        &self,
        run_id: String,
        index: u32,
        sha256: String,
        dest: PathBuf,
        progress: async_channel::Sender<(u64, u64)>,
    ) -> impl Future<Output = Result<u64, String>> + Send + 'static {
        let client = self.client.clone();
        let task = self.rt.spawn(async move {
            let mut last = std::time::Instant::now() - Duration::from_secs(1);
            vibe_transport::download_artifact(
                &client,
                &run_id,
                index,
                &sha256,
                &dest,
                |done, total| {
                    if done >= total || last.elapsed() >= Duration::from_millis(100) {
                        last = std::time::Instant::now();
                        let _ = progress.try_send((done, total));
                    }
                },
            )
            .await
            .map_err(|e| match e {
                vibe_transport::DownloadError::Transport(t) => error_text(&t),
                other => other.to_string(),
            })
        });
        let mut task = AbortOnDrop(task);
        async move {
            (&mut task.0)
                .await
                .unwrap_or_else(|e| Err(format!("download task failed: {e}")))
        }
    }

    /// Send `msg` on the backend runtime and wait for the reply. Safe to
    /// await from any executor (e.g. inside gpui's `cx.spawn`).
    pub fn request(
        &self,
        msg: ClientMsg,
    ) -> impl Future<Output = Result<ServerMsg, TransportError>> + Send + 'static {
        let client = self.client.clone();
        let task = self.rt.spawn(async move { client.request(msg).await });
        async move {
            task.await
                .unwrap_or_else(|e| Err(TransportError::Io(io::Error::other(e))))
        }
    }

    /// Download build `build`'s installer to `dest` (resuming a partial
    /// `<dest>.part`) and check it against `sha256`, on the backend
    /// runtime ([`vibe_transport::download_update`]). Progress goes to
    /// `progress` as `(done, total)`, at most every ~100 ms.
    pub fn download_update(
        &self,
        build: u64,
        sha256: String,
        dest: PathBuf,
        progress: async_channel::Sender<(u64, u64)>,
    ) -> impl Future<Output = Result<u64, String>> + Send + 'static {
        let client = self.client.clone();
        // Test hook: slow the download down to watch its progress.
        let pause = std::env::var("VIBE_UPDATE_THROTTLE_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
            .map(Duration::from_millis);
        let task = self.rt.spawn(async move {
            let mut last = std::time::Instant::now() - Duration::from_secs(1);
            vibe_transport::download_update(&client, build, &sha256, &dest, |done, total| {
                if let Some(p) = pause {
                    std::thread::sleep(p);
                }
                if done >= total || last.elapsed() >= Duration::from_millis(100) {
                    last = std::time::Instant::now();
                    let _ = progress.try_send((done, total));
                }
            })
            .await
            .map_err(|e| match e {
                vibe_transport::DownloadError::Transport(t) => error_text(&t),
                other => other.to_string(),
            })
        });
        let mut task = AbortOnDrop(task);
        async move {
            (&mut task.0)
                .await
                .unwrap_or_else(|e| Err(format!("download task failed: {e}")))
        }
    }

    /// `ListProjects`, unpacked.
    pub fn list_projects(
        &self,
    ) -> impl Future<Output = Result<Vec<ProjectInfo>, String>> + Send + 'static {
        let reply = self.request(ClientMsg::ListProjects);
        async move {
            match reply.await {
                Ok(ServerMsg::Projects(ps)) => Ok(ps),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }

    /// A request answered with `ProjectOpened` (`CreateProject`,
    /// `AddExistingProject`, `OpenProject`), unpacked.
    pub fn project_request(
        &self,
        msg: ClientMsg,
    ) -> impl Future<Output = Result<ProjectInfo, String>> + Send + 'static {
        let reply = self.request(msg);
        async move {
            match reply.await {
                Ok(ServerMsg::ProjectOpened(p)) => Ok(p),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }

    // ---- Pull requests (protocol 53) ---------------------------------------

    /// `ListPullRequests`: the project's open pull requests (`refresh`:
    /// ask GitHub again instead of the daemon's short cache).
    pub fn list_pull_requests(
        &self,
        project_id: String,
        refresh: bool,
    ) -> impl Future<Output = Result<Vec<PullRequestInfo>, String>> + Send + 'static {
        let reply = self.request(ClientMsg::ListPullRequests {
            project_id: project_id.clone(),
            refresh,
        });
        async move { pull_requests_reply(&project_id, reply.await) }
    }

    /// `StartPrSession`: the session started on PR `number`'s branch,
    /// bringing in the newest shared conversation as `transcript` says.
    pub fn start_pr_session(
        &self,
        project_id: String,
        number: u64,
        agent: Option<String>,
        chat: bool,
        transcript: vibe_proto::PrTranscript,
    ) -> impl Future<Output = Result<SessionInfo, String>> + Send + 'static {
        let reply = self.request(ClientMsg::StartPrSession {
            project_id,
            number,
            agent,
            chat,
            transcript,
            transcript_session: None,
        });
        async move { pr_session_reply(reply.await) }
    }

    // ---- Schedules (protocol 43) -------------------------------------------

    /// A request answered with `Schedules` (`ListSchedules`,
    /// `UpsertSchedule`, `DeleteSchedule`), unpacked.
    fn schedules_request(
        &self,
        msg: ClientMsg,
    ) -> impl Future<Output = Result<Vec<ScheduleInfo>, String>> + Send + 'static {
        let reply = self.request(msg);
        async move {
            match reply.await {
                Ok(ServerMsg::Schedules(list)) => Ok(list),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }

    /// `ListSchedules`: every schedule on the host, by name.
    pub fn list_schedules(
        &self,
    ) -> impl Future<Output = Result<Vec<ScheduleInfo>, String>> + Send + 'static {
        self.schedules_request(ClientMsg::ListSchedules)
    }

    /// `UpsertSchedule` (a new one when `schedule.id` is empty): the
    /// schedules after the save.
    pub fn upsert_schedule(
        &self,
        schedule: Schedule,
    ) -> impl Future<Output = Result<Vec<ScheduleInfo>, String>> + Send + 'static {
        self.schedules_request(ClientMsg::UpsertSchedule { schedule })
    }

    /// `DeleteSchedule`: the schedules after the delete.
    pub fn delete_schedule(
        &self,
        id: String,
    ) -> impl Future<Output = Result<Vec<ScheduleInfo>, String>> + Send + 'static {
        self.schedules_request(ClientMsg::DeleteSchedule { id })
    }

    /// "Run now" (`RunScheduleNow`, manual trigger): the run it started
    /// (or the `Skipped` one, when a run is still going).
    pub fn run_schedule_now(
        &self,
        id: String,
    ) -> impl Future<Output = Result<ScheduleRun, String>> + Send + 'static {
        let reply = self.request(ClientMsg::RunScheduleNow {
            id,
            trigger: ScheduleTrigger::Manual,
        });
        async move {
            match reply.await {
                Ok(ServerMsg::ScheduleFired(run)) => Ok(*run),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }

    /// `ListForeignSchedules` (protocol 44): whether the host's scheduler
    /// will fire the schedules, and its jobs Vibe doesn't manage.
    pub fn list_foreign_schedules(
        &self,
    ) -> impl Future<Output = Result<(SchedulerStatus, Vec<ForeignSchedule>), String>> + Send + 'static
    {
        let reply = self.request(ClientMsg::ListForeignSchedules);
        async move {
            match reply.await {
                Ok(ServerMsg::ForeignSchedules { status, entries }) => Ok((status, entries)),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }

    /// `DraftScheduleFromText` (protocol 45): a schedule made from a spoken
    /// or typed request, to pre-fill the builder (not saved).
    pub fn draft_schedule(
        &self,
        text: String,
        project_hint: Option<String>,
    ) -> impl Future<Output = Result<ScheduleDraft, String>> + Send + 'static {
        let reply = self.request(ClientMsg::DraftScheduleFromText { text, project_hint });
        async move {
            match reply.await {
                Ok(ServerMsg::ScheduleDraft(d)) => Ok(*d),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }

    /// `ListScheduleRuns`: a schedule's kept runs, newest first.
    pub fn list_schedule_runs(
        &self,
        id: String,
    ) -> impl Future<Output = Result<Vec<ScheduleRun>, String>> + Send + 'static {
        let reply = self.request(ClientMsg::ListScheduleRuns { id });
        async move {
            match reply.await {
                Ok(ServerMsg::ScheduleRuns { runs, .. }) => Ok(runs),
                Ok(other) => Err(unexpected(&other)),
                Err(e) => Err(error_text(&e)),
            }
        }
    }
}

/// Open and handshake one connection.
async fn handshaken(rt: &Handle, target: &Target, vibed: &Path) -> anyhow::Result<Connection> {
    let (client, stderr) = open(target, vibed).await?;
    // Drain before anything else: requests (even the handshake) can stall
    // behind an undrained event buffer.
    let events = spawn_drain(&client);
    let welcome = match tokio::time::timeout(HANDSHAKE_TIMEOUT, client.handshake()).await {
        Ok(Ok(msg)) => Welcome::from_msg(msg).context("handshake: no Welcome")?,
        Ok(Err(e)) => {
            // Why the bridge died is on its stderr (in the GUI's log file
            // on Windows, where nobody looks): quote it.
            let why = match stderr {
                Some(tail) => tail.finish().await,
                None => String::new(),
            };
            return Err(handshake_error(target, e, &why));
        }
        Err(_) => anyhow::bail!(
            "the daemon did not answer within {}s",
            HANDSHAKE_TIMEOUT.as_secs()
        ),
    };
    Ok(Connection {
        backend: Backend {
            rt: rt.clone(),
            client,
            welcome: Arc::new(welcome),
            ssh_host: match target {
                Target::Remote { host } => Some(host.as_str().into()),
                Target::Local { .. } | Target::Wsl { .. } => None,
            },
            vibed: vibed.into(),
        },
        events,
        warning: None,
    })
}

/// How the bootstrap reaches `target`'s `~/.vibe/bin/vibed`: ssh, or
/// `wsl.exe` for a WSL distro. `None` for a local daemon.
fn bootstrap_shell(target: &Target) -> Option<Arc<dyn bootstrap::RemoteShell>> {
    match target {
        Target::Remote { host } => Some(Arc::new(bootstrap::SshShell::new(host))),
        Target::Wsl { distro } => Some(Arc::new(bootstrap::WslShell::new(distro))),
        Target::Local { .. } => None,
    }
}

/// Make the server's vibed match this GUI ([`bootstrap::ensure_vibed`]
/// over `shell`, on a blocking thread).
async fn run_bootstrap(
    shell: Arc<dyn bootstrap::RemoteShell>,
    restart_if_current: bool,
    progress: Option<async_channel::Sender<Step>>,
) -> anyhow::Result<bootstrap::Outcome> {
    // Dropping this future (the connect attempt was cancelled or
    // superseded) sets the flag, and the blocking bootstrap kills its ssh.
    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancel));
    let outcome = tokio::task::spawn_blocking(move || {
        bootstrap::ensure_vibed(
            &*shell,
            &VibedVersion::ours(),
            &bootstrap::bundle_dirs(),
            restart_if_current,
            &cancel,
            &mut |step| {
                log::info!("bootstrap: {step}");
                if let Some(tx) = &progress {
                    let _ = tx.try_send(step);
                }
            },
        )
    })
    .await
    .context("bootstrap task failed")??;
    log::info!("bootstrap: {outcome:?}");
    Ok(outcome)
}

/// Sets the flag when dropped.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// True if `e` is the daemon refusing our protocol version.
pub fn is_version_mismatch(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<TransportError>(),
            Some(TransportError::Server {
                code: vibe_proto::ErrorCode::VersionMismatch,
                ..
            })
        )
    })
}

/// User-facing text for a request error: the daemon's own message for a
/// daemon error (e.g. a name validation failure), else the transport error.
pub fn error_text(e: &TransportError) -> String {
    match e {
        TransportError::Server { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// [`Backend::list_pull_requests`]'s reply, unpacked.
fn pull_requests_reply(
    project_id: &str,
    reply: Result<ServerMsg, TransportError>,
) -> Result<Vec<PullRequestInfo>, String> {
    match reply {
        Ok(ServerMsg::PullRequests { project_id: p, prs }) if p == project_id => Ok(prs),
        Ok(other) => Err(unexpected(&other)),
        Err(e) => Err(error_text(&e)),
    }
}

/// [`Backend::start_pr_session`]'s reply (`Sessions` with the new one).
fn pr_session_reply(reply: Result<ServerMsg, TransportError>) -> Result<SessionInfo, String> {
    match reply {
        Ok(ServerMsg::Sessions(list)) => list
            .into_iter()
            .next()
            .ok_or_else(|| "the daemon started no session".to_string()),
        Ok(other) => Err(unexpected(&other)),
        Err(e) => Err(error_text(&e)),
    }
}

fn unexpected(msg: &ServerMsg) -> String {
    format!("unexpected reply from the daemon: {msg:?}")
}

/// The error for a handshake that failed with `e`; `stderr` is the end of
/// the bridge's stderr (may be empty), added to a "closed early" error.
fn handshake_error(target: &Target, e: TransportError, stderr: &str) -> anyhow::Error {
    let err = match (target, &e) {
        (Target::Remote { host }, TransportError::Disconnected) => anyhow::anyhow!(
            "ssh to {host} closed before the daemon answered (is vibed installed at {} \
             and key-based ssh login working?)",
            cli::remote_vibed()
        ),
        (Target::Wsl { distro }, TransportError::Disconnected) => anyhow::anyhow!(
            "wsl -d {distro} closed before the daemon answered (is vibed installed at {} \
             in that distro?)",
            cli::remote_vibed()
        ),
        (Target::Local { .. }, TransportError::Disconnected) => {
            anyhow::anyhow!("`vibed attach` exited before the daemon answered")
        }
        _ => return anyhow::Error::new(e).context("handshake failed"),
    };
    match stderr.trim() {
        "" => err,
        why => anyhow::anyhow!("{err}:\n{why}"),
    }
}

/// Open the byte stream to the daemon (no handshake yet), with the bridge's
/// stderr when there is a bridge.
async fn open(target: &Target, vibed: &Path) -> anyhow::Result<(Client, Option<StderrTail>)> {
    match target {
        // `vibed attach` connects to the daemon's pipe or starts one.
        #[cfg(not(unix))]
        Target::Local { state_dir } => {
            let argv = cli::local_attach_argv(vibed, state_dir);
            spawn_bridge(&argv)
                .await
                .map_err(|e| local_spawn_error(vibed, e))
        }
        #[cfg(unix)]
        Target::Local { state_dir } => {
            match local_socket(state_dir) {
                Ok(sock) => match Client::connect_unix(&sock).await {
                    Ok(client) => return Ok((client, None)),
                    Err(e) => log::info!(
                        "no daemon at {} ({e}); starting one via `{} attach`",
                        sock.display(),
                        vibed.display()
                    ),
                },
                Err(e) => log::warn!("cannot resolve the daemon socket: {e:#}"),
            }
            let argv = cli::local_attach_argv(vibed, state_dir);
            spawn_bridge(&argv).await.with_context(|| {
                format!(
                    "could not run `{}` (pass --vibed PATH to point at the vibed binary)",
                    vibed.display()
                )
            })
        }
        Target::Remote { host } => {
            let argv = cli::remote_attach_argv(host);
            spawn_bridge(&argv).await.context("could not run `ssh`")
        }
        Target::Wsl { distro } => {
            let argv = cli::wsl_attach_argv(distro);
            spawn_bridge(&argv).await.with_context(|| {
                format!("could not run `wsl.exe` for {distro} (is WSL installed?)")
            })
        }
    }
}

/// How long `vibed --version` / `vibed stop` may take (stop waits up to
/// 5 s for the daemon to exit).
const LOCAL_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// "This computer" on Windows: the daemon is the `vibed.exe` next to the
/// GUI, and is upgraded like a server's (see [`crate::bootstrap`]):
///
/// 1. `vibed.exe --version` tells the bundled build (and that it exists).
/// 2. Connect (`vibed.exe attach`, which starts the daemon if none runs).
/// 3. On the first connection (`BootstrapMode::Always`), compare the
///    running daemon's `Welcome` with the bundled build
///    ([`bootstrap::local_plan`]): if it is older, `vibed.exe stop` and
///    connect again; the attach then starts the bundled one. A newer one
///    is kept, with a warning.
/// 4. A handshake refused for our protocol (any mode but `Never`) also
///    stops the daemon and connects once more.
async fn connect_local_bundled(
    rt: &Handle,
    target: &Target,
    state_dir: &Path,
    vibed: &Path,
    opts: &ConnectOptions,
) -> anyhow::Result<Connection> {
    let report = |step: Step| {
        if let Some(tx) = &opts.progress {
            let _ = tx.try_send(step);
        }
    };
    let out = run_local(&cli::local_version_argv(vibed))
        .await
        .map_err(|e| local_spawn_error(vibed, e))?;
    let bundled = bootstrap::check_bundled(vibed, &String::from_utf8_lossy(&out.stdout))?;
    let mut restarted = false;
    let mut warning = None;
    loop {
        report(Step::Connecting);
        let reason = match handshaken(rt, target, vibed).await {
            Err(e)
                if !restarted
                    && opts.bootstrap != BootstrapMode::Never
                    && is_version_mismatch(&e) =>
            {
                format!("{e:#}")
            }
            Err(e) => return Err(e),
            Ok(mut conn) if !restarted && opts.bootstrap == BootstrapMode::Always => {
                let w = conn.backend.welcome();
                let running = bootstrap::welcome_version(&w.daemon_version, w.version);
                match bootstrap::local_plan(&bundled, &running) {
                    bootstrap::LocalPlan::Keep => return Ok(conn),
                    bootstrap::LocalPlan::KeepNewer(v) => {
                        let text = bootstrap::local_newer_text(&v, &bundled);
                        log::warn!("{text}");
                        conn.warning = Some(text);
                        return Ok(conn);
                    }
                    // Dropping `conn` ends this attach before the stop.
                    bootstrap::LocalPlan::Restart { reason } => reason,
                }
            }
            Ok(mut conn) => {
                conn.warning = warning;
                return Ok(conn);
            }
        };
        log::info!("restarting the local daemon with vibed {bundled}: {reason}");
        restarted = true;
        report(Step::Restarting);
        let stopped = run_local(&cli::local_stop_argv(vibed, state_dir)).await;
        warning = match stopped {
            Ok(out) if out.status.success() => None,
            Ok(out) => Some(bootstrap::tail(&String::from_utf8_lossy(&out.stderr), 8)),
            Err(e) => Some(e.to_string()),
        }
        .map(|why| {
            log::warn!("stopping the local daemon failed: {why}");
            format!(
                "Couldn't restart the local daemon; it may still run an older vibed than \
                 this app's ({}). {why}",
                bundled.short()
            )
        });
    }
}

/// Run the local `vibed` with `argv` to completion (no console window),
/// within [`LOCAL_COMMAND_TIMEOUT`].
async fn run_local(argv: &[std::ffi::OsString]) -> io::Result<std::process::Output> {
    let (prog, args) = argv.split_first().expect("argv has a program");
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(vibe_transport::CREATE_NO_WINDOW);
    tokio::time::timeout(LOCAL_COMMAND_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "`{}` did not finish within {}s",
                    prog.to_string_lossy(),
                    LOCAL_COMMAND_TIMEOUT.as_secs()
                ),
            )
        })?
}

/// The error for a local `vibed` that could not be started: a clear "not
/// found" (see [`bootstrap::missing_vibed_text`]), else the I/O error.
fn local_spawn_error(vibed: &Path, e: io::Error) -> anyhow::Error {
    if e.kind() == io::ErrorKind::NotFound {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf));
        anyhow::anyhow!(bootstrap::missing_vibed_text(vibed, exe_dir.as_deref()))
    } else {
        anyhow::Error::new(e).context(format!(
            "could not run `{}` (pass --vibed PATH to point at the vibed binary)",
            vibed.display()
        ))
    }
}

/// The daemon socket path for a local state dir, as the daemon resolves
/// it: from `<state_dir>/config.toml` via `Config::socket_path`.
pub fn local_socket(state_dir: &Path) -> anyhow::Result<PathBuf> {
    let text = match std::fs::read_to_string(state_dir.join("config.toml")) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    // `parse`, not `load`: the GUI must not create the daemon's directories.
    let config = vibe_config::Config::parse(state_dir, &text)?;
    Ok(config.socket_path()?)
}

async fn spawn_bridge(argv: &[std::ffi::OsString]) -> io::Result<(Client, Option<StderrTail>)> {
    let (prog, args) = argv.split_first().expect("argv has a program");
    let mut cmd = Command::new(prog);
    // The bridge's and ssh's diagnostics go to the GUI's log line by line,
    // and the last few are kept for the error if the bridge dies early.
    cmd.args(args).stderr(Stdio::piped());
    let (client, stderr) = Client::connect_command_with_stderr(cmd).await?;
    Ok((client, stderr.map(StderrTail::spawn)))
}

/// Lines of a bridge's stderr kept for [`StderrTail::finish`].
const STDERR_TAIL_LINES: usize = 12;
/// How long [`StderrTail::finish`] waits for the bridge to finish writing.
const STDERR_EOF_WAIT: Duration = Duration::from_secs(1);

/// Reads a bridge's stderr for as long as it runs: every line is logged,
/// and the last [`STDERR_TAIL_LINES`] are kept. Dropping this leaves the
/// reader running (it ends with the bridge).
struct StderrTail {
    lines: Arc<std::sync::Mutex<VecDeque<String>>>,
    reader: tokio::task::JoinHandle<()>,
}

impl StderrTail {
    fn spawn(stderr: impl tokio::io::AsyncRead + Unpin + Send + 'static) -> Self {
        let lines = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let kept = Arc::clone(&lines);
        let reader = tokio::spawn(async move {
            let mut stderr = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = stderr.next_line().await {
                log::warn!("bridge: {line}");
                let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                if kept.len() == STDERR_TAIL_LINES {
                    kept.pop_front();
                }
                kept.push_back(line);
            }
        });
        Self { lines, reader }
    }

    /// The kept lines, once the bridge closed its stderr (or after
    /// [`STDERR_EOF_WAIT`], since its stdout can close first).
    async fn finish(mut self) -> String {
        let _ = tokio::time::timeout(STDERR_EOF_WAIT, &mut self.reader).await;
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Forward every event to an unbounded channel until the connection ends.
fn spawn_drain(client: &Client) -> async_channel::Receiver<ClientEvent> {
    let (tx, rx) = async_channel::unbounded();
    let mut events = client.events().expect("events taken once, right here");
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            // A closed receiver means the GUI dropped this connection; keep
            // draining anyway so the transport never stalls.
            let _ = tx.send(ev).await;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_from_msg() {
        let msg = ServerMsg::Welcome {
            version: 1,
            daemon_version: "0.1.0".into(),
            host: "box".into(),
            projects_root: "/home/u/vibed".into(),
            agents: vec![],
            default_agent: "claude".into(),
        };
        let w = Welcome::from_msg(msg).unwrap();
        assert_eq!(w.host, "box");
        assert_eq!(w.daemon_version, "0.1.0");
        assert!(Welcome::from_msg(ServerMsg::Ok).is_none());
    }

    #[test]
    fn version_mismatch_is_recognised_through_context() {
        let target = Target::Remote { host: "h".into() };
        let e = handshake_error(
            &target,
            TransportError::Server {
                code: vibe_proto::ErrorCode::VersionMismatch,
                message: "client 3, server 2".into(),
            },
            "",
        );
        assert!(is_version_mismatch(&e));
        assert!(!is_version_mismatch(&handshake_error(
            &target,
            TransportError::Disconnected,
            ""
        )));
    }

    #[test]
    fn daemon_errors_show_their_message() {
        let e = TransportError::Server {
            code: vibe_proto::ErrorCode::InvalidRequest,
            message: "invalid project name".into(),
        };
        assert_eq!(error_text(&e), "invalid project name");
        assert_eq!(
            error_text(&TransportError::Disconnected),
            "disconnected from the daemon"
        );
    }

    #[test]
    fn pull_request_replies_unpack() {
        let ok = pull_requests_reply(
            "p",
            Ok(ServerMsg::PullRequests {
                project_id: "p".into(),
                prs: vec![],
            }),
        );
        assert_eq!(ok, Ok(vec![]));
        // Another project's list is not this one's.
        assert!(
            pull_requests_reply(
                "p",
                Ok(ServerMsg::PullRequests {
                    project_id: "q".into(),
                    prs: vec![],
                }),
            )
            .is_err()
        );
        let gh = TransportError::Server {
            code: vibe_proto::ErrorCode::Conflict,
            message: "gh pr list failed: not logged in".into(),
        };
        assert_eq!(
            pull_requests_reply("p", Err(gh)),
            Err("gh pr list failed: not logged in".into())
        );
        assert_eq!(
            pr_session_reply(Ok(ServerMsg::Sessions(vec![]))),
            Err("the daemon started no session".into())
        );
        assert!(pr_session_reply(Ok(ServerMsg::Ok)).is_err());
    }

    #[test]
    fn local_socket_lives_under_the_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = local_socket(tmp.path()).unwrap();
        // Short temp paths fit a unix socket, so no /tmp fallback here.
        assert_eq!(sock, tmp.path().join("vibed.sock"));
        // and nothing was created
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// A bridge that dies before the handshake: what it printed on stderr
    /// is the error, not just "exited" (on Windows its stderr only reaches
    /// the GUI's log file).
    #[cfg(unix)]
    #[test]
    fn a_dead_bridge_says_why() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let target = Target::Local {
            state_dir: "/tmp/s".into(),
        };
        let e = rt.block_on(async {
            let argv: Vec<std::ffi::OsString> = vec![
                "sh".into(),
                "-c".into(),
                "echo 'vibed serve exited (exit code: 1)' >&2; echo 'last line' >&2; exit 1".into(),
            ];
            let (client, stderr) = spawn_bridge(&argv).await.unwrap();
            let _events = spawn_drain(&client);
            let err = client.handshake().await.unwrap_err();
            handshake_error(&target, err, &stderr.unwrap().finish().await)
        });
        assert_eq!(
            format!("{e:#}"),
            "`vibed attach` exited before the daemon answered:\n\
             vibed serve exited (exit code: 1)\nlast line"
        );
    }
}
