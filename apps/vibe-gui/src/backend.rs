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

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use tokio::runtime::{Handle, Runtime};
use vibe_proto::{
    ClientMsg, ForeignSchedule, ProjectInfo, PullRequestInfo, Schedule, ScheduleDraft,
    ScheduleInfo, ScheduleRun, ScheduleTrigger, SchedulerStatus, ServerMsg, SessionInfo,
};
use vibe_transport::{Client, ClientEvent, TransportError};

use crate::bootstrap::{self, Step, VibedVersion};
use crate::cli::{self, Target};

/// The tokio runtime backing all daemon connections.
pub fn start_runtime() -> io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("vibe-backend")
        .enable_all()
        .build()
}

pub use vibe_client::Welcome;
// Shared with Jarvis (`vibe-client`).
pub use vibe_client::connect::{error_text, is_version_mismatch, local_socket};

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

/// Open and handshake one connection ([`vibe_client::connect`]).
async fn handshaken(rt: &Handle, target: &Target, vibed: &Path) -> anyhow::Result<Connection> {
    let vibe_client::Connected {
        client,
        welcome,
        events,
    } = vibe_client::connect(target, vibed).await?;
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
    let out = vibe_client::connect::run_local(&cli::local_version_argv(vibed))
        .await
        .map_err(|e| vibe_client::connect::local_spawn_error(vibed, e))?;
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
        let stopped =
            vibe_client::connect::run_local(&cli::local_stop_argv(vibed, state_dir)).await;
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
