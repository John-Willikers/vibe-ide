//! One client connection: auth, handshake, request dispatch, PTY pumps.
//!
//! Layout per connection:
//! - the connection task reads frames and dispatches requests;
//! - a single writer task owns the socket's write half and drains an mpsc
//!   queue, so responses, PTY pumps and `SessionUpdated` events interleave
//!   without tearing frames;
//! - one pump task per attached session forwards its output as `PtyData`;
//! - one input writer thread per session written to (`PtyInput`/
//!   `PtyResize`), fed by a queue bounded in bytes
//!   ([`INPUT_BACKLOG_BYTES`]), so an agent that stops reading its stdin
//!   can't stall the connection: when the backlog is full the request
//!   fails with `Conflict` ("input backlog") instead of blocking.
//!   Input needs no `Attach`; the writer lives until `EndSession` or
//!   disconnect (not `Detach`), so there is one writer per (connection,
//!   session) and input order is preserved;
//! - one forwarder task relays daemon-wide `SessionUpdated` and
//!   `AgentEvent` pushes;
//! - one more relays update state changes as `UpdateInfo`, once the
//!   client sent `CheckUpdate` (it needs the client's build).
//!   `DownloadUpdate` replies one chunk per request: a download never puts
//!   more than one chunk ahead of terminal output in the writer queue.
//!
//! `Attach`/`Detach` run inline, in arrival order. `PtyInput`/`PtyResize` are
//! queued in arrival order (their `Ok` means "queued"; a later write failure
//! is reported as an unsolicited `Error` on the session's input). Everything
//! else (git, filesystem) runs as its own task so a slow `CreateSession`
//! doesn't hold up keystrokes; responses carry the request's `req_id`, so
//! they may complete out of order.
//!
//! Known vibe-core limitation: a PTY write blocked on an agent that isn't
//! reading can stay blocked even after the agent exits (the write holds its
//! own handle to the PTY master). Input therefore goes through a dedicated
//! thread per (connection, session) instead of tokio's blocking pool; a
//! stuck write leaks that thread but can't stall shutdown.
//!
//! Authentication: the peer must run as the daemon's uid (`SO_PEERCRED`;
//! on Windows the pipe's DACL only lets the daemon's user in, see
//! `vibe-ipc`). That is the whole story for the socket, so `Hello.token`
//! is ignored.
//! Remote clients come in through `ssh host vibed attach`, which runs as the
//! ssh user and is therefore checked the same way.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncReadExt;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::{broadcast, mpsc};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::codec::{FramedRead, FramedWrite};
use vibe_core::tools::{is_run_id, is_tool_id};
use vibe_core::{Attachment, CoreError, CreateOpts};
use vibe_git::GitBackend as _;
use vibe_ipc::Stream;
use vibe_proto::{
    ClientMsg, Envelope, ErrorCode, FileScope, Frame, FrameCodec, GLOBAL_CHANNEL, MAX_FRAME_LEN,
    MergeResult, Message, PROTOCOL_VERSION, ProtoError, RunScope, ServerMsg, SessionInfo,
    SessionKind, SessionStatus, check_version,
};

use crate::claude_marketplaces::MarketVerb;
use crate::diff::{self, DiffError};
use crate::files::{self, FileError};
use crate::merge;
use crate::plans;
use crate::server::{Push, State, error_code};
use crate::updates::ClientBuild;

/// Inbound frame limit until a valid `Hello`.
pub const PRE_AUTH_MAX_FRAME: usize = 64 * 1024;
/// Outbound frames queued per connection before producers wait.
const OUT_CAPACITY: usize = 256;
/// Replay is split into frames of at most this many bytes.
const PTY_CHUNK: usize = 64 * 1024;
/// How long a pump whose stream closed waits for the exit status.
const EXIT_STATUS_GRACE: Duration = Duration::from_secs(1);
/// Input bytes queued per (connection, session) and not yet written to the
/// PTY before further `PtyInput`/`PtyResize` gets `Conflict`. Bounded by
/// bytes, not requests: a burst of keystrokes is many tiny requests, and
/// a count limit tripped whenever the writer thread was briefly
/// descheduled, reporting an agent that reads fine as stuck. A single
/// request larger than this is still accepted into an empty queue.
pub const INPUT_BACKLOG_BYTES: usize = 1024 * 1024;
/// Backlog cost of one queued request at least (resizes, tiny inputs), so
/// the number of queued requests stays bounded too.
const INPUT_MIN_COST: usize = 64;
/// How long a closing connection waits to flush its last frames.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// After closing, how long / how much unread peer input is discarded.
const LINGER_TIMEOUT: Duration = Duration::from_secs(1);
const LINGER_MAX_BYTES: usize = 1024 * 1024;

/// A failed request, ready for `ServerMsg::Error`.
#[derive(Debug)]
struct Fail {
    code: ErrorCode,
    message: String,
}

impl Fail {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<CoreError> for Fail {
    fn from(e: CoreError) -> Self {
        Self::new(error_code(&e), e.to_string())
    }
}

impl From<FileError> for Fail {
    fn from(e: FileError) -> Self {
        Self::new(e.code, e.message)
    }
}

impl From<crate::agents::EditError> for Fail {
    fn from((code, message): crate::agents::EditError) -> Self {
        Self::new(code, message)
    }
}

impl From<DiffError> for Fail {
    fn from(e: DiffError) -> Self {
        Self::new(e.code, e.message)
    }
}

impl From<crate::merge::MergeFail> for Fail {
    fn from(e: crate::merge::MergeFail) -> Self {
        Self::new(e.code, e.message)
    }
}

impl From<crate::plans::PlanFail> for Fail {
    fn from(e: crate::plans::PlanFail) -> Self {
        Self::new(e.code, e.message)
    }
}

impl From<JoinError> for Fail {
    fn from(e: JoinError) -> Self {
        Self::new(ErrorCode::Internal, format!("request handler failed: {e}"))
    }
}

type Reply = Result<ServerMsg, Fail>;

/// Run blocking vibe-core work off the async threads.
async fn blocking<T, F>(f: F) -> Result<T, Fail>
where
    F: FnOnce() -> Result<T, Fail> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await?
}

/// Producer side of the writer queue.
#[derive(Clone)]
struct Out(mpsc::Sender<Frame>);

impl Out {
    /// False once the connection is gone.
    async fn send(&self, frame: Frame) -> bool {
        self.0.send(frame).await.is_ok()
    }

    async fn control(&self, req_id: Option<u64>, msg: ServerMsg) -> bool {
        self.send(Frame::Control(Envelope {
            channel: GLOBAL_CHANNEL,
            req_id,
            msg: Message::Server(msg),
        }))
        .await
    }

    async fn error(
        &self,
        req_id: Option<u64>,
        code: ErrorCode,
        message: impl Into<String>,
    ) -> bool {
        self.control(
            req_id,
            ServerMsg::Error {
                code,
                message: message.into(),
            },
        )
        .await
    }

    async fn reply(&self, req_id: Option<u64>, reply: Reply) -> bool {
        match reply {
            Ok(msg) => self.control(req_id, msg).await,
            Err(f) => self.error(req_id, f.code, f.message).await,
        }
    }
}

