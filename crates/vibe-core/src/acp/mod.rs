//! Sessions run by an [Agent Client Protocol](https://agentclientprotocol.com)
//! agent (Gemini CLI, OpenCode, Codex or Claude through an adapter, ...):
//! the agent process speaks JSON-RPC on its stdio, and the session's chat
//! log ([`ChatRuntime`]) shows the conversation like a Claude chat.
//!
//! One agent process per running session, in its own process group, with
//! the worktree as its cwd. A dedicated thread runs a single-threaded tokio
//! runtime driving the ACP client (`agent-client-protocol` v1):
//!
//! 1. `initialize`, advertising `fs/read_text_file` and
//!    `fs/write_text_file` (confined to the worktree, see [`fs`]). The
//!    terminal capability is not advertised: agents then run commands
//!    themselves, which keeps their output and process handling theirs.
//! 2. `session/load` of the session's stored ACP session id when the agent
//!    supports it (its replayed history is skipped: the chat log has it),
//!    else `session/new` with `cwd` = the worktree. The id is stored in
//!    `<state>/sessions/<id>/acp.json`.
//! 3. `session/prompt` per user message, one at a time (later ones queue);
//!    [`AcpRuntime::interrupt`] sends `session/cancel`. Updates are mapped
//!    by [`map::AcpMapper`].
//!
//! `session/request_permission` is answered "allow" when the daemon's
//! `acp_auto_approve` is on (the default, like Claude's
//! `--dangerously-skip-permissions`); otherwise it is forwarded as an
//! `AgentEvent::PermissionAsk` and waits for
//! [`AcpRuntime::permission_reply`].
//!
//! Status (through the chat runtime): `Starting` until the ACP session is
//! ready, `Working` while prompts are pending, `NeedsInput` while a
//! permission is asked, else `Idle` (also without a process: the next
//! message starts one).

pub mod fs;
pub mod map;

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::{Agent, ByteStreams, Client};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use vibe_proto::{AgentEvent, ChatEvent, ContentBlock, SessionStatus};

use crate::chat::{AcpNotice, ChatRuntime};
use crate::error::{CoreError, Result};
use crate::proctree::{self, Signal, Tree};
use map::{AcpMapper, Mapped};

/// The session's ACP state in its state dir.
pub const ACP_STATE_FILE: &str = "acp.json";
/// How long a stopping agent gets to exit by itself once its stdin closed.
const STOP_EOF_GRACE: Duration = Duration::from_secs(2);
/// After SIGHUP (then SIGKILL) to its process group, how long to wait.
const STOP_SIGNAL_GRACE: Duration = Duration::from_secs(1);
/// Poll interval while waiting for process groups to go away.
const GROUP_POLL: Duration = Duration::from_millis(20);
/// How long `initialize`, `session/load` and `session/new` may take each
/// (the first `npx` run of an adapter downloads it).
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(120);
/// Start of the error when a setup step timed out.
const NO_RESPONSE: &str = "the agent didn't respond";
/// How long a prompt waits for its turn's "before" snapshot.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(2);
/// Stderr kept for error messages.
const STDERR_KEEP: usize = 8 * 1024;

/// How to start the agent.
#[derive(Debug, Clone)]
pub struct AcpLaunch {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// The worktree: the agent's cwd and its session's `cwd`.
    pub cwd: PathBuf,
    pub path_env: Option<OsString>,
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment.
    pub env_remove: Vec<String>,
    /// The agent's name (attribution: `AgentRef::kind`).
    pub agent: String,
    /// Answer permission requests "allow" without asking.
    pub auto_approve: bool,
    /// Limit for each of `initialize`, `session/load` and `session/new`
    /// ([`SETUP_TIMEOUT`] normally).
    pub setup_timeout: Duration,
}

/// `acp.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct AcpState {
    #[serde(default)]
    session_id: Option<String>,
}

/// A user message for the agent: the blocks as sent, with `File` paths
/// already resolved to absolute paths inside the worktree.
#[derive(Debug, Clone)]
pub struct Prompt {
    pub blocks: Vec<ContentBlock>,
}

enum Cmd {
    Prompt(Prompt),
    Cancel,
    Shutdown,
}