/// Aborts the task when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    /// Abort and wait until the task is gone, so it can't queue another
    /// frame after this returns.
    async fn stop(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Serve one accepted connection until either side closes.
pub(crate) async fn handle(state: Arc<State>, stream: Stream) {
    let same_user = stream.peer_is_same_user();
    let (rd, wr) = tokio::io::split(stream);
    let (tx, rx) = mpsc::channel(OUT_CAPACITY);
    let mut writer = tokio::spawn(write_loop(FramedWrite::new(wr, FrameCodec::new()), rx));
    let out = Out(tx);
    let mut reader = FramedRead::new(rd, FrameCodec::with_max_frame_len(PRE_AUTH_MAX_FRAME));

    let authed = if same_user {
        handshake(&state, &out, &mut reader).await
    } else {
        out.error(
            None,
            ErrorCode::Unauthorized,
            "peer uid does not match the daemon",
        )
        .await;
        false
    };

    if authed {
        reader.decoder_mut().set_max_frame_len(MAX_FRAME_LEN);
        let update_client = Arc::new(std::sync::Mutex::new(None));
        let mut conn = Conn {
            state: Arc::clone(&state),
            out: out.clone(),
            pumps: HashMap::new(),
            inputs: HashMap::new(),
            retired: HashMap::new(),
            next_channel: 1,
            tasks: JoinSet::new(),
            update_client: Arc::clone(&update_client),
            system: None,
            run_watches: HashMap::new(),
        };
        let st = Arc::clone(&state);
        let _updates = AbortOnDrop(tokio::spawn(forward_updates(
            state.updates.subscribe(),
            out.clone(),
            move || session_list(Arc::clone(&st)),
        )));
        let _update_info = AbortOnDrop(tokio::spawn(forward_update_info(
            Arc::clone(&state.updater),
            update_client,
            out.clone(),
        )));
        let _limits = AbortOnDrop(tokio::spawn(forward_limits(
            Arc::clone(&state.limits),
            out.clone(),
        )));
        // Permission prompts already waiting (later ones are pushed).
        for (session_id, event) in state.permissions.asks() {
            out.control(None, ServerMsg::AgentEvent { session_id, event })
                .await;
        }
        conn.run(&mut reader).await;
        // Dropping `conn` and `_updates` aborts pumps and request tasks,
        // releasing their queue senders.
    }

    // Let queued frames (e.g. a final error) reach the peer, but don't hang
    // on a peer that stopped reading.
    drop(out);
    if tokio::time::timeout(FLUSH_TIMEOUT, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
    // The write half is closed now (the peer sees EOF after our last frame).
    // Discard whatever the peer still had in flight, e.g. the rest of an
    // oversized frame: closing a unix socket with unread input makes the
    // peer's read fail with ECONNRESET, which would swallow that last frame.
    let mut rd = reader.into_inner();
    let _ = tokio::time::timeout(LINGER_TIMEOUT, async {
        let mut buf = [0u8; 8192];
        let mut left = LINGER_MAX_BYTES;
        while left > 0 {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    })
    .await;
}

/// Expect `Hello` as the first frame. Returns true if the client may proceed.
async fn handshake(
    state: &State,
    out: &Out,
    reader: &mut FramedRead<ReadHalf<Stream>, FrameCodec>,
) -> bool {
    let (req_id, version) = match reader.next().await {
        None => return false,
        Some(Err(e)) => {
            out.error(None, e.code(), e.to_string()).await;
            return false;
        }
        Some(Ok(Frame::Control(Envelope {
            req_id,
            msg: Message::Client(ClientMsg::Hello { version, .. }),
            ..
        }))) => (req_id, version),
        Some(Ok(Frame::Control(Envelope { req_id, .. })))
        | Some(Ok(Frame::Undecodable { req_id, .. })) => {
            out.error(req_id, ErrorCode::InvalidRequest, "expected Hello")
                .await;
            return false;
        }
        Some(Ok(Frame::PtyData { .. })) => {
            out.error(None, ErrorCode::InvalidRequest, "expected Hello")
                .await;
            return false;
        }
    };
    if let Err(e) = check_version(version) {
        out.error(req_id, e.code(), e.to_string()).await;
        return false;
    }
    // Availability looks a few commands up on the agent PATH (stat calls).
    let agents = crate::agents::infos(state);
    out.control(
        req_id,
        ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
            // With CI build metadata (`0.1.0+build.57.a1b2c3d`), so a GUI
            // can tell builds of one version apart (the Windows local
            // daemon is restarted when the GUI ships another build).
            daemon_version: crate::vibe_build_info().semver(),
            host: state.host.clone(),
            projects_root: state.config.projects_root.to_string_lossy().into_owned(),
            agents,
            default_agent: state.sessions.default_agent(),
        },
    )
    .await
}

/// Authenticated connection state.
struct Conn {
    state: Arc<State>,
    out: Out,
    /// Session id -> its pump task.
    pumps: HashMap<String, AbortOnDrop>,
    /// Session id -> its input queue and writer thread: exactly one per
    /// (connection, session). Input needs no attachment, so the queue lives
    /// through `Detach`; it is closed on `EndSession` and on disconnect
    /// (dropping the sender lets the writer drain what's queued and exit).
    inputs: HashMap<String, InputQueue>,
    /// Writers whose queue was closed but which may still be draining. A
    /// new writer for the same session joins its predecessor before writing,
    /// so there is never more than one writer per session and connection.
    retired: HashMap<String, std::thread::JoinHandle<()>>,
    next_channel: u32,
    /// Requests running concurrently with the read loop.
    tasks: JoinSet<()>,
    /// The client's build, from its last `CheckUpdate`: `UpdateInfo` is
    /// pushed only once this is known.
    update_client: UpdateClient,
    /// Forwards `SystemStats` while the client watches (`WatchSystem`).
    system: Option<AbortOnDrop>,
    /// Forward `RunProcesses` of the runs the client watches (`WatchRun`),
    /// by run id.
    run_watches: HashMap<String, AbortOnDrop>,
}

type UpdateClient = Arc<std::sync::Mutex<Option<ClientBuild>>>;

impl Conn {
    async fn run(&mut self, reader: &mut FramedRead<ReadHalf<Stream>, FrameCodec>) {
        loop {
            tokio::select! {
                frame = reader.next() => match frame {
                    Some(Ok(frame)) => {
                        if !self.on_frame(frame).await {
                            return;
                        }
                    }
                    Some(Err(e)) => {
                        // The stream is out of sync; report and hang up.
                        self.out.error(None, e.code(), e.to_string()).await;
                        return;
                    }
                    None => return,
                },
                Some(_) = self.tasks.join_next(), if !self.tasks.is_empty() => {}
            }
        }
    }

    /// Returns false when the connection should close.
    async fn on_frame(&mut self, frame: Frame) -> bool {
        match frame {
            Frame::Control(Envelope {
                req_id,
                msg: Message::Client(msg),
                ..
            }) => self.on_request(req_id, msg).await,
            Frame::Control(Envelope { req_id, .. }) => {
                self.out
                    .error(
                        req_id,
                        ErrorCode::InvalidRequest,
                        "expected a client message",
                    )
                    .await
            }
            Frame::Undecodable { req_id, .. } => {
                self.out
                    .error(
                        req_id,
                        ErrorCode::InvalidRequest,
                        "could not decode request",
                    )
                    .await
            }
            Frame::PtyData { .. } => {
                self.out
                    .error(
                        None,
                        ErrorCode::InvalidRequest,
                        "clients send terminal input with PtyInput",
                    )
                    .await
            }
        }
    }

    async fn on_request(&mut self, req_id: Option<u64>, msg: ClientMsg) -> bool {
        let reply = match msg {
            ClientMsg::Hello { .. } => {
                Err(Fail::new(ErrorCode::InvalidRequest, "already said Hello"))
            }
            ClientMsg::Ping => Ok(ServerMsg::Pong),
            ClientMsg::Attach {
                session_id,
                since_offset,
            } => return self.attach(req_id, session_id, since_offset).await,
            ClientMsg::Detach { session_id } => {
                if let Some(p) = self.pumps.remove(&session_id) {
                    p.stop().await;
                }
                // Input is independent of attachment: keep the queue.
                Ok(ServerMsg::Ok)
            }
            ClientMsg::PtyInput { session_id, bytes } => {
                self.queue_input(session_id, Input::Bytes(Bytes::from(bytes)))
                    .await
            }
            ClientMsg::PtyResize {
                session_id,
                cols,
                rows,
            } => {
                self.queue_input(session_id, Input::Resize { cols, rows })
                    .await
            }
            ClientMsg::CheckUpdate {
                platform,
                current_build,
                current_commit,
                force,
            } => {
                let client = ClientBuild {
                    platform,
                    build: current_build,
                    commit: current_commit,
                };
                *self.update_client.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(client.clone());
                let updater = Arc::clone(&self.state.updater);
                if force {
                    // Marks the state Checking first, so the reply says so.
                    updater.check_now();
                }
                let out = self.out.clone();
                // Release notes may need a GitHub round trip.
                self.tasks.spawn(async move {
                    let reply = blocking(move || {
                        Ok(ServerMsg::UpdateInfo(Box::new(updater.info_for(&client))))
                    })
                    .await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::WatchSystem { on } => {
                if !on {
                    if let Some(t) = self.system.take() {
                        t.stop().await;
                    }
                } else if self.system.is_none() {
                    let watch = self.state.sysstats.watch();
                    self.system = Some(AbortOnDrop(tokio::spawn(forward_system(
                        watch,
                        self.out.clone(),
                    ))));
                }
                Ok(ServerMsg::Ok)
            }
            ClientMsg::WatchRun { run_id, on } => {
                if !on {
                    if let Some(t) = self.run_watches.remove(&run_id) {
                        t.stop().await;
                    }
                } else if !self.run_watches.contains_key(&run_id) {
                    let watch = self.state.sysstats.watch_run(&run_id);
                    let task = tokio::spawn(forward_run(watch, self.out.clone()));
                    self.run_watches.insert(run_id, AbortOnDrop(task));
                }
                Ok(ServerMsg::Ok)
            }
            ClientMsg::TidyDictation {
                text,
                vocabulary,
                context,
                model,
            } => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // ~3 s of `claude -p`: never in the request loop.
                self.tasks.spawn(async move {
                    let reply = crate::dictation::tidy(st, text, vocabulary, context, model)
                        .await
                        .map(|text| ServerMsg::TidiedDictation { text })
                        .map_err(|e| Fail::new(ErrorCode::Internal, e));
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::ImportGithubProject { repo, name, trust } => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // Minutes of `gh repo clone`, with progress pushed meanwhile.
                self.tasks.spawn(async move {
                    let progress = out.clone();
                    let reply =
                        blocking(move || import_github(&st, &progress, &repo, name, trust)).await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::CreateDevDrive { spec } => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // Minutes: a UAC prompt, then diskpart and a format.
                self.tasks.spawn(async move {
                    let progress = out.clone();
                    let reply = blocking(move || {
                        let mut on_line = |line: &str| {
                            // Best effort, like ImportProgress.
                            let _ = progress.0.try_send(Frame::Control(Envelope {
                                channel: GLOBAL_CHANNEL,
                                req_id: None,
                                msg: Message::Server(ServerMsg::DevDriveProgress {
                                    line: line.to_string(),
                                }),
                            }));
                        };
                        crate::devdrive::create(&st, spec, &mut on_line)
                            .map(|c| ServerMsg::DevDriveCreated(Box::new(c)))
                            .map_err(Fail::from)
                    })
                    .await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::DevDriveStatus => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // A second or two of PowerShell on Windows.
                self.tasks.spawn(async move {
                    let reply = blocking(move || {
                        crate::devdrive::status(&st)
                            .map(|r| ServerMsg::DevDriveStatus(Box::new(r)))
                            .map_err(Fail::from)
                    })
                    .await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::DevDriveAction { vhdx_path, action } => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // A UAC prompt, then up to a minute of retries or a scan.
                self.tasks.spawn(async move {
                    let progress = out.clone();
                    let reply = blocking(move || {
                        let mut on_line = |line: &str| {
                            // Best effort, like CreateDevDrive's.
                            let _ = progress.0.try_send(Frame::Control(Envelope {
                                channel: GLOBAL_CHANNEL,
                                req_id: None,
                                msg: Message::Server(ServerMsg::DevDriveProgress {
                                    line: line.to_string(),
                                }),
                            }));
                        };
                        crate::devdrive::action(&st, &vhdx_path, action, &mut on_line)
                            .map(|d| ServerMsg::DevDriveActionDone(Box::new(d)))
                            .map_err(Fail::from)
                    })
                    .await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::MoveProject { project_id, dest } => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // Minutes of copying, with progress pushed meanwhile.
                self.tasks.spawn(async move {
                    let progress = out.clone();
                    let reply =
                        blocking(move || move_project(&st, &progress, &project_id, &dest)).await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            ClientMsg::DraftScheduleFromText { text, project_hint } => {
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                // Seconds of `claude -p`: never in the request loop.
                self.tasks.spawn(async move {
                    let reply = crate::schedule_draft::draft(st, text, project_hint)
                        .await
                        .map(|d| ServerMsg::ScheduleDraft(Box::new(d)))
                        .map_err(|(code, e)| Fail::new(code, e));
                    out.reply(req_id, reply).await;
                });
                return true;
            }
            other => {
                if let ClientMsg::EndSession { session_id, .. }
                | ClientMsg::ForgetSession { session_id } = &other
                {
                    self.retire_input(session_id);
                }
                let st = Arc::clone(&self.state);
                let out = self.out.clone();
                self.tasks.spawn(async move {
                    let reply = blocking(move || handle_blocking(&st, other)).await;
                    out.reply(req_id, reply).await;
                });
                return true;
            }
        };
        self.out.reply(req_id, reply).await
    }

    /// Close the session's input queue; its writer drains and exits, and a
    /// later writer for the session waits for it.
    fn retire_input(&mut self, session_id: &str) {
        if let Some(q) = self.inputs.remove(session_id) {
            drop(q.tx);
            // Any older retired writer was already joined by `q.thread`.
            self.retired.insert(session_id.to_string(), q.thread);
        }
    }

    /// Queue input for the session's writer thread, creating it on first use.
    async fn queue_input(&mut self, session_id: String, input: Input) -> Reply {
        if !self.inputs.contains_key(&session_id) {
            // Fail fast for unknown sessions; later errors are reported async.
            let st = Arc::clone(&self.state);
            let sid = session_id.clone();
            blocking(move || {
                if is_tool_id(&sid) {
                    return st.sessions.tools().get(&sid).map(|_| ()).ok_or_else(|| {
                        Fail::new(
                            ErrorCode::NotFound,
                            format!("setup terminal {sid} not found"),
                        )
                    });
                }
                if is_run_id(&sid) {
                    return st.sessions.runs().get(&sid).map(|_| ()).ok_or_else(|| {
                        Fail::new(ErrorCode::NotFound, format!("run {sid} not found"))
                    });
                }
                Ok(st.sessions.get(&sid).map(|_| ())?)
            })
            .await?;
            let (tx, rx) = mpsc::unbounded_channel();
            let backlog = Arc::new(AtomicUsize::new(0));
            let (st, out, sid) = (
                Arc::clone(&self.state),
                self.out.clone(),
                session_id.clone(),
            );
            let previous = self.retired.remove(&session_id);
            let writer_backlog = Arc::clone(&backlog);
            let thread = std::thread::Builder::new()
                .name("vibed-input".into())
                .spawn(move || {
                    if let Some(p) = previous {
                        let _ = p.join(); // keep order behind its leftovers
                    }
                    input_loop(st, out, sid, rx, writer_backlog)
                })
                .map_err(|e| Fail::new(ErrorCode::Internal, format!("input thread: {e}")))?;
            self.state.stats.input_writer_started();
            self.inputs.insert(
                session_id.clone(),
                InputQueue {
                    tx,
                    backlog,
                    thread,
                },
            );
        }
        let q = &self.inputs[&session_id];
        let cost = input.cost();
        // Only this task adds to the backlog, so check-then-add can't race
        // past the limit; the writer only ever lowers it.
        let pending = q.backlog.load(Ordering::Acquire);
        if pending > 0 && pending + cost > INPUT_BACKLOG_BYTES {
            return Err(Fail::new(
                ErrorCode::Conflict,
                format!("input backlog: session {session_id} is not reading its input"),
            ));
        }
        q.backlog.fetch_add(cost, Ordering::AcqRel);
        match q.tx.send(input) {
            Ok(()) => Ok(ServerMsg::Ok),
            Err(_) => {
                // The writer thread is gone (it panicked); start over next time.
                self.retire_input(&session_id);
                Err(Fail::new(
                    ErrorCode::Internal,
                    format!("input queue for session {session_id} closed; retry"),
                ))
            }
        }
    }

    /// Bind the session to a fresh channel, reply `Attached`, then start
    /// pumping replay + live output. Replaces an existing pump for it.
    /// Sends its own reply (so `Attached` precedes the first `PtyData`).
    async fn attach(
        &mut self,
        req_id: Option<u64>,
        session_id: String,
        since_offset: Option<u64>,
    ) -> bool {
        // Stop the old pump first so its frames all precede `Attached`.
        if let Some(p) = self.pumps.remove(&session_id) {
            p.stop().await;
        }
        let st = Arc::clone(&self.state);
        let sid = session_id.clone();
        let mut att = match blocking(move || Ok(st.sessions.attach(&sid, since_offset)?)).await {
            Ok(att) => att,
            Err(f) => return self.out.reply(req_id, Err(f)).await,
        };
        let channel = self.next_channel;
        self.next_channel = self.next_channel.checked_add(1).unwrap_or(1);

        let attached = ServerMsg::Attached {
            session_id: session_id.clone(),
            channel,
            replay_from: att.replay_from,
            snapshot: att.snapshot.take(),
        };
        if !self.out.control(req_id, attached).await {
            return false;
        }
        let pump = tokio::spawn(pump(
            Arc::clone(&self.state),
            self.out.clone(),
            session_id.clone(),
            channel,
            att,
        ));
        self.pumps.insert(session_id, AbortOnDrop(pump));
        true
    }
}

/// Refuse to change the plan of an Epic, ended or non-code session (as
/// `SetSessionIssues` does).
fn plan_editable(state: &State, s: &SessionInfo) -> Result<(), Fail> {
    let why = if state.session_plans.is_epic(&s.id) {
        "An Epic session's issues can't change."
    } else if s.status == SessionStatus::Ended {
        "This session has ended: its issues can't change."
    } else if s.kind != SessionKind::Code {
        "Only a code session's issues can change."
    } else {
        return Ok(());
    };
    Err(Fail::new(ErrorCode::InvalidRequest, why))
}

/// `AcceptPlanProposal`: file a new issue (with the user's `edit`), then
/// add it, or the existing one, to the session's issues. A failure keeps
/// the proposal with the error on it.
fn accept_proposal(
    state: &State,
    session_id: &str,
    id: &str,
    edit: Option<vibe_proto::ProposalEdit>,
) -> Result<ServerMsg, Fail> {
    use vibe_proto::PlanProposalKind;
    let s = state.sessions.get(session_id)?;
    plan_editable(state, &s)?;
    let plans = &state.session_plans;
    let proposal = plans
        .begin_accept(session_id, id)
        .map_err(|e| Fail::new(ErrorCode::Conflict, e))?
        .ok_or_else(|| Fail::new(ErrorCode::NotFound, "No such plan proposal."))?;
    let fail = |filed: Option<(u64, String)>, e: String| {
        plans.accepted(session_id, id, filed, Some(e.clone()));
        Fail::new(ErrorCode::InvalidRequest, e)
    };
    let (number, filed) = match proposal.kind {
        PlanProposalKind::New {
            title,
            body,
            labels,
        } => {
            let (title, body, labels) = match edit {
                Some(e) => (e.title, e.body, e.labels),
                None => (title, body, labels),
            };
            let (title, body, labels) = match crate::session_plan::new_issue(&title, &body, &labels)
            {
                Ok(t) => t,
                Err(e) => {
                    // Nothing was tried: the proposal stays as it was.
                    plans.cancel_accept(session_id, id);
                    return Err(Fail::new(ErrorCode::InvalidRequest, e));
                }
            };
            let n = plans
                .file_issue(&s.project_id, &title, &body, &labels)
                .map_err(|e| fail(None, format!("Couldn't file the issue on GitHub: {e}")))?;
            eprintln!("vibed: filed #{n} for session {session_id}'s plan (proposal {id})");
            (n, Some((n, title)))
        }
        PlanProposalKind::Existing { number, .. } => {
            if !s.issues.contains(&number) {
                plans
                    .check_issues(&s.project_id, &[number])
                    .map_err(|e| fail(None, e))?;
            }
            (number, None)
        }
    };
    let info = state
        .sessions
        .set_issues(session_id, &[number], &[])
        .map_err(|e| {
            let what = if filed.is_some() { "Filed" } else { "Found" };
            fail(
                filed.clone(),
                format!("{what} #{number}, but couldn't add it: {e}"),
            )
        })?;
    plans.accepted(session_id, id, None, None);
    eprintln!(
        "vibed: session {session_id}'s issues are now {:?} (proposal accepted)",
        info.issues
    );
    state.publish(session_id);
    let plan = plans.issues_changed(&(&info).into());
    Ok(ServerMsg::SessionPlan(Box::new(plan)))
}

/// Requests that may block on git or the filesystem.
fn handle_blocking(state: &State, msg: ClientMsg) -> Reply {
    let projects = &state.projects;
    let sessions = &state.sessions;
    Ok(match msg {
        ClientMsg::ListProjects => {
            let mut list = projects.list()?;
            for p in &mut list {
                p.active_sessions = sessions.active_count(&p.id);
            }
            ServerMsg::Projects(list.into_iter().map(|p| state.with_storage(p)).collect())
        }
        ClientMsg::CreateProject { name } => {
            // Creating the project in the IDE is consent to trust it.
            let p = projects.create(&name)?;
            trust_project(state, &p.path);
            ServerMsg::ProjectOpened(state.with_storage(p))
        }
        ClientMsg::AddExistingProject { path, trust } => {
            let p = projects.add_existing(std::path::Path::new(&path))?;
            if trust {
                trust_project(state, &p.path);
            }
            ServerMsg::ProjectOpened(state.with_storage(p))
        }
        ClientMsg::ListGithubRepos { query } => ServerMsg::GithubRepos {
            repos: crate::import_github::list(state, query.as_deref())?,
        },
        ClientMsg::DeleteOldProjectCopy {
            project_id,
            old_path,
        } => {
            // Not while a move of it runs.
            let _moving = projects.begin_move(&project_id)?;
            let old = vibe_core::project_move::delete_old_copy(
                projects,
                &project_id,
                std::path::Path::new(&old_path),
            )?;
            eprintln!(
                "vibed: deleted {}, the old copy of moved project {project_id}",
                old.display()
            );
            ServerMsg::Ok
        }
        ClientMsg::CheckRepo { project_id } => {
            ServerMsg::RepoHealth(Box::new(crate::repo_health::check(state, &project_id)?))
        }
        ClientMsg::RepairRepo { project_id } => {
            ServerMsg::RepoRepaired(Box::new(crate::repo_health::repair(state, &project_id)?))
        }
        ClientMsg::OpenProject { project_id } => {
            let mut p = projects.open(&project_id)?;
            p.active_sessions = sessions.active_count(&p.id);
            ServerMsg::ProjectOpened(state.with_storage(p))
        }
        ClientMsg::CreateSession {
            project_id,
            base,
            agent,
            prompt,
            chat,
        } => {
            let opts = CreateOpts {
                base,
                agent,
                // `claude [args] -- <prompt>` starts with that prompt; the
                // `--` keeps a prompt like "--help" from being read as a flag.
                // In the chat, it is the first chat message.
                prompt,
                chat,
                ..CreateOpts::default()
            };
            ServerMsg::SessionCreated(sessions.create(&project_id, opts)?)
        }
        ClientMsg::ListSessions { project_id } => ServerMsg::Sessions(
            sessions
                .list(project_id.as_deref())
                .into_iter()
                .map(|s| state.with_cached_files(s))
                .collect(),
        ),
        ClientMsg::EndSession {
            session_id,
            cleanup,
            keep_branch,
        } => {
            // Never pull the worktree out from under a running merge.
            let _merging = state.merging.session(&session_id)?;
            // Its container has the worktree mounted.
            state.runs.end_session(&session_id);
            // Its commits are deleted: the tasks it ticked aren't done.
            let discard = cleanup && !keep_branch && !sessions.is_merged(&session_id)?;
            let (_, mut notes) = sessions.end_with_notes(&session_id, cleanup, keep_branch)?;
            if discard {
                notes.extend(state.session_plans.undo_ticks(&session_id).1);
            }
            state.session_plans.forget(&session_id);
            if notes.is_empty() {
                ServerMsg::Ok
            } else {
                ServerMsg::MergeResult(MergeResult {
                    session_id,
                    ok: true,
                    pr_url: None,
                    conflicts: Vec::new(),
                    message: notes.join(" "),
                })
            }
        }
        ClientMsg::ForgetSession { session_id } => {
            let _merging = state.merging.session(&session_id)?;
            state.runs.end_session(&session_id);
            sessions.forget(&session_id)?;
            state.session_plans.forget(&session_id);
            ServerMsg::Ok
        }
        ClientMsg::RestartSession { session_id } => {
            ServerMsg::SessionUpdated(state.with_cached_files(sessions.restart(&session_id)?))
        }
        ClientMsg::StopSession { session_id } => {
            ServerMsg::SessionUpdated(state.with_cached_files(sessions.stop(&session_id)?))
        }
        ClientMsg::ListDir { scope, path } => {
            let root = scope_root(state, &scope)?;
            let entries = files::list_dir(&root, &path)?;
            ServerMsg::DirListing { path, entries }
        }
        ClientMsg::BrowseHost { path } => files::browse_host(path.as_deref())?,
        ClientMsg::DevDrivePreflight { spec } => {
            ServerMsg::DevDrivePreflight(Box::new(crate::devdrive::preflight(state, spec)?))
        }
        ClientMsg::ReadFile { scope, path } => {
            let root = scope_root(state, &scope)?;
            let (bytes, is_binary) = files::read_file(&root, &path)?;
            ServerMsg::FileContent {
                path,
                bytes,
                is_binary,
            }
        }
        ClientMsg::GetDiff {
            session_id,
            path,
            mode,
        } => diff::get_diff(state, &session_id, path.as_deref(), mode)?,
        ClientMsg::ExpandDiff {
            session_id,
            path,
            old_start,
            new_start,
            count,
            mode,
        } => diff::expand_diff(
            state,
            &session_id,
            &path,
            (old_start, new_start, count),
            mode,
        )?,
        ClientMsg::ReadFileAt {
            session_id,
            path,
            side,
        } => diff::read_file_at(state, &session_id, &path, side)?,
        ClientMsg::GetDiffFiles {
            session_id,
            paths,
            mode,
        } => diff::get_diff_files(state, &session_id, &paths, mode)?,
        ClientMsg::UnmergedCommits { session_id } => ServerMsg::UnmergedCommits {
            base: sessions.base(&session_id)?,
            count: sessions.unmerged_commits(&session_id)?,
            // Undone only when ending deletes its work.
            ticks: match sessions.is_merged(&session_id)? {
                true => 0,
                false => state.session_plans.ticks_of(&session_id),
            },
            session_id,
        },
        ClientMsg::MergePreview { session_id } => {
            ServerMsg::MergePreview(Box::new(merge::preview(state, &session_id)?))
        }
        ClientMsg::Merge {
            session_id,
            strategy,
        } => ServerMsg::MergeResult(merge::merge(state, &session_id, strategy)?),
        ClientMsg::PrStatus { session_id } => {
            ServerMsg::PrStatus(merge::pr_status(state, &session_id)?)
        }
        ClientMsg::MergePr { session_id, method } => {
            ServerMsg::MergeResult(merge::merge_pr(state, &session_id, method)?)
        }
        ClientMsg::PullSessionBranch { session_id } => {
            ServerMsg::MergeResult(merge::pull_session_branch(state, &session_id)?)
        }
        ClientMsg::ListArchived { project_id } => {
            ServerMsg::Archived(merge::archived(state, &project_id)?)
        }
        ClientMsg::SessionDigest { session_id } => {
            ServerMsg::SessionDigest(Box::new(crate::session_text::digest(state, &session_id)?))
        }
        ClientMsg::SearchTranscripts { query, limit } => ServerMsg::TranscriptHits {
            hits: crate::session_text::search(state, &query, limit),
            query,
        },
        ClientMsg::FindLostSessions { project_id } => ServerMsg::LostSessions {
            sessions: sessions.find_lost(&project_id)?,
            project_id,
        },
        ClientMsg::RecoverSession { project_id, id } => {
            eprintln!("vibed: RecoverSession {id} of {project_id} (client request)");
            let info = sessions.recover(&project_id, &id)?;
            state.publish(&info.id);
            ServerMsg::SessionCreated(state.with_cached_files(info))
        }
        ClientMsg::SwitchView { session_id, view } => {
            eprintln!("vibed: SwitchView {session_id} to {view:?} (client request)");
            state.notify.view_switched(&session_id);
            let info = sessions.switch_view(&session_id, view)?;
            state.publish(&session_id);
            ServerMsg::SessionUpdated(state.with_cached_files(info))
        }
        ClientMsg::SwitchViewNow { session_id, view } => {
            eprintln!("vibed: SwitchViewNow {session_id} to {view:?} (client request)");
            state.notify.view_switched(&session_id);
            let info = sessions.switch_view_now(&session_id, view)?;
            state.publish(&session_id);
            ServerMsg::SessionUpdated(state.with_cached_files(info))
        }
        ClientMsg::ChatSend { session_id, blocks } => {
            sessions.chat_send(&session_id, blocks)?;
            ServerMsg::Ok
        }
        ClientMsg::Interrupt { session_id } => {
            eprintln!("vibed: Interrupt {session_id} (client request)");
            sessions.interrupt(&session_id)?;
            ServerMsg::Ok
        }
        ClientMsg::ChatHistory {
            session_id,
            before,
            limit,
        } => {
            let (events, has_more) = sessions.chat_history(&session_id, before, limit)?;
            ServerMsg::ChatHistory {
                session_id,
                events,
                has_more,
            }
        }
        ClientMsg::ListAgents => crate::agents::list(state),
        ClientMsg::SaveAgent { spec } => crate::agents::save(state, spec).map_err(Fail::from)?,
        ClientMsg::DeleteAgent { name } => {
            crate::agents::delete(state, &name).map_err(Fail::from)?
        }
        ClientMsg::SetProjectsRoot { path } => {
            crate::agents::set_projects_root(state, &path).map_err(Fail::from)?
        }
        ClientMsg::SetDefaultAgent { name } => {
            crate::agents::set_default(state, &name).map_err(Fail::from)?
        }
        ClientMsg::SetProjectAgent { project_id, agent } => {
            if let Some(a) = &agent
                && !sessions.agents().contains_key(a)
            {
                return Err(Fail::new(
                    ErrorCode::InvalidRequest,
                    format!("no agent named {a:?}"),
                ));
            }
            projects.set_default_agent(&project_id, agent.as_deref())?;
            ServerMsg::Ok
        }
        ClientMsg::SetProjectShareTranscripts { project_id, share } => {
            projects.set_share_transcripts(&project_id, share)?;
            ServerMsg::Ok
        }
        ClientMsg::PermissionReply {
            session_id,
            request_id,
            allow,
        } => {
            if !state.permissions.reply(&session_id, &request_id, allow) {
                sessions.permission_reply(&session_id, &request_id, allow)?;
            }
            ServerMsg::Ok
        }
        ClientMsg::DownloadUpdate { build, offset } => {
            let (bytes, total) = state
                .updater
                .chunk(build, offset)
                .map_err(|(code, message)| Fail::new(code, message))?;
            ServerMsg::UpdateChunk {
                build,
                offset,
                bytes,
                total,
            }
        }
        ClientMsg::GetReadiness { refresh } => {
            ServerMsg::Readiness(Box::new(state.setup.readiness(refresh)))
        }
        ClientMsg::RunSetupAction { action } => match state
            .setup
            .run_action(action)
            .map_err(|(code, m)| Fail::new(code, m))?
        {
            crate::setup::ActionResult::Tool(info) => ServerMsg::ToolStarted(info),
            crate::setup::ActionResult::Readiness(r) => ServerMsg::Readiness(Box::new(r)),
            crate::setup::ActionResult::Connectors(list) => ServerMsg::Connectors(list),
        },
        ClientMsg::InstallPluginRequirement {
            plugin,
            requirement,
        } => ServerMsg::ToolStarted(
            state
                .setup
                .install_requirement(&plugin, &requirement)
                .map_err(|(code, m)| Fail::new(code, m))?,
        ),
        ClientMsg::StopTool { id } => {
            if !is_tool_id(&id) {
                return Err(Fail::new(
                    ErrorCode::NotFound,
                    format!("no setup terminal {id}"),
                ));
            }
            state.sessions.tools().stop(&id)?;
            ServerMsg::Ok
        }
        ClientMsg::SetGitIdentity { name, email } => ServerMsg::Readiness(Box::new(
            state
                .setup
                .set_git_identity(&name, &email)
                .map_err(|(code, m)| Fail::new(code, m))?,
        )),
        ClientMsg::ListConnectors => ServerMsg::Connectors(state.setup.hub().statuses()),
        ClientMsg::ConnectorLogin { provider, host } => {
            let hub = state.setup.hub();
            if hub.connector(&provider).is_none() {
                return Err(Fail::new(
                    ErrorCode::NotFound,
                    format!("unknown provider {provider:?}"),
                ));
            }
            hub.login(&provider, host.as_deref())
                .map_err(|e| Fail::new(ErrorCode::Conflict, e.to_string()))?;
            ServerMsg::Connectors(state.setup.connectors_changed())
        }
        ClientMsg::ConnectorCancelLogin { provider, host } => {
            state.setup.hub().cancel(&provider, &host);
            ServerMsg::Connectors(state.setup.connectors_changed())
        }
        ClientMsg::ConnectorLogout { provider, host } => {
            let result = state.setup.hub().logout(&provider, &host);
            let list = state.setup.connectors_changed();
            result.map_err(|e| Fail::new(ErrorCode::Internal, e.to_string()))?;
            ServerMsg::Connectors(list)
        }
        ClientMsg::UploadFile { scope, path, bytes } => {
            let root = scope_root(state, &scope)?;
            let path = match &scope {
                FileScope::Session { session_id } => {
                    // Only chat attachments, under a sanitized name.
                    let path = files::attachment_upload_path(&path)?;
                    // Before writing, so the attachment never shows as a change.
                    sessions.exclude_vibe_dir(session_id)?;
                    path
                }
                FileScope::Project { .. } => return Err(read_only_checkout()),
            };
            files::write_file(&root, &path, &bytes)?;
            ServerMsg::Ok
        }
        ClientMsg::WriteFile {
            scope,
            path,
            bytes,
            expected_sha,
        } => {
            let root = editable_root(state, &scope)?;
            files::write_file_checked(&root, &path, &bytes, expected_sha.as_deref())?;
            ServerMsg::Ok
        }
        ClientMsg::CreatePath { scope, path, dir } => {
            let root = editable_root(state, &scope)?;
            files::create_path(&root, &path, dir)?;
            ServerMsg::Ok
        }
        ClientMsg::RenamePath { scope, from, to } => {
            let root = editable_root(state, &scope)?;
            files::rename_path(&root, &from, &to)?;
            ServerMsg::Ok
        }
        ClientMsg::DeletePath { scope, path } => {
            let root = editable_root(state, &scope)?;
            files::delete_path(&root, &path)?;
            ServerMsg::Ok
        }
        ClientMsg::GetRunProfile { scope } => {
            let at = run_place(state, &scope)?;
            let mut profile = state.runs.profile(&scope, &at.worktree, at.main.as_deref());
            if scope.project_id().is_some() {
                // Cheap, and lets the GUI say "main checkout (master)".
                profile.branch = vibe_git::CliGit.current_branch(&at.worktree).ok().flatten();
            }
            ServerMsg::RunProfile(Box::new(profile))
        }
        ClientMsg::SaveRunProfile { scope } => {
            if scope.project_id().is_some() {
                // It would write into the main checkout behind the user's back.
                return Err(Fail::new(
                    ErrorCode::InvalidRequest,
                    "Save .vibe/run.toml from a session",
                ));
            }
            let at = run_place(state, &scope)?;
            // Saves what the Run view shows, main checkout's plugins included.
            ServerMsg::RunProfile(Box::new(
                state
                    .runs
                    .save_profile(&scope, &at.worktree, at.main.as_deref())
                    .map_err(|(code, m)| Fail::new(code, m))?,
            ))
        }
        ClientMsg::StartRun { scope, target } => {
            let at = run_place(state, &scope)?;
            ServerMsg::RunUpdated(
                state
                    .runs
                    .start(
                        &scope,
                        &at.project_id,
                        &at.worktree,
                        at.main.as_deref(),
                        &target,
                    )
                    .map_err(|(code, m)| Fail::new(code, m))?,
            )
        }
        ClientMsg::StopRun { scope } => ServerMsg::RunUpdated(
            state
                .runs
                .stop(&scope)
                .map_err(|(code, m)| Fail::new(code, m))?,
        ),
        ClientMsg::ListRuns => ServerMsg::Runs(state.runs.list()),
        ClientMsg::DownloadArtifact {
            run_id,
            index,
            offset,
        } => {
            let (bytes, total) = state
                .runs
                .chunk(&run_id, index, offset)
                .map_err(|(code, m)| Fail::new(code, m))?;
            ServerMsg::ArtifactChunk {
                run_id,
                index,
                offset,
                bytes,
                total,
            }
        }
        ClientMsg::GetBaseSync { project_id, fetch } => {
            ServerMsg::BaseSync(merge::base_sync(state, &project_id, fetch)?)
        }
        ClientMsg::SyncBase { project_id, op } => {
            let (ok, message, sync) = merge::sync_base(state, &project_id, op)?;
            ServerMsg::BaseSynced { ok, message, sync }
        }
        ClientMsg::ListInbox { project_id } => {
            let ideas = plans::list_inbox(state, &project_id)?;
            ServerMsg::Inbox { project_id, ideas }
        }
        ClientMsg::AddIdea {
            project_id,
            text,
            attachments,
        } => {
            let ideas = plans::add_idea(state, &project_id, &text, attachments)?;
            ServerMsg::Inbox { project_id, ideas }
        }
        ClientMsg::GetIdeaAttachment {
            project_id,
            idea_id,
            name,
        } => {
            let (bytes, is_binary) = plans::idea_attachment(state, &project_id, &idea_id, &name)?;
            ServerMsg::FileContent {
                path: name,
                bytes,
                is_binary,
            }
        }
        ClientMsg::DeleteIdea {
            project_id,
            idea_id,
        } => {
            let ideas = plans::delete_idea(state, &project_id, &idea_id)?;
            ServerMsg::Inbox { project_id, ideas }
        }
        ClientMsg::EditIdea {
            project_id,
            idea_id,
            text,
            attachments,
        } => {
            let ideas = plans::edit_idea(state, &project_id, &idea_id, &text, attachments)?;
            ServerMsg::Inbox { project_id, ideas }
        }
        ClientMsg::StartPlanThread {
            project_id,
            idea_id,
            prompt,
        } => ServerMsg::SessionCreated(plans::start_thread(state, &project_id, idea_id, prompt)?),
        ClientMsg::GetPlan { thread_id } => {
            ServerMsg::Plan(Box::new(plans::get_plan(state, &thread_id)?))
        }
        ClientMsg::SaveDraft { thread_id, draft } => {
            ServerMsg::Plan(Box::new(plans::save_draft(state, &thread_id, draft)?))
        }
        ClientMsg::DeleteDraft {
            thread_id,
            draft_id,
        } => ServerMsg::Plan(Box::new(plans::delete_draft(state, &thread_id, &draft_id)?)),
        ClientMsg::PublishDrafts {
            thread_id,
            draft_ids,
        } => ServerMsg::Plan(Box::new(plans::publish(state, &thread_id, draft_ids)?)),
        ClientMsg::DecideSpike {
            thread_id,
            spike_id,
            approve,
        } => ServerMsg::Plan(Box::new(plans::decide_spike(
            state, &thread_id, &spike_id, approve,
        )?)),
        ClientMsg::StopSpike {
            thread_id,
            spike_id,
        } => ServerMsg::Plan(Box::new(plans::stop_spike(state, &thread_id, &spike_id)?)),
        ClientMsg::CleanupSpikes { thread_id } => {
            ServerMsg::Plan(Box::new(plans::cleanup_spikes(state, &thread_id)?))
        }
        ClientMsg::StartFeedback {
            first_message,
            client_version,
            client_os,
        } => ServerMsg::SessionCreated(crate::feedback::start(
            state,
            &first_message,
            &client_version,
            &client_os,
        )?),
        ClientMsg::GetFeedback { session_id } => {
            ServerMsg::Feedback(Box::new(crate::feedback::get(state, &session_id)?))
        }
        ClientMsg::SendFeedback { session_id } => {
            ServerMsg::Feedback(Box::new(crate::feedback::send(state, &session_id)?))
        }
        ClientMsg::AttachFeedbackLogs {
            session_id,
            gui_log,
        } => ServerMsg::Feedback(Box::new(crate::feedback::attach_logs(
            state,
            &session_id,
            gui_log.as_deref(),
        )?)),
        ClientMsg::DetachFeedbackLogs { session_id } => {
            ServerMsg::Feedback(Box::new(crate::feedback::detach_logs(state, &session_id)?))
        }
        ClientMsg::ListSchedules => ServerMsg::Schedules(state.schedules.infos()),
        ClientMsg::UpsertSchedule { schedule } => {
            ServerMsg::Schedules(state.schedules.upsert(schedule)?)
        }
        ClientMsg::DeleteSchedule { id } => ServerMsg::Schedules(state.schedules.delete(&id)?),
        ClientMsg::RunScheduleNow { id, trigger } => {
            ServerMsg::ScheduleFired(Box::new(state.schedules.fire(&id, trigger)?))
        }
        ClientMsg::ListForeignSchedules => {
            let (status, entries) = state.schedules.foreign();
            ServerMsg::ForeignSchedules { status, entries }
        }
        ClientMsg::ListScheduleRuns { id } => ServerMsg::ScheduleRuns {
            runs: state.schedules.runs(&id)?,
            id,
        },
        ClientMsg::ListIssues {
            project_id,
            refresh,
        } => {
            state.projects.path_of(&project_id)?;
            ServerMsg::Issues(Box::new(crate::issues::list_issues(
                state,
                &project_id,
                refresh,
            )))
        }
        ClientMsg::ListPullRequests {
            project_id,
            refresh,
        } => ServerMsg::PullRequests {
            prs: crate::pull_requests::list(state, &project_id, refresh)?,
            project_id,
        },
        ClientMsg::StartPrSession {
            project_id,
            number,
            agent,
            chat,
            transcript,
            transcript_session,
        } => ServerMsg::Sessions(crate::pull_requests::start(
            state,
            &project_id,
            number,
            agent,
            chat,
            transcript,
            transcript_session,
        )?),
        ClientMsg::CreateGitHubRepo {
            project_id,
            name,
            private,
            description,
        } => ServerMsg::Issues(Box::new(crate::issues::create_repo(
            state,
            &project_id,
            &name,
            private,
            &description,
        )?)),
        ClientMsg::StartIssueSession {
            project_id,
            issue_number,
            mode,
            chat,
        } => ServerMsg::Sessions(plans::start_issue_sessions(
            state,
            &project_id,
            issue_number,
            mode,
            chat,
        )?),
        ClientMsg::GetUsageHistory { from_hour, to_hour } => {
            // Reads what's new first: one scan at a time (the store's lock);
            // the first one reads every transcript.
            state.usage.scan().map_err(|e| {
                Fail::new(
                    ErrorCode::Internal,
                    format!("reading the Claude transcripts: {e}"),
                )
            })?;
            ServerMsg::UsageHistory(Box::new(state.usage.query(
                from_hour,
                to_hour,
                &state.pricing,
            )))
        }
        ClientMsg::ListActions { project_id, branch } => {
            state.projects.path_of(&project_id)?;
            let list = crate::actions::list(state, &project_id, branch);
            state.notify.actions_fetched(&list);
            ServerMsg::Actions(Box::new(list))
        }
        ClientMsg::ActionJobs { project_id, run_id } => {
            state.projects.path_of(&project_id)?;
            let jobs = crate::actions::jobs(state, &project_id, run_id)
                .map_err(|e| Fail::new(ErrorCode::Io, e))?;
            ServerMsg::ActionJobs {
                project_id,
                run_id,
                jobs,
            }
        }
        ClientMsg::ActionLog { project_id, job_id } => {
            state.projects.path_of(&project_id)?;
            let text = crate::actions::log(state, &project_id, job_id)
                .map_err(|e| Fail::new(ErrorCode::Io, e))?;
            ServerMsg::ActionLog {
                project_id,
                job_id,
                text,
            }
        }
        ClientMsg::ActionControl {
            project_id,
            run_id,
            op,
        } => {
            state.projects.path_of(&project_id)?;
            crate::actions::control(state, &project_id, run_id, op)
                .map_err(|e| Fail::new(ErrorCode::Io, e))?;
            ServerMsg::Ok
        }
        ClientMsg::GetSessionPlan {
            session_id,
            refresh,
        } => {
            let s = state.sessions.get(&session_id)?;
            ServerMsg::SessionPlan(Box::new(state.session_plans.get(&(&s).into(), refresh)))
        }
        ClientMsg::SetPlanTask {
            session_id,
            issue,
            task,
            done,
        } => {
            let s = state.sessions.get(&session_id)?;
            let plan = state
                .session_plans
                .set_task(&(&s).into(), issue, &task, done)
                .map_err(|e| Fail::new(ErrorCode::InvalidRequest, e))?;
            ServerMsg::SessionPlan(Box::new(plan))
        }
        ClientMsg::AddFoundTask {
            session_id,
            issue,
            text,
            done,
        } => {
            let s = state.sessions.get(&session_id)?;
            let plan = state
                .session_plans
                .add_found(&(&s).into(), issue, &text, done)
                .map_err(|e| Fail::new(ErrorCode::InvalidRequest, e))?;
            ServerMsg::SessionPlan(Box::new(plan))
        }
        ClientMsg::SetIssueStage {
            session_id,
            issue,
            stage,
            note,
        } => {
            let s = state.sessions.get(&session_id)?;
            let plan = state
                .session_plans
                .set_stage(&(&s).into(), issue, stage, note)
                .map_err(|e| Fail::new(ErrorCode::InvalidRequest, e))?;
            ServerMsg::SessionPlan(Box::new(plan))
        }
        ClientMsg::SetSessionIssues {
            session_id,
            add,
            remove,
        } => {
            let s = state.sessions.get(&session_id)?;
            if state.session_plans.is_epic(&s.id) {
                return Err(Fail::new(
                    ErrorCode::InvalidRequest,
                    "An Epic session's issues can't change.",
                ));
            }
            // Only the numbers new to the session are checked on GitHub.
            let mut new: Vec<u64> = Vec::new();
            for n in &add {
                if !s.issues.contains(n) && !remove.contains(n) && !new.contains(n) {
                    new.push(*n);
                }
            }
            // `set_issues` refuses ended and other kinds of sessions:
            // GitHub isn't asked about those.
            if s.status != SessionStatus::Ended && s.kind == SessionKind::Code {
                state
                    .session_plans
                    .check_issues(&s.project_id, &new)
                    .map_err(|e| Fail::new(ErrorCode::InvalidRequest, e))?;
            }
            let info = state.sessions.set_issues(&session_id, &add, &remove)?;
            if info.issues != s.issues {
                eprintln!(
                    "vibed: session {session_id}'s issues are now {:?} (client request)",
                    info.issues
                );
            }
            state.publish(&session_id);
            state.session_plans.issues_changed(&(&info).into());
            ServerMsg::SessionUpdated(state.with_cached_files(info))
        }
        ClientMsg::ProposePlanIssue {
            session_id,
            kind,
            reason,
        } => {
            let s = state.sessions.get(&session_id)?;
            plan_editable(state, &s)?;
            let plan = state
                .session_plans
                .propose(&(&s).into(), kind, reason)
                .map_err(|e| Fail::new(ErrorCode::InvalidRequest, e))?;
            ServerMsg::SessionPlan(Box::new(plan))
        }
        ClientMsg::AcceptPlanProposal {
            session_id,
            id,
            edit,
        } => accept_proposal(state, &session_id, &id, edit)?,
        ClientMsg::DiscardPlanProposal { session_id, id } => {
            let s = state.sessions.get(&session_id)?;
            let plan = state
                .session_plans
                .discard(&(&s).into(), &id)
                .ok_or_else(|| Fail::new(ErrorCode::NotFound, "No such plan proposal."))?;
            ServerMsg::SessionPlan(Box::new(plan))
        }
        ClientMsg::GetClaudeSettings => crate::agents::claude_settings(state),
        ClientMsg::SaveClaudeSettings {
            skip_permissions,
            model,
        } => crate::agents::save_claude_settings(state, skip_permissions, model)
            .map_err(Fail::from)?,
        ClientMsg::ListMemory => {
            let roots = crate::memory::roots(state).map_err(Fail::from)?;
            ServerMsg::Memory(Box::new(roots.list()))
        }
        ClientMsg::ReadMemory { path } => {
            let roots = crate::memory::roots(state).map_err(Fail::from)?;
            let (text, sha) = crate::memory::read(&roots, &path).map_err(Fail::from)?;
            ServerMsg::MemoryFile { path, text, sha }
        }
        ClientMsg::WriteMemory {
            path,
            text,
            expected_sha,
        } => {
            let roots = crate::memory::roots(state).map_err(Fail::from)?;
            let sha = crate::memory::write(&roots, &path, &text, expected_sha.as_deref())
                .map_err(Fail::from)?;
            ServerMsg::MemoryFile { path, text, sha }
        }
        ClientMsg::DeleteMemory { path } => {
            let roots = crate::memory::roots(state).map_err(Fail::from)?;
            crate::memory::delete(&roots, &path).map_err(Fail::from)?;
            ServerMsg::Memory(Box::new(roots.list()))
        }
        ClientMsg::ListMcpServers { health } => {
            ServerMsg::McpServers(Box::new(crate::mcp::list(state, health)))
        }
        ClientMsg::AddMcpServer { server } => ServerMsg::McpServers(Box::new(
            crate::mcp::add(state, &server).map_err(Fail::from)?,
        )),
        ClientMsg::RemoveMcpServer { name } => ServerMsg::McpServers(Box::new(
            crate::mcp::remove(state, &name).map_err(Fail::from)?,
        )),
        ClientMsg::InstallMcpFromGitHub { url } => ServerMsg::ToolStarted(
            crate::mcp::install_from_github(state, &url).map_err(Fail::from)?,
        ),
        ClientMsg::ListClaudePlugins => {
            ServerMsg::ClaudePlugins(Box::new(crate::claude_plugins::list(state)))
        }
        ClientMsg::SetClaudePluginEnabled { id, enabled } => {
            let verb = if enabled {
                crate::claude_plugins::Verb::Enable
            } else {
                crate::claude_plugins::Verb::Disable
            };
            ServerMsg::ClaudePlugins(Box::new(
                crate::claude_plugins::change(state, &id, verb).map_err(Fail::from)?,
            ))
        }
        ClientMsg::UpdateClaudePlugin { id } => ServerMsg::ClaudePlugins(Box::new(
            crate::claude_plugins::change(state, &id, crate::claude_plugins::Verb::Update)
                .map_err(Fail::from)?,
        )),
        ClientMsg::UninstallClaudePlugin { id } => ServerMsg::ClaudePlugins(Box::new(
            crate::claude_plugins::change(state, &id, crate::claude_plugins::Verb::Uninstall)
                .map_err(Fail::from)?,
        )),
        ClientMsg::GetClaudePluginConfig { id } => ServerMsg::ClaudePluginConfig(Box::new(
            crate::claude_plugins::config(state, &id).map_err(Fail::from)?,
        )),
        ClientMsg::SaveClaudePluginConfig { id, values } => ServerMsg::ClaudePluginConfig(
            Box::new(crate::claude_plugins::save_config(state, &id, &values).map_err(Fail::from)?),
        ),
        ClientMsg::ListClaudeMarketplaces => ServerMsg::ClaudeMarketplaces(Box::new(
            crate::claude_marketplaces::list_marketplaces(state),
        )),
        ClientMsg::AddClaudeMarketplace { source } => ServerMsg::ClaudeMarketplaces(Box::new(
            crate::claude_marketplaces::change_marketplace(state, MarketVerb::Add, &source)
                .map_err(Fail::from)?,
        )),
        ClientMsg::RemoveClaudeMarketplace { name } => ServerMsg::ClaudeMarketplaces(Box::new(
            crate::claude_marketplaces::change_marketplace(state, MarketVerb::Remove, &name)
                .map_err(Fail::from)?,
        )),
        ClientMsg::UpdateClaudeMarketplace { name } => ServerMsg::ClaudeMarketplaces(Box::new(
            crate::claude_marketplaces::change_marketplace(state, MarketVerb::Update, &name)
                .map_err(Fail::from)?,
        )),
        ClientMsg::ListAvailableClaudePlugins => ServerMsg::ClaudeAvailablePlugins(Box::new(
            crate::claude_marketplaces::list_available(state),
        )),
        ClientMsg::InstallClaudePlugin { id, accept_command } => {
            use crate::claude_marketplaces::{Install, install};
            match install(state, &id, accept_command.as_deref()).map_err(Fail::from)? {
                Install::Done(list) => ServerMsg::ClaudePlugins(Box::new(list)),
                Install::NeedsConsent { command, sha256 } => ServerMsg::ClaudePluginNeedsConsent {
                    id,
                    command,
                    sha256,
                },
            }
        }
        ClientMsg::ExportClaudeProfile {
            include_secrets,
            include_instructions,
        } => ServerMsg::ClaudeProfileExported(Box::new(crate::claude_profile::export(
            state,
            include_secrets,
            include_instructions,
        ))),
        ClientMsg::PreviewClaudeProfile { profile } => ServerMsg::ClaudeProfilePreview(Box::new(
            crate::claude_profile::preview(state, &profile),
        )),
        ClientMsg::ApplyClaudeProfile {
            profile,
            secrets,
            selected,
            instructions_mode,
            accept_commands,
        } => ServerMsg::ClaudeProfileApplied(Box::new(crate::claude_profile::apply(
            state,
            &profile,
            &secrets,
            &selected,
            instructions_mode,
            &accept_commands,
        ))),
        ClientMsg::ListPlugins => ServerMsg::Plugins(Box::new(crate::plugins::list(state))),
        ClientMsg::InstallPlugin { source } => ServerMsg::Plugins(Box::new(
            crate::plugins::install(state, &source).map_err(Fail::from)?,
        )),
        ClientMsg::UpdatePlugin { name } => ServerMsg::Plugins(Box::new(
            crate::plugins::update(state, &name).map_err(Fail::from)?,
        )),
        ClientMsg::RemovePlugin { name } => ServerMsg::Plugins(Box::new(
            crate::plugins::remove(state, &name).map_err(Fail::from)?,
        )),
        ClientMsg::SetProjectPlugins {
            project_id,
            enabled,
        } => ServerMsg::Plugins(Box::new(
            crate::plugins::set_project(state, &project_id, &enabled).map_err(Fail::from)?,
        )),
        ClientMsg::ListNotifications => ServerMsg::Notifications(Box::new(state.notify.feed())),
        ClientMsg::MarkNotificationsRead { ids } => {
            ServerMsg::Notifications(Box::new(state.notify.mark_read(&ids)))
        }
        ClientMsg::GetNotifySettings => {
            ServerMsg::NotifySettings(Box::new(state.notify.settings()))
        }
        ClientMsg::SetNotifySettings(settings) => ServerMsg::NotifySettings(Box::new(
            crate::notify::save_settings(state, *settings).map_err(Fail::from)?,
        )),
        ClientMsg::SetProjectMuted { project_id, muted } => {
            let mut settings = state.notify.settings();
            settings.muted_projects.retain(|p| p != &project_id);
            if muted {
                settings.muted_projects.push(project_id);
            }
            ServerMsg::NotifySettings(Box::new(
                crate::notify::save_settings(state, settings).map_err(Fail::from)?,
            ))
        }
        ClientMsg::ReportPresence(report) => {
            ServerMsg::Presence(state.notify.report_presence(&report))
        }
        ClientMsg::SetAway { away } => ServerMsg::Presence(state.notify.set_away(away)),
        ClientMsg::SendTestNotification => {
            state.notify.send_test().map_err(|e| match e {
                crate::notify::TestError::Off => Fail::new(
                    ErrorCode::InvalidRequest,
                    "phone push is off on this host: turn it on first",
                ),
                crate::notify::TestError::Failed(why) => Fail::new(ErrorCode::Io, why),
            })?;
            ServerMsg::NotifySettings(Box::new(state.notify.settings()))
        }
        unsupported => {
            return Err(Fail::new(
                ErrorCode::NotImplemented,
                format!("not yet implemented: {}", request_name(&unsupported)),
            ));
        }
    })
}

/// `ClientMsg::ImportGithubProject` (blocking): clone into the projects
/// root, pushing `ImportProgress` to `out`, then register and open it.
fn import_github(state: &State, out: &Out, repo: &str, name: Option<String>, trust: bool) -> Reply {
    use vibe_proto::github_repo::{default_folder_name, parse_github_repo};
    let full = parse_github_repo(repo).map_err(|e| Fail::new(ErrorCode::InvalidRequest, e))?;
    let name = name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| default_folder_name(&full));
    let dest = state.projects.new_project_path(&name)?;
    crate::import_github::clone_repo(state, &full, &dest, &mut |line| {
        // Progress is best effort: never hold the clone up for a slow
        // client.
        let _ = out.0.try_send(Frame::Control(Envelope {
            channel: GLOBAL_CHANNEL,
            req_id: None,
            msg: Message::Server(ServerMsg::ImportProgress {
                repo: full.clone(),
                line: line.to_string(),
            }),
        }));
    })?;
    let p = match state.projects.register_cloned(&name) {
        Ok(p) => p,
        Err(e) => {
            // We just made this folder: don't leave it half usable.
            let _ = std::fs::remove_dir_all(&dest);
            return Err(e.into());
        }
    };
    if trust {
        trust_project(state, &p.path);
    }
    Ok(ServerMsg::ProjectOpened(state.with_storage(p)))
}

/// `ClientMsg::MoveProject` (blocking): refuse while the project has live
/// sessions, else copy it to `dest`, pushing `MoveProgress` to `out`, and
/// re-register it there (`vibe_core::project_move`).
fn move_project(state: &State, out: &Out, project_id: &str, dest: &str) -> Reply {
    let projects = &state.projects;
    // First, so no session starts between the check and the copy.
    let _moving = projects.begin_move(project_id)?;
    let old = projects.path_of(project_id)?;
    let live = state.sessions.list(Some(project_id));
    if !live.is_empty() {
        return Err(Fail::new(ErrorCode::Conflict, live_sessions_text(&live)));
    }
    let id = project_id.to_string();
    let moved = vibe_core::project_move::move_project(
        projects,
        project_id,
        std::path::Path::new(dest),
        &mut |copied, total| {
            // Best effort: never hold the copy up for a slow client.
            let _ = out.0.try_send(Frame::Control(Envelope {
                channel: GLOBAL_CHANNEL,
                req_id: None,
                msg: Message::Server(ServerMsg::MoveProgress {
                    project_id: id.clone(),
                    copied,
                    total,
                }),
            }));
        },
    )?;
    state
        .sessions
        .carry_trust(&old, std::path::Path::new(&moved.project.path));
    let mut project = moved.project;
    project.active_sessions = state.sessions.active_count(&project.id);
    Ok(ServerMsg::ProjectMoved(Box::new(vibe_proto::ProjectMove {
        project,
        old_path: moved.old_path.to_string_lossy().into_owned(),
        old_bytes: moved.old_bytes,
    })))
}

/// Why a project with live sessions can't move: which ones to end first.
fn live_sessions_text(live: &[vibe_proto::SessionInfo]) -> String {
    let names: Vec<String> = live
        .iter()
        .map(
            |s| match s.title.as_deref().filter(|t| !t.trim().is_empty()) {
                Some(t) => format!("\u{201c}{t}\u{201d} ({})", s.branch),
                None => s.branch.clone(),
            },
        )
        .collect();
    let n = names.len();
    format!(
        "The project has {n} live session{}: end {} first, then move it. {}",
        if n == 1 { "" } else { "s" },
        if n == 1 { "it" } else { "them" },
        names.join(", ")
    )
}

/// Mark a project trusted for Claude Code (see
/// `vibe_core::claude_trust`). Not fatal: the project is there either way,
/// Claude just asks about trust on the first session.
fn trust_project(state: &State, path: &str) {
    if let Err(e) = state.sessions.trust_project(std::path::Path::new(path)) {
        eprintln!("vibed: could not mark {path} trusted for Claude Code: {e}");
    }
}

fn scope_root(state: &State, scope: &FileScope) -> Result<std::path::PathBuf, Fail> {
    Ok(match scope {
        FileScope::Project { project_id } => state.projects.path_of(project_id)?,
        FileScope::Session { session_id } => state.sessions.get(session_id)?.worktree_path.into(),
    })
}

/// Where a run scope's run happens.
struct RunAt {
    project_id: String,
    /// The session's worktree, or the project's main checkout.
    worktree: std::path::PathBuf,
    /// The project's main checkout, whose `.vibe/plugins.toml` applies
    /// when the worktree has none; `None` when `worktree` is it.
    main: Option<std::path::PathBuf>,
}

/// Resolve a run scope. A project runs its main checkout as it sits on
/// disk (no git operations).
fn run_place(state: &State, scope: &RunScope) -> Result<RunAt, Fail> {
    Ok(match scope {
        RunScope::Session { session_id } => {
            let info = state.sessions.get(session_id)?;
            RunAt {
                main: state.sessions.project_path(session_id).ok(),
                project_id: info.project_id,
                worktree: info.worktree_path.into(),
            }
        }
        RunScope::Project { project_id } => RunAt {
            worktree: state.projects.path_of(project_id)?,
            project_id: project_id.clone(),
            main: None,
        },
    })
}

/// The root of a scope that file edits may change: a session's worktree.
/// The project's main checkout is read-only, so work always happens on a
/// session branch.
fn editable_root(state: &State, scope: &FileScope) -> Result<std::path::PathBuf, Fail> {
    match scope {
        FileScope::Project { .. } => Err(read_only_checkout()),
        FileScope::Session { .. } => scope_root(state, scope),
    }
}

fn read_only_checkout() -> Fail {
    Fail::new(
        ErrorCode::InvalidRequest,
        "the project's main checkout is read-only: edit files in a session",
    )
}

fn request_name(msg: &ClientMsg) -> &'static str {
    match msg {
        ClientMsg::PermissionReply { .. } => "PermissionReply",
        _ => "request",
    }
}

/// Forward a session's output on `channel`: the attachment's replay, then
/// live chunks. On lag, re-attach from the last offset sent; if those bytes
/// were already evicted, send an unsolicited `Attached` (req_id `None`) with
/// a snapshot so the client can reset the terminal. Ends when the session's
/// stream closes (agent exited) or the connection goes away.
async fn pump(state: Arc<State>, out: Out, session_id: String, channel: u32, mut att: Attachment) {
    let mut next = att.replay_from;
    loop {
        let replay = std::mem::take(&mut att.replay);
        let mut at = 0;
        while at < replay.len() {
            let end = (at + PTY_CHUNK).min(replay.len());
            if !send_pty(&out, channel, next, replay.slice(at..end)).await {
                return;
            }
            next += (end - at) as u64;
            at = end;
        }

        loop {
            match att.rx.recv().await {
                Ok((offset, bytes)) => {
                    let end = offset + bytes.len() as u64;
                    if end <= next {
                        continue; // already sent
                    }
                    let (offset, bytes) = if offset < next {
                        (next, bytes.slice((next - offset) as usize..))
                    } else {
                        (offset, bytes)
                    };
                    if !send_pty(&out, channel, offset, bytes).await {
                        return;
                    }
                    next = end;
                }
                Err(broadcast::error::RecvError::Lagged(_)) => break,
                Err(broadcast::error::RecvError::Closed) => {
                    // The agent exited and all its output was sent.
                    pump_ended(&state, &out, &session_id, channel).await;
                    return;
                }
            }
        }

        // Lagged: pick up again from `next` without gaps where possible.
        let st = Arc::clone(&state);
        let sid = session_id.clone();
        att = match blocking(move || Ok(st.sessions.attach(&sid, Some(next))?)).await {
            Ok(a) => a,
            Err(_) => {
                pump_ended(&state, &out, &session_id, channel).await;
                return;
            }
        };
        if att.replay_from != next || att.snapshot.is_some() {
            next = att.replay_from;
            let reset = ServerMsg::Attached {
                session_id: session_id.clone(),
                channel,
                replay_from: att.replay_from,
                snapshot: att.snapshot.take(),
            };
            if !out.control(None, reset).await {
                return;
            }
        }
    }
}

/// Tell the client its stream on `channel` ended: the session's current
/// `SessionUpdated`, or an `Error` on that channel if the session is gone.
async fn pump_ended(state: &Arc<State>, out: &Out, session_id: &str, channel: u32) {
    let st = Arc::clone(state);
    let sid = session_id.to_string();
    if is_run_id(session_id) {
        // Runs report their phase through `RunUpdated` pushes once the exit
        // is settled; a reply here would race them.
        return;
    }
    if is_tool_id(session_id) {
        let msg = match blocking(move || {
            let deadline = std::time::Instant::now() + EXIT_STATUS_GRACE;
            loop {
                let info = st.sessions.tools().get(&sid).ok_or_else(|| {
                    Fail::new(
                        ErrorCode::NotFound,
                        format!("setup terminal {sid} not found"),
                    )
                })?;
                if !crate::server::is_live(&info.status) || std::time::Instant::now() >= deadline {
                    return Ok(info);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
        .await
        {
            Ok(info) => ServerMsg::ToolUpdated(info),
            Err(f) => ServerMsg::Error {
                code: f.code,
                message: format!("stream for {session_id} ended: {}", f.message),
            },
        };
        out.send(Frame::Control(Envelope {
            channel,
            req_id: None,
            msg: Message::Server(msg),
        }))
        .await;
        return;
    }
    // vibe-core closes the output stream just before it records the exit
    // status, so give the status a moment to settle.
    let got = blocking(move || {
        let deadline = std::time::Instant::now() + EXIT_STATUS_GRACE;
        loop {
            let info = st.sessions.get(&sid)?;
            if !crate::server::is_live(&info.status) || std::time::Instant::now() >= deadline {
                return Ok(info);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })
    .await;
    let msg = match got {
        Ok(info) => ServerMsg::SessionUpdated(state.with_cached_files(info)),
        Err(f) => ServerMsg::Error {
            code: f.code,
            message: format!("stream for session {session_id} ended: {}", f.message),
        },
    };
    out.send(Frame::Control(Envelope {
        channel,
        req_id: None,
        msg: Message::Server(msg),
    }))
    .await;
}

/// All sessions with cached changed files, as for `ListSessions`.
async fn session_list(state: Arc<State>) -> Option<Vec<SessionInfo>> {
    let st = Arc::clone(&state);
    let list = blocking(move || Ok(st.sessions.list(None))).await.ok()?;
    Some(
        list.into_iter()
            .map(|s| state.with_cached_files(s))
            .collect(),
    )
}

/// Something to apply to a session's PTY, in order.
#[derive(Debug)]
enum Input {
    Bytes(Bytes),
    Resize { cols: u16, rows: u16 },
}

impl Input {
    /// What this request counts against [`INPUT_BACKLOG_BYTES`].
    fn cost(&self) -> usize {
        match self {
            Input::Bytes(b) => b.len().max(INPUT_MIN_COST),
            Input::Resize { .. } => INPUT_MIN_COST,
        }
    }
}

struct InputQueue {
    tx: mpsc::UnboundedSender<Input>,
    /// Cost of the requests queued and not yet written.
    backlog: Arc<AtomicUsize>,
    thread: std::thread::JoinHandle<()>,
}

/// Apply queued input to the session one item at a time, on a dedicated
/// thread. A write may block while the agent isn't reading, which only
/// backs up this queue. It runs on its own thread rather than tokio's
/// blocking pool because such a write can block indefinitely (see the
/// module docs), and a stuck pool thread would keep the runtime from
/// shutting down.
fn input_loop(
    state: Arc<State>,
    out: Out,
    session_id: String,
    mut rx: mpsc::UnboundedReceiver<Input>,
    backlog: Arc<AtomicUsize>,
) {
    while let Some(input) = rx.blocking_recv() {
        let cost = input.cost();
        let result = match input {
            Input::Bytes(b) => state.sessions.write_input(&session_id, &b),
            Input::Resize { cols, rows } => state.sessions.resize(&session_id, cols, rows),
        };
        backlog.fetch_sub(cost, Ordering::AcqRel);
        if let Err(e) = result {
            let frame = Frame::Control(Envelope {
                channel: GLOBAL_CHANNEL,
                req_id: None,
                msg: Message::Server(ServerMsg::Error {
                    code: error_code(&e),
                    message: format!("input to session {session_id} failed: {e}"),
                }),
            });
            if out.0.blocking_send(frame).is_err() {
                return;
            }
        }
    }
}

async fn send_pty(out: &Out, channel: u32, offset: u64, bytes: Bytes) -> bool {
    out.send(Frame::PtyData {
        channel,
        offset,
        bytes,
    })
    .await
}

/// Relay `SessionUpdated` / `AgentEvent` pushes. If this connection fell
/// behind and some were dropped, push a full `Sessions` list instead so the
/// client resyncs (dropped agent events are gone; they are advisory).
async fn forward_updates<F, Fut>(mut rx: broadcast::Receiver<Push>, out: Out, resync: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<Vec<SessionInfo>>>,
{
    loop {
        let msg = match rx.recv().await {
            Ok(Push::Session(info)) => ServerMsg::SessionUpdated(info),
            Ok(Push::Event { session_id, event }) => ServerMsg::AgentEvent { session_id, event },
            Ok(Push::Chat {
                session_id,
                seq,
                event,
            }) => ServerMsg::ChatEvent {
                session_id,
                seq,
                event,
            },
            Ok(Push::Readiness(r)) => ServerMsg::Readiness(r),
            Ok(Push::Connectors(list)) => ServerMsg::Connectors(list),
            Ok(Push::Tool(info)) => ServerMsg::ToolUpdated(info),
            Ok(Push::Run(info)) => ServerMsg::RunUpdated(info),
            Ok(Push::Inbox { project_id, ideas }) => ServerMsg::Inbox { project_id, ideas },
            Ok(Push::Plan(plan)) => ServerMsg::PlanUpdated(plan),
            Ok(Push::Issues(list)) => ServerMsg::Issues(list),
            Ok(Push::SessionPlan(plan)) => ServerMsg::SessionPlanChanged(plan),
            Ok(Push::Plugins(list)) => ServerMsg::PluginsChanged(list),
            Ok(Push::Feedback(report)) => ServerMsg::FeedbackUpdated(report),
            Ok(Push::Schedules(list)) => ServerMsg::Schedules(list),
            Ok(Push::ScheduleRunStarted(run)) => ServerMsg::ScheduleRunStarted(run),
            Ok(Push::ScheduleRunFinished(run)) => ServerMsg::ScheduleRunFinished(run),
            Ok(Push::Notification(n)) => ServerMsg::NotificationPosted(n),
            Ok(Push::ProjectStorage {
                project_id,
                storage,
            }) => ServerMsg::ProjectStorage {
                project_id,
                storage,
            },
            Err(broadcast::error::RecvError::Lagged(_)) => match resync().await {
                Some(list) => ServerMsg::Sessions(list),
                None => continue,
            },
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if !out.control(None, msg).await {
            return;
        }
    }
}

/// Push `UpdateInfo` to this client whenever the update state changes
/// (once it said which build it runs, in `CheckUpdate`); unchanged infos
/// aren't re-sent.
async fn forward_update_info(
    updater: Arc<crate::updates::Updater>,
    client: UpdateClient,
    out: Out,
) {
    let mut rx = updater.subscribe();
    let mut last = None;
    while rx.changed().await.is_ok() {
        let who = client.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(who) = who else {
            continue;
        };
        let u = Arc::clone(&updater);
        let Ok(info) = tokio::task::spawn_blocking(move || u.info_for(&who)).await else {
            continue;
        };
        if last.as_ref() == Some(&info) {
            continue;
        }
        last = Some(info.clone());
        if !out
            .control(None, ServerMsg::UpdateInfo(Box::new(info)))
            .await
        {
            return;
        }
    }
}

/// Push `UsageLimits` now and whenever they change. A client that falls
/// behind only gets the latest value.
async fn forward_limits(limits: Arc<crate::limits::Limits>, out: Out) {
    let mut rx = limits.subscribe();
    loop {
        let v = rx.borrow_and_update().clone();
        if !out.control(None, ServerMsg::UsageLimits(v)).await {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Push each `RunProcesses` sample while `watch` lives (dropping it, with
/// the task, lets the sampler stop when nobody else watches the run).
async fn forward_run(mut watch: crate::sysstats::RunWatch, out: Out) {
    loop {
        let sample = watch.rx.borrow_and_update().clone();
        if let Some(s) = sample
            && !out
                .control(None, ServerMsg::RunProcesses(Box::new((*s).clone())))
                .await
        {
            return;
        }
        if watch.rx.changed().await.is_err() {
            return;
        }
    }
}

/// Push each `SystemStats` sample while `watch` lives (dropping it, with
/// the task, lets the sampler stop when nobody else watches).
async fn forward_system(mut watch: crate::sysstats::Watch, out: Out) {
    loop {
        let sample = watch.rx.borrow_and_update().clone();
        if let Some(s) = sample
            && !out
                .control(None, ServerMsg::SystemStats(Box::new((*s).clone())))
                .await
        {
            return;
        }
        if watch.rx.changed().await.is_err() {
            return;
        }
    }
}

async fn write_loop(
    mut sink: FramedWrite<WriteHalf<Stream>, FrameCodec>,
    mut rx: mpsc::Receiver<Frame>,
) {
    while let Some(frame) = rx.recv().await {
        if !feed(&mut sink, frame).await {
            return;
        }
        // Batch whatever else is queued into one flush.
        while let Ok(frame) = rx.try_recv() {
            if !feed(&mut sink, frame).await {
                return;
            }
        }
        if sink.flush().await.is_err() {
            return;
        }
    }
}

/// Queue one frame; false if the socket is broken. A frame that can't be
/// encoded (too large) is dropped with a log line; the stream stays intact
/// because the codec checks sizes before writing anything.
async fn feed(sink: &mut FramedWrite<WriteHalf<Stream>, FrameCodec>, frame: Frame) -> bool {
    match sink.feed(frame).await {
        Ok(()) => true,
        Err(ProtoError::Io(_)) => false,
        Err(e) => {
            eprintln!("vibed: dropping unencodable frame: {e}");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{SessionKind, SessionStatus, ViewMode};

    fn info(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            project_id: "p".into(),
            title: None,
            branch: "b".into(),
            worktree_path: "/w".into(),
            agent: "a".into(),
            status: SessionStatus::Idle,
            view: ViewMode::Console,
            files: vec![],
            created_at: 0,
            editing: vec![],
            pending_view: None,
            kind: SessionKind::Code,
            issues: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn server_msg(f: Frame) -> ServerMsg {
        match f {
            Frame::Control(Envelope {
                req_id: None,
                msg: Message::Server(m),
                ..
            }) => m,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn lagging_update_forwarder_pushes_a_full_session_list() {
        let (tx, rx) = broadcast::channel(1);
        tx.send(Push::Session(info("old1"))).unwrap();
        tx.send(Push::Session(info("old2"))).unwrap(); // evicts old1: the receiver lags
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let task = tokio::spawn(forward_updates(rx, Out(out_tx), || async {
            Some(vec![info("all")])
        }));
        assert_eq!(
            server_msg(out_rx.recv().await.unwrap()),
            ServerMsg::Sessions(vec![info("all")])
        );
        assert_eq!(
            server_msg(out_rx.recv().await.unwrap()),
            ServerMsg::SessionUpdated(info("old2"))
        );
        drop(tx);
        task.await.unwrap();
    }
}