/// The ACP side of one session. Shared behind an `Arc`.
pub struct AcpRuntime {
    session_id: String,
    chat: Arc<ChatRuntime>,
    /// The session's private state dir.
    dir: PathBuf,
    notices: mpsc::UnboundedSender<AcpNotice>,
    inner: Mutex<Inner>,
    exited: Condvar,
    /// Process groups of every agent process started; see
    /// `ChatRuntime::groups`.
    groups: Mutex<Vec<Tree>>,
    /// Permission requests waiting for the user: request id -> answer
    /// (`None`: the turn was cancelled).
    permissions: Mutex<HashMap<String, oneshot::Sender<Option<bool>>>>,
    /// Prompts sent and not finished yet (queued ones included).
    pending: AtomicUsize,
}

struct Inner {
    proc: Option<Proc>,
    generation: u64,
}

struct Proc {
    generation: u64,
    tx: mpsc::UnboundedSender<Cmd>,
    stopping: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl AcpRuntime {
    pub fn new(
        session_id: &str,
        chat: Arc<ChatRuntime>,
        dir: PathBuf,
        notices: mpsc::UnboundedSender<AcpNotice>,
    ) -> Arc<Self> {
        Arc::new(Self {
            session_id: session_id.to_string(),
            chat,
            dir,
            notices,
            inner: Mutex::new(Inner {
                proc: None,
                generation: 0,
            }),
            exited: Condvar::new(),
            groups: Mutex::new(Vec::new()),
            permissions: Mutex::new(HashMap::new()),
            pending: AtomicUsize::new(0),
        })
    }

    pub fn is_running(&self) -> bool {
        lock(&self.inner).proc.is_some()
    }

    /// The ACP session id stored for this session, if any.
    pub fn stored_session_id(&self) -> Option<String> {
        std::fs::read(self.dir.join(ACP_STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<AcpState>(&b).ok())
            .and_then(|s| s.session_id)
    }

    fn store_session_id(&self, id: &str) -> Result<()> {
        crate::sessions::create_private_dir(&self.dir)?;
        let json = serde_json::to_vec(&AcpState {
            session_id: Some(id.to_string()),
        })
        .map_err(|e| CoreError::SessionState(format!("acp state: {e}")))?;
        crate::fsutil::write_atomic(&self.dir.join(ACP_STATE_FILE), &json)?;
        Ok(())
    }

    fn set_status(&self, status: SessionStatus) {
        self.chat.set_status(status);
    }

    /// Status after a prompt (or the session setup) finished.
    fn settle_status(&self) {
        let status = if self.pending.load(Ordering::SeqCst) > 0 {
            SessionStatus::Working
        } else {
            SessionStatus::Idle
        };
        self.set_status(status);
    }

    fn emit(&self, mapped: Mapped) {
        if let Err(e) = self.chat.record(mapped.events) {
            eprintln!("vibe-core: chat log of {}: {e}", self.session_id);
        }
        for event in mapped.live {
            if let Err(e) = self.chat.announce_live(event) {
                eprintln!("vibe-core: chat log of {}: {e}", self.session_id);
            }
        }
        for payload in mapped.hooks {
            let _ = self.notices.send(AcpNotice::Hook {
                session_id: self.session_id.clone(),
                payload,
                applied: None,
            });
        }
        if let Some(title) = mapped.title {
            let _ = self.notices.send(AcpNotice::Title {
                session_id: self.session_id.clone(),
                title,
            });
        }
    }

    fn record(&self, events: Vec<ChatEvent>) {
        self.emit(Mapped {
            events,
            ..Mapped::default()
        });
    }

    /// Start the agent (`session/load` of the stored session when the
    /// agent can, else `session/new`). Errors if it is running already or
    /// can't be spawned; later failures are reported in the chat log.
    pub fn start(self: &Arc<Self>, launch: &AcpLaunch) -> Result<()> {
        let mut inner = lock(&self.inner);
        if inner.proc.is_some() {
            return Err(CoreError::AlreadyRunning(self.session_id.clone()));
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut cmd = tokio::process::Command::new(&launch.command);
        cmd.args(&launch.args)
            .current_dir(&launch.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env("VIBE_SESSION_ID", &self.session_id)
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        for k in crate::agent_env::PARENT_SESSION_ENV {
            cmd.env_remove(k);
        }
        for k in &launch.env_remove {
            cmd.env_remove(k);
        }
        if let Some(p) = &launch.path_env {
            cmd.env("PATH", p);
        }
        for (k, v) in &launch.env {
            cmd.env(k, v);
        }
        let child = {
            let _guard = rt.enter();
            cmd.spawn().map_err(|e| {
                CoreError::Io(std::io::Error::new(
                    e.kind(),
                    format!("starting {}: {e}", launch.command.display()),
                ))
            })?
        };
        #[cfg(unix)]
        let tree = child
            .id()
            .map(|pid| Ok::<_, std::io::Error>(Tree::group(pid)));
        #[cfg(windows)]
        let tree = child.raw_handle().map(Tree::job);
        match tree {
            Some(Ok(t)) => lock(&self.groups).push(t),
            Some(Err(e)) => {
                let mut child = child;
                let _ = child.start_kill();
                return Err(e.into());
            }
            None => {}
        }
        inner.generation += 1;
        let generation = inner.generation;
        let (tx, rx) = mpsc::unbounded_channel();
        inner.proc = Some(Proc {
            generation,
            tx,
            stopping: false,
        });
        drop(inner);
        self.set_status(SessionStatus::Starting);
        let me = Arc::clone(self);
        let launch = launch.clone();
        let spawned = std::thread::Builder::new()
            .name("vibe-acp".into())
            .spawn(move || {
                let result = rt.block_on(me.drive(generation, &launch, child, rx));
                me.finish(generation, result);
            });
        if let Err(e) = spawned {
            self.signal_groups(Signal::Kill);
            lock(&self.inner).proc = None;
            self.exited.notify_all();
            self.set_status(SessionStatus::Idle);
            return Err(e.into());
        }
        Ok(())
    }

    /// Queue a user message (the agent runs prompts one at a time).
    pub fn prompt(&self, prompt: Prompt) -> Result<()> {
        let inner = lock(&self.inner);
        let Some(p) = inner.proc.as_ref().filter(|p| !p.stopping) else {
            return Err(CoreError::NotRunning(self.session_id.clone()));
        };
        self.pending.fetch_add(1, Ordering::SeqCst);
        if p.tx.send(Cmd::Prompt(prompt)).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return Err(CoreError::NotRunning(self.session_id.clone()));
        }
        drop(inner);
        if self.chat.status() != SessionStatus::Starting {
            self.set_status(SessionStatus::Working);
        }
        Ok(())
    }

    /// `session/cancel` the running prompt (and drop queued ones). False
    /// when nothing runs.
    pub fn interrupt(&self) -> bool {
        if self.pending.load(Ordering::SeqCst) == 0 {
            return false;
        }
        let inner = lock(&self.inner);
        let sent = inner
            .proc
            .as_ref()
            .is_some_and(|p| p.tx.send(Cmd::Cancel).is_ok());
        drop(inner);
        // Unanswered permission requests are answered "cancelled".
        for (_, tx) in lock(&self.permissions).drain() {
            let _ = tx.send(None);
        }
        sent
    }

    /// The user's answer to a forwarded permission request. False if no
    /// such request is waiting.
    pub fn permission_reply(&self, request_id: &str, allow: bool) -> bool {
        match lock(&self.permissions).remove(request_id) {
            Some(tx) => tx.send(Some(allow)).is_ok(),
            None => false,
        }
    }

    /// Stop the agent and everything it started: close the connection
    /// (the agent sees end of input), give it [`STOP_EOF_GRACE`] to exit,
    /// then SIGHUP and SIGKILL its process group(s).
    pub fn stop(&self) -> Result<()> {
        if self.close() {
            self.wait_stopped(Instant::now() + STOP_EOF_GRACE);
        }
        for sig in [Signal::Hangup, Signal::Kill] {
            self.signal_groups(sig);
            if self.wait_all_gone(Instant::now() + STOP_SIGNAL_GRACE) {
                return Ok(());
            }
        }
        if self.is_running() {
            return Err(CoreError::Pty(format!(
                "ACP agent of session {} did not exit",
                self.session_id
            )));
        }
        Ok(())
    }

    /// Like [`stop`](Self::stop) without waiting (daemon shutdown).
    pub fn hangup(&self) {
        self.close();
        self.signal_groups(Signal::Hangup);
    }

    /// After [`hangup`](Self::hangup): wait up to `deadline`, then SIGKILL.
    pub fn reap(&self, deadline: Instant) {
        if !self.wait_all_gone(deadline) {
            self.signal_groups(Signal::Kill);
            self.wait_all_gone(Instant::now() + STOP_SIGNAL_GRACE);
        }
    }

    /// Mark the process as stopping and ask the driver to end. False if no
    /// process runs.
    fn close(&self) -> bool {
        let mut inner = lock(&self.inner);
        match inner.proc.as_mut() {
            Some(p) => {
                p.stopping = true;
                let _ = p.tx.send(Cmd::Shutdown);
                true
            }
            None => false,
        }
    }

    fn signal_groups(&self, sig: Signal) {
        proctree::signal(&mut lock(&self.groups), sig);
    }

    fn wait_stopped(&self, deadline: Instant) -> bool {
        let mut inner = lock(&self.inner);
        while inner.proc.is_some() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            inner = self
                .exited
                .wait_timeout(inner, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    fn wait_all_gone(&self, deadline: Instant) -> bool {
        if !self.wait_stopped(deadline) {
            return false;
        }
        loop {
            self.signal_groups(Signal::Probe);
            if lock(&self.groups).is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(GROUP_POLL);
        }
    }

    /// Run the agent until it exits or the connection ends. `Ok(code)`:
    /// the process exit code; `Err`: what went wrong.
    async fn drive(
        self: &Arc<Self>,
        generation: u64,
        launch: &AcpLaunch,
        mut child: tokio::process::Child,
        rx: mpsc::UnboundedReceiver<Cmd>,
    ) -> Exit {
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let buf = Arc::clone(&stderr_buf);
        let stderr_task = tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        let mut b = lock(&buf);
                        b.extend_from_slice(&chunk[..n]);
                        if b.len() > STDERR_KEEP {
                            let cut = b.len() - STDERR_KEEP;
                            b.drain(..cut);
                        }
                    }
                }
            }
        });
        let shared = Arc::new(Shared {
            mapper: Mutex::new(AcpMapper::new(&launch.agent, &launch.cwd)),
            replaying: AtomicBool::new(false),
            turn: Mutex::new(None),
        });
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let conn = self.connect(generation, launch, Arc::clone(&shared), transport, rx);
        tokio::pin!(conn);
        let mut error = None;
        let status;
        tokio::select! {
            r = &mut conn => {
                if let Err(e) = r {
                    error = Some(e);
                }
                // The connection is over: the agent should exit at end of
                // input; give it a moment, then its group is signalled.
                match tokio::time::timeout(STOP_EOF_GRACE, child.wait()).await {
                    Ok(Ok(s)) => status = Some(s),
                    _ => {
                        self.signal_groups(Signal::Hangup);
                        if let Ok(Ok(s)) =
                            tokio::time::timeout(STOP_SIGNAL_GRACE, child.wait()).await
                        {
                            status = Some(s);
                        } else {
                            self.signal_groups(Signal::Kill);
                            status = child.wait().await.ok();
                        }
                    }
                }
            }
            s = child.wait() => {
                status = s.ok();
                // Let the connection take in what the agent wrote last
                // (a background job may hold its stdout open: don't wait
                // for end of input).
                if let Ok(Err(e)) = tokio::time::timeout(Duration::from_secs(1), &mut conn).await {
                    error = Some(e);
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), stderr_task).await;
        let stderr = String::from_utf8_lossy(&lock(&stderr_buf))
            .trim()
            .to_string();
        // A turn still running ends here.
        let turn = lock(&shared.turn).take();
        let ended = turn.map(|started| {
            let why = error
                .clone()
                .unwrap_or_else(|| "the agent exited during the turn".to_string());
            lock(&shared.mapper).end_turn(None, Some(why), started.elapsed().as_millis() as u64)
        });
        Exit {
            code: status.and_then(|s| s.code()),
            error,
            stderr,
            ended,
        }
    }

    /// The ACP client: handlers for the agent's requests and
    /// notifications, and the main loop (setup, then prompts).
    async fn connect(
        self: &Arc<Self>,
        generation: u64,
        launch: &AcpLaunch,
        shared: Arc<Shared>,
        transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
        mut rx: mpsc::UnboundedReceiver<Cmd>,
    ) -> std::result::Result<(), String> {
        let (me_n, sh_n) = (Arc::clone(self), Arc::clone(&shared));
        let (me_p, auto) = (Arc::clone(self), launch.auto_approve);
        let cwd_r = launch.cwd.clone();
        let (cwd_w, me_w, sh_w) = (launch.cwd.clone(), Arc::clone(self), Arc::clone(&shared));
        let me = Arc::clone(self);
        let launch_main = launch.clone();
        Client
            .v1()
            .name("vibe-ide")
            .on_receive_notification(
                async move |n: acp::SessionNotification, _cx| {
                    if !sh_n.replaying.load(Ordering::SeqCst) {
                        let mapped = lock(&sh_n.mapper).update(n.update);
                        me_n.emit(mapped);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: acp::RequestPermissionRequest, responder, cx| {
                    me_p.on_permission(req, responder, &cx, auto)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::ReadTextFileRequest, responder, _cx| match fs::read_text(
                    &cwd_r, &req.path, req.line, req.limit,
                ) {
                    Ok(text) => responder.respond(acp::ReadTextFileResponse::new(text)),
                    Err(e) => responder.respond_with_error(
                        agent_client_protocol::Error::invalid_params().data(Value::String(e)),
                    ),
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::WriteTextFileRequest, responder, _cx| match fs::write_text(
                    &cwd_w,
                    &req.path,
                    &req.content,
                ) {
                    Ok(()) => {
                        let hooks = lock(&sh_w.mapper).file_written(&req.path);
                        me_w.emit(Mapped {
                            hooks,
                            ..Mapped::default()
                        });
                        responder.respond(acp::WriteTextFileResponse::new())
                    }
                    Err(e) => responder.respond_with_error(
                        agent_client_protocol::Error::invalid_params().data(Value::String(e)),
                    ),
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, async move |cx| {
                me.main_loop(generation, &cx, &shared, &launch_main, &mut rx)
                    .await
                    .map_err(|e| {
                        agent_client_protocol::Error::internal_error().data(Value::String(e))
                    })
            })
            .await
            .map_err(|e| error_text(&e))
    }

    fn on_permission(
        self: &Arc<Self>,
        req: acp::RequestPermissionRequest,
        responder: agent_client_protocol::v1::Responder<acp::RequestPermissionResponse>,
        cx: &agent_client_protocol::v1::ConnectionTo<Agent>,
        auto: bool,
    ) -> std::result::Result<(), agent_client_protocol::Error> {
        let pick = |allow: bool| {
            let kinds: &[acp::PermissionOptionKind] = if allow {
                &[
                    acp::PermissionOptionKind::AllowOnce,
                    acp::PermissionOptionKind::AllowAlways,
                ]
            } else {
                &[
                    acp::PermissionOptionKind::RejectOnce,
                    acp::PermissionOptionKind::RejectAlways,
                ]
            };
            kinds.iter().find_map(|k| {
                req.options
                    .iter()
                    .find(|o| o.kind == *k)
                    .map(|o| o.option_id.clone())
            })
        };
        let outcome = |id: Option<acp::PermissionOptionId>| match id {
            Some(id) => acp::RequestPermissionResponse::new(
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(id)),
            ),
            None => acp::RequestPermissionResponse::new(acp::RequestPermissionOutcome::Cancelled),
        };
        if auto {
            return responder.respond(outcome(pick(true)));
        }
        let (allow_id, reject_id) = (pick(true), pick(false));
        let request_id = format!("acp-perm-{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        lock(&self.permissions).insert(request_id.clone(), tx);
        let title = req.tool_call.fields.title.clone().unwrap_or_default();
        let _ = self.notices.send(AcpNotice::Agent {
            session_id: self.session_id.clone(),
            event: AgentEvent::PermissionAsk {
                request_id: request_id.clone(),
                tool_name: title.clone(),
                summary: title,
            },
        });
        self.set_status(SessionStatus::NeedsInput);
        let me = Arc::clone(self);
        cx.spawn(async move {
            let answer = rx.await.ok().flatten();
            lock(&me.permissions).remove(&request_id);
            if me.pending.load(Ordering::SeqCst) > 0 {
                me.set_status(SessionStatus::Working);
            }
            responder.respond(outcome(match answer {
                Some(true) => allow_id,
                Some(false) => reject_id,
                None => None,
            }))
        })
    }

    async fn main_loop(
        self: &Arc<Self>,
        generation: u64,
        cx: &agent_client_protocol::v1::ConnectionTo<Agent>,
        shared: &Shared,
        launch: &AcpLaunch,
        rx: &mut mpsc::UnboundedReceiver<Cmd>,
    ) -> std::result::Result<(), String> {
        let (cwd, agent_name, setup) = (
            launch.cwd.as_path(),
            launch.agent.as_str(),
            launch.setup_timeout,
        );
        let init = setup_step(
            setup,
            "initialize",
            cx.send_request(
                acp::InitializeRequest::new(ProtocolVersion::V1)
                    .client_capabilities(
                        acp::ClientCapabilities::new().fs(acp::FileSystemCapabilities::new()
                            .read_text_file(true)
                            .write_text_file(true)),
                    )
                    .client_info(acp::Implementation::new(
                        "vibe-ide",
                        env!("CARGO_PKG_VERSION"),
                    )),
            )
            .block_task(),
        )
        .await?;
        let images = init.agent_capabilities.prompt_capabilities.image;
        let can_load = init.agent_capabilities.load_session;
        let stored = self.stored_session_id();
        let mut session = None;
        if let (true, Some(id)) = (can_load, stored.as_ref()) {
            shared.replaying.store(true, Ordering::SeqCst);
            let loaded = setup_step(
                setup,
                "session/load",
                cx.send_request(acp::LoadSessionRequest::new(id.clone(), cwd.to_path_buf()))
                    .block_task(),
            )
            .await;
            shared.replaying.store(false, Ordering::SeqCst);
            match loaded {
                Ok(_) => session = Some(acp::SessionId::new(id.clone())),
                Err(e) if e.starts_with(NO_RESPONSE) => return Err(e),
                Err(e) => self.record(vec![ChatEvent::Status {
                    text: format!(
                        "{agent_name} couldn't resume the conversation ({e}); starting a new one"
                    ),
                }]),
            }
        } else if stored.is_some() {
            self.record(vec![ChatEvent::Status {
                text: format!(
                    "{agent_name} can't resume conversations; starting a new one \
                     (it doesn't remember the messages above)"
                ),
            }]);
        }
        let session = match session {
            Some(s) => s,
            None => {
                let new = setup_step(
                    setup,
                    "session/new",
                    cx.send_request(acp::NewSessionRequest::new(cwd.to_path_buf()))
                        .block_task(),
                )
                .await?;
                if let Err(e) = self.store_session_id(&new.session_id.0) {
                    eprintln!(
                        "vibe-core: storing the ACP session of {}: {e}",
                        self.session_id
                    );
                }
                new.session_id
            }
        };
        if !self.is_current(generation) {
            return Ok(());
        }
        self.settle_status();

        let mut queue: VecDeque<Prompt> = VecDeque::new();
        loop {
            let prompt = match queue.pop_front() {
                Some(p) => p,
                None => {
                    let cmd = tokio::select! {
                        cmd = rx.recv() => cmd,
                        // The agent hung up (it exited): the exit is reported.
                        () = cx.incoming_closed() => return Ok(()),
                    };
                    match cmd {
                        None | Some(Cmd::Shutdown) => return Ok(()),
                        Some(Cmd::Cancel) => continue,
                        Some(Cmd::Prompt(p)) => p,
                    }
                }
            };
            let blocks = prompt_blocks(&prompt.blocks, images, agent_name);
            // Before the prompt: the "before" snapshot of the turn's
            // worktree-wide run is taken while the agent is still thinking.
            let hooks = lock(&shared.mapper).begin_turn();
            let mut applied = Vec::new();
            for payload in hooks {
                let (tx, rx) = oneshot::channel();
                let _ = self.notices.send(AcpNotice::Hook {
                    session_id: self.session_id.clone(),
                    payload,
                    applied: Some(tx),
                });
                applied.push(rx);
            }
            for rx in applied {
                // Dropped unapplied (no telemetry): don't wait.
                let _ = tokio::time::timeout(SNAPSHOT_WAIT, rx).await;
            }
            *lock(&shared.turn) = Some(Instant::now());
            let request = cx
                .send_request(acp::PromptRequest::new(session.clone(), blocks))
                .block_task();
            tokio::pin!(request);
            let mut shutdown = false;
            let result = loop {
                tokio::select! {
                    r = &mut request => break r,
                    cmd = rx.recv() => match cmd {
                        Some(Cmd::Prompt(p)) => queue.push_back(p),
                        Some(Cmd::Cancel) => {
                            // Queued prompts go too.
                            let dropped = queue.len();
                            queue.clear();
                            self.done_prompts(dropped);
                            let _ = cx.send_notification(acp::CancelNotification::new(session.clone()));
                        }
                        None | Some(Cmd::Shutdown) => {
                            shutdown = true;
                            let _ = cx.send_notification(acp::CancelNotification::new(session.clone()));
                            // Wait briefly for the cancelled turn to end.
                            break tokio::time::timeout(STOP_EOF_GRACE, &mut request)
                                .await
                                .unwrap_or_else(|_| {
                                    Err(agent_client_protocol::Error::internal_error()
                                        .data(Value::String("stopped".into())))
                                });
                        }
                    },
                }
            };
            let started = lock(&shared.turn).take();
            let ms = started.map_or(0, |s| s.elapsed().as_millis() as u64);
            let mapped = {
                let mut m = lock(&shared.mapper);
                match result {
                    Ok(r) => m.end_turn(Some(r.stop_reason), None, ms),
                    // Stopping cancelled the turn: no error to report.
                    Err(_) if shutdown => m.end_turn(Some(acp::StopReason::Cancelled), None, ms),
                    Err(e) => m.end_turn(None, Some(error_text(&e)), ms),
                }
            };
            self.emit(mapped);
            self.done_prompts(1);
            if shutdown {
                return Ok(());
            }
            self.settle_status();
        }
    }

    /// `n` prompts finished (or were dropped); never below zero.
    fn done_prompts(&self, n: usize) {
        let mut cur = self.pending.load(Ordering::SeqCst);
        loop {
            let next = cur.saturating_sub(n);
            match self
                .pending
                .compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    fn is_current(&self, generation: u64) -> bool {
        lock(&self.inner)
            .proc
            .as_ref()
            .is_some_and(|p| p.generation == generation && !p.stopping)
    }

    /// The driver thread is done: report an unexpected exit, mark the
    /// session idle.
    fn finish(&self, generation: u64, exit: Exit) {
        // Report first and leave the process registered until the status
        // is final, so "not running" always comes with a settled status.
        let stopping = {
            let inner = lock(&self.inner);
            match inner.proc.as_ref().filter(|p| p.generation == generation) {
                Some(p) => p.stopping,
                None => return,
            }
        };
        if let Some(ended) = exit.ended {
            self.emit(ended);
        }
        if !stopping {
            let mut message = match (exit.code, &exit.error) {
                (_, Some(e)) => format!("The ACP agent failed: {e}"),
                (Some(0), None) => "The ACP agent exited".to_string(),
                (Some(c), None) => format!("The ACP agent exited with code {c}"),
                (None, None) => "The ACP agent was killed".to_string(),
            };
            let tail = tail(&exit.stderr, 2000);
            if !tail.is_empty() {
                message.push_str(":\n");
                message.push_str(&tail);
            }
            self.record(vec![ChatEvent::Error { message }]);
        }
        self.pending.store(0, Ordering::SeqCst);
        for (_, tx) in lock(&self.permissions).drain() {
            let _ = tx.send(None);
        }
        self.set_status(SessionStatus::Idle);
        {
            let mut inner = lock(&self.inner);
            if inner
                .proc
                .as_ref()
                .is_some_and(|p| p.generation == generation)
            {
                inner.proc = None;
            }
        }
        self.exited.notify_all();
        // Status listeners re-read `is_running` too.
        self.chat.notify_status();
    }
}

/// State shared between the handlers and the main loop.
struct Shared {
    mapper: Mutex<AcpMapper>,
    /// `session/load` is replaying history: its updates are skipped.
    replaying: AtomicBool,
    /// When the running prompt started.
    turn: Mutex<Option<Instant>>,
}

/// How the driver ended.
struct Exit {
    code: Option<i32>,
    error: Option<String>,
    stderr: String,
    /// The end of a turn that was running.
    ended: Option<Mapped>,
}

/// One setup request, bounded by [`SETUP_TIMEOUT`].
async fn setup_step<T>(
    limit: Duration,
    what: &str,
    request: impl std::future::Future<Output = std::result::Result<T, agent_client_protocol::Error>>,
) -> std::result::Result<T, String> {
    match tokio::time::timeout(limit, request).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(format!("{what} failed: {}", error_text(&e))),
        Err(_) => Err(format!(
            "{NO_RESPONSE} to {what} within {:.1} s",
            limit.as_secs_f32()
        )),
    }
}

/// A protocol error as text: its message, plus its data when that's a
/// string (our handlers put the reason there).
fn error_text(e: &agent_client_protocol::Error) -> String {
    match &e.data {
        Some(Value::String(s)) if !s.is_empty() => format!("{}: {s}", e.message),
        Some(other) if !other.is_null() => format!("{}: {other}", e.message),
        _ => e.message.clone(),
    }
}

/// The user's blocks as ACP content: text, images (when the agent accepts
/// them, else a note) and `resource_link`s for attached files.
pub fn prompt_blocks(blocks: &[ContentBlock], images: bool, agent: &str) -> Vec<acp::ContentBlock> {
    blocks
        .iter()
        .map(|b| match b {
            ContentBlock::Text(t) => acp::ContentBlock::Text(acp::TextContent::new(t.clone())),
            ContentBlock::Image { media_type, data } if images => acp::ContentBlock::Image(
                acp::ImageContent::new(vibe_agent::chat::base64_encode(data), media_type.clone()),
            ),
            ContentBlock::Image { .. } => acp::ContentBlock::Text(acp::TextContent::new(format!(
                "[An image was attached, but {agent} doesn't accept images.]"
            ))),
            ContentBlock::File { name, path } => acp::ContentBlock::ResourceLink(
                acp::ResourceLink::new(name.clone(), file_uri(path)),
            ),
        })
        .collect()
}

/// `file://` URI of an absolute path (percent-encoding what must be).
pub fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The last `max` bytes of `s` (on a char boundary).
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Runs `sleep`.
    #[cfg(unix)]
    #[test]
    fn an_agent_that_never_answers_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let (notices, _) = tokio::sync::broadcast::channel(64);
        let chat = ChatRuntime::new("s", dir.path().join("state"), notices);
        let rt = AcpRuntime::new("s", Arc::clone(&chat), dir.path().join("state"), tx);
        rt.start(&AcpLaunch {
            command: "sleep".into(),
            args: vec!["30".into()],
            cwd: dir.path().to_path_buf(),
            path_env: None,
            env: vec![],
            env_remove: vec![],
            agent: "mute".into(),
            auto_approve: true,
            setup_timeout: Duration::from_millis(300),
        })
        .unwrap();
        assert_eq!(chat.status(), SessionStatus::Starting);
        let deadline = Instant::now() + Duration::from_secs(10);
        while rt.is_running() {
            assert!(Instant::now() < deadline, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(chat.status(), SessionStatus::Idle);
        let (log, _) = chat.history(None, 10).unwrap();
        let errors: Vec<String> = log
            .into_iter()
            .filter_map(|e| match e.event {
                ChatEvent::Error { message } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("didn't respond to initialize"),
            "{errors:?}"
        );
        rt.stop().unwrap();
    }

    #[test]
    fn uris_and_blocks() {
        assert_eq!(file_uri("/w/a b/ü.txt"), "file:///w/a%20b/%C3%BC.txt");
        let blocks = prompt_blocks(
            &[
                ContentBlock::Text("hi".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: vec![1, 2, 3],
                },
                ContentBlock::File {
                    name: "n.txt".into(),
                    path: "/w/n.txt".into(),
                },
            ],
            true,
            "x",
        );
        let v = serde_json::to_value(&blocks).unwrap();
        assert_eq!(v[0]["type"], "text");
        assert_eq!(v[1]["type"], "image");
        assert_eq!(v[1]["mimeType"], "image/png");
        assert_eq!(v[1]["data"], "AQID");
        assert_eq!(v[2]["type"], "resource_link");
        assert_eq!(v[2]["uri"], "file:///w/n.txt");
        let no_images = prompt_blocks(
            &[ContentBlock::Image {
                media_type: "image/png".into(),
                data: vec![1],
            }],
            false,
            "gemini",
        );
        let v = serde_json::to_value(&no_images).unwrap();
        assert_eq!(v[0]["type"], "text");
        assert!(v[0]["text"].as_str().unwrap().contains("gemini"));
    }
}
