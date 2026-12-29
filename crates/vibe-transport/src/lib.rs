//! Client side of the `vibed` wire protocol.
//!
//! A [`Client`] speaks [`vibe_proto`] frames over any byte stream:
//! - [`Client::connect_local`]: the daemon's local endpoint (a unix socket,
//!   or a named pipe on Windows; see `vibe-ipc`).
//!   Resolve its path with `vibe_config::prepare_socket_path(state_dir)` (normally
//!   `~/.vibe/vibed.sock`, but a short fallback path when that would be too
//!   long for a unix socket); don't build it by hand;
//! - [`Client::connect_command`]: the stdio of a child process, e.g.
//!   `vibed attach` locally or `ssh host ~/.vibe/bin/vibed attach` remotely.
//!
//! After connecting, call [`Client::handshake`], then [`Client::request`] for
//! request/response traffic. Everything the daemon sends that is not a
//! response (PTY output, `SessionUpdated`, ...) arrives on the receiver from
//! [`Client::events`].
//!
//! `Client` is a cheap handle (`Arc` inside); clone it freely. The connection
//! (and a spawned child process) is torn down when the last clone is dropped.
//!
//! # Runtime
//!
//! Every constructor spawns the connection's reader and writer onto the
//! *current* tokio runtime, so call them from inside one. From a non-tokio
//! thread (e.g. a GPUI app), enter a runtime first:
//!
//! ```ignore
//! let rt = tokio::runtime::Runtime::new()?;
//! let client = rt.block_on(Client::connect_local(path))?;
//! // or: let _guard = rt.handle().enter(); let client = Client::new(stream);
//! ```
//!
//! The runtime must keep running (keep `rt` alive) for the client to work.
//! [`Client::request`] futures can be awaited from any executor once built.
//!
//! # Events
//!
//! **The caller MUST continuously drain [`Client::events`] from a dedicated
//! task.** There is one reader per connection: once [`EVENT_CAPACITY`]
//! (1024) PTY events are buffered and unread, it stops reading the socket,
//! so the replies to [`Client::request`] (including `handshake`) stall
//! behind them until the buffer drains. A client that only sends requests
//! and never reads events will hang as soon as an attached session prints
//! enough output.
//!
//! Take the [`Events`] receiver once, right after connecting, and drain it
//! in its own task, forwarding what the UI needs to the UI thread (e.g.
//! through a channel the UI polls, or by notifying its executor). Don't
//! process PTY bytes on the reader's thread, and never block the drain loop
//! or await a `request` from inside it.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::{Child, ChildStderr, Command};

/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::codec::{FramedRead, FramedWrite};
use vibe_proto::{
    ClientMsg, Envelope, ErrorCode, Frame, FrameCodec, GLOBAL_CHANNEL, Message, PROTOCOL_VERSION,
    ServerMsg,
};

pub mod update;
pub use update::{DownloadError, download_artifact, download_update};

/// PTY events buffered for [`Client::events`] before the reader applies
/// backpressure (it stops reading the stream until the buffer drains).
/// Control events (`Server`, `Disconnected`) are not limited.
pub const EVENT_CAPACITY: usize = 1024;

/// Outbound frames queued before [`Client::request`] waits.
const OUTBOUND_CAPACITY: usize = 256;

/// Something the daemon sent that is not the response to a request.
// `ServerMsg` is large (a `SessionInfo`); events are moved, not stored in
// bulk, so boxing it would only add an allocation per message.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// PTY output for the session attached on `channel`. `offset` is the
    /// session-stream offset of `bytes[0]`; remember `offset + bytes.len()`
    /// to resume with `Attach { since_offset }` after a reconnect.
    Pty {
        channel: u32,
        offset: u64,
        bytes: Bytes,
    },
    /// An unsolicited message such as `SessionUpdated`, or an `Attached`
    /// re-sent by the daemon when it had to reset a lagging stream.
    Server(ServerMsg),
    /// The connection closed. No further events follow.
    Disconnected,
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    /// The daemon answered with `ServerMsg::Error`.
    #[error("daemon error ({code:?}): {message}")]
    Server { code: ErrorCode, message: String },
    #[error("disconnected from the daemon")]
    Disconnected,
    /// A response of the wrong kind (e.g. no `Welcome` to `Hello`).
    #[error("unexpected response from the daemon: {0:?}")]
    Unexpected(Box<ServerMsg>),
}

impl TransportError {
    /// The daemon's error code, if this is a [`TransportError::Server`].
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            TransportError::Server { code, .. } => Some(*code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, TransportError>;

/// A connection to `vibed`. See the crate docs.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    shared: Arc<Shared>,
    out: mpsc::Sender<Frame>,
    events: Mutex<Option<Events>>,
    tasks: Vec<JoinHandle<()>>,
    /// Spawned with `kill_on_drop`, so dropping the last client kills it.
    _child: Option<Child>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// State shared with the reader/writer tasks.
struct Shared {
    pending: Mutex<HashMap<u64, oneshot::Sender<ServerMsg>>>,
    next_id: AtomicU64,
    /// Set (under the `pending` lock) once the connection is gone, so a new
    /// request can't register after the pending map was drained.
    closed: AtomicBool,
}

impl Shared {
    fn pending(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<ServerMsg>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mark the connection closed and fail every outstanding request.
    fn close(&self) {
        let mut pending = self.pending();
        self.closed.store(true, Ordering::SeqCst);
        pending.clear(); // dropping the senders wakes waiters with an error
    }
}

/// Removes a request's pending entry if its future is dropped early.
struct PendingGuard<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.shared.pending().remove(&self.id);
    }
}

impl Client {
    /// Connect to a daemon's local endpoint (unix socket or named pipe).
    /// Get `path` from `vibe_config::prepare_socket_path(state_dir)` (the
    /// daemon resolves its endpoint the same way). Drain
    /// [`events`](Self::events) continuously.
    pub async fn connect_local(path: impl AsRef<Path>) -> io::Result<Self> {
        let stream = vibe_ipc::Stream::connect(path.as_ref()).await?;
        Ok(Self::new(stream))
    }

    /// [`connect_local`](Self::connect_local), under its unix-era name.
    #[cfg(unix)]
    pub async fn connect_unix(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::connect_local(path).await
    }

    /// Spawn `cmd` and speak the protocol over its stdin/stdout (stderr is
    /// left as configured on `cmd`). The child is killed when the last
    /// clone of the client is dropped.
    pub async fn connect_command(cmd: Command) -> io::Result<Self> {
        Ok(Self::connect_command_with_stderr(cmd).await?.0)
    }

    /// [`connect_command`](Self::connect_command), also handing back the
    /// child's stderr when `cmd` pipes it (`Stdio::piped()`), so the caller
    /// can read why a bridge died. Read it continuously, or the child may
    /// block once the pipe fills.
    pub async fn connect_command_with_stderr(
        mut cmd: Command,
    ) -> io::Result<(Self, Option<ChildStderr>)> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        // A GUI process spawning a console program (ssh) would flash a
        // console window; CREATE_NO_WINDOW gives it a hidden one.
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take();
        Ok((Self::build(stdout, stdin, Some(child)), stderr))
    }

    /// Wrap an already-connected bidirectional stream. Must be called
    /// inside a tokio runtime.
    pub fn new<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (r, w) = tokio::io::split(stream);
        Self::build(r, w, None)
    }

    /// Wrap separate read and write halves (e.g. a child's stdout/stdin).
    /// Must be called inside a tokio runtime.
    pub fn from_parts<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::build(reader, writer, None)
    }

    fn build<R, W>(reader: R, writer: W, child: Option<Child>) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        });
        let (out_tx, out_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (pty_tx, pty_rx) = mpsc::channel(EVENT_CAPACITY);
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_loop(
            FramedWrite::new(writer, FrameCodec::new()),
            out_rx,
            Arc::clone(&shared),
        ));
        let reader = tokio::spawn(read_loop(
            FramedRead::new(reader, FrameCodec::new()),
            EventSink {
                pty: pty_tx,
                control: ctl_tx,
            },
            Arc::clone(&shared),
        ));
        Self {
            inner: Arc::new(Inner {
                shared,
                out: out_tx,
                events: Mutex::new(Some(Events {
                    pty: pty_rx,
                    control: ctl_rx,
                    disconnected: false,
                    done: false,
                })),
                tasks: vec![reader, writer],
                _child: child,
            }),
        }
    }

    /// Take the event receiver. Returns `None` after the first call.
    ///
    /// The caller MUST drain it continuously from a dedicated task: once
    /// [`EVENT_CAPACITY`] PTY events are buffered the reader pauses, and
    /// responses to [`request`](Self::request) stall until the buffer
    /// drains. See the crate docs.
    pub fn events(&self) -> Option<Events> {
        self.inner
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// False once the connection has closed.
    pub fn is_connected(&self) -> bool {
        !self.inner.shared.closed.load(Ordering::SeqCst)
    }

    /// Send `Hello` with our protocol version and return the daemon's `Welcome`.
    pub async fn handshake(&self) -> Result<ServerMsg> {
        let reply = self
            .request(ClientMsg::Hello {
                version: PROTOCOL_VERSION,
                token: None,
            })
            .await?;
        match reply {
            ServerMsg::Welcome { .. } => Ok(reply),
            other => Err(TransportError::Unexpected(Box::new(other))),
        }
    }

    /// Send a request and wait for its response. A `ServerMsg::Error` reply
    /// is returned as [`TransportError::Server`]; every other reply is `Ok`.
    ///
    /// Stalls while the [`events`](Self::events) buffer is full, so keep it
    /// drained (see the crate docs).
    pub async fn request(&self, msg: ClientMsg) -> Result<ServerMsg> {
        let shared = &*self.inner.shared;
        let (tx, rx) = oneshot::channel();
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut pending = shared.pending();
            if shared.closed.load(Ordering::SeqCst) {
                return Err(TransportError::Disconnected);
            }
            pending.insert(id, tx);
        }
        let _guard = PendingGuard { shared, id };
        let frame = Frame::Control(Envelope {
            channel: GLOBAL_CHANNEL,
            req_id: Some(id),
            msg: Message::Client(msg),
        });
        self.inner
            .out
            .send(frame)
            .await
            .map_err(|_| TransportError::Disconnected)?;
        match rx.await {
            Ok(ServerMsg::Error { code, message }) => Err(TransportError::Server { code, message }),
            Ok(reply) => Ok(reply),
            Err(_) => Err(TransportError::Disconnected),
        }
    }
}

async fn write_loop<W>(
    mut sink: FramedWrite<W, FrameCodec>,
    mut rx: mpsc::Receiver<Frame>,
    shared: Arc<Shared>,
) where
    W: AsyncWrite + Unpin,
{
    'outer: while let Some(frame) = rx.recv().await {
        if sink.feed(frame).await.is_err() {
            break;
        }
        // Batch whatever else is queued into one flush.
        while let Ok(frame) = rx.try_recv() {
            if sink.feed(frame).await.is_err() {
                break 'outer;
            }
        }
        if sink.flush().await.is_err() {
            break;
        }
    }
    shared.close();
}

async fn read_loop<R>(mut stream: FramedRead<R, FrameCodec>, events: EventSink, shared: Arc<Shared>)
where
    R: AsyncRead + Unpin,
{
    while let Some(Ok(frame)) = stream.next().await {
        let event = match frame {
            Frame::PtyData {
                channel,
                offset,
                bytes,
            } => ClientEvent::Pty {
                channel,
                offset,
                bytes,
            },
            Frame::Control(Envelope {
                req_id,
                msg: Message::Server(msg),
                ..
            }) => {
                let waiter = req_id.and_then(|id| shared.pending().remove(&id));
                match waiter {
                    Some(tx) => {
                        let _ = tx.send(msg);
                        continue;
                    }
                    // Unsolicited, or a response nobody waits for any more.
                    None if req_id.is_none() => ClientEvent::Server(msg),
                    None => continue,
                }
            }
            // A daemon never sends client messages; ignore them.
            Frame::Control(_) => continue,
            Frame::Undecodable { req_id, .. } => {
                if let Some(tx) = req_id.and_then(|id| shared.pending().remove(&id)) {
                    let _ = tx.send(ServerMsg::Error {
                        code: ErrorCode::InvalidRequest,
                        message: "undecodable response from the daemon".into(),
                    });
                }
                continue;
            }
        };
        // A dropped receiver just means nobody listens for events.
        match event {
            ClientEvent::Pty { .. } => {
                let _ = events.pty.send(event).await;
            }
            _ => {
                let _ = events.control.send(event);
            }
        }
    }
    shared.close();
    // Unbounded: never blocks, even if nobody drains events. Dropping
    // `events` afterwards closes the PTY channel, so `Events` knows when
    // the last PTY bytes were delivered.
    let _ = events.control.send(ClientEvent::Disconnected);
}

/// Reader-side halves of [`Events`].
struct EventSink {
    pty: mpsc::Sender<ClientEvent>,
    control: mpsc::UnboundedSender<ClientEvent>,
}

/// Receiver for [`ClientEvent`]s, from [`Client::events`].
///
/// Control events (unsolicited `ServerMsg`s) travel on their own unbounded
/// path and are returned before any buffered PTY bytes, so a backlog of
/// terminal output never delays e.g. `SessionUpdated`. Consequently a
/// control event can overtake PTY bytes that arrived before it; use the PTY
/// offsets (and the `replay_from` of an unsolicited `Attached`) to order
/// terminal data, and drop bytes whose offset isn't the one you expect.
/// [`ClientEvent::Disconnected`] is always last: it is returned only after
/// every buffered PTY event, and `recv` returns `None` after it.
pub struct Events {
    pty: mpsc::Receiver<ClientEvent>,
    control: mpsc::UnboundedReceiver<ClientEvent>,
    disconnected: bool,
    done: bool,
}

impl Events {
    /// Next event, or `None` once [`ClientEvent::Disconnected`] was returned.
    pub async fn recv(&mut self) -> Option<ClientEvent> {
        if self.done {
            return None;
        }
        loop {
            if self.disconnected {
                // Deliver the remaining PTY bytes, then the disconnect.
                return match self.pty.recv().await {
                    Some(e) => Some(e),
                    None => {
                        self.done = true;
                        Some(ClientEvent::Disconnected)
                    }
                };
            }
            tokio::select! {
                biased;
                ctl = self.control.recv() => match ctl {
                    Some(ClientEvent::Disconnected) | None => self.disconnected = true,
                    Some(e) => return Some(e),
                },
                Some(e) = self.pty.recv() => return Some(e),
            }
        }
    }

    /// Non-blocking [`recv`](Self::recv): `None` if nothing is ready now.
    pub fn try_recv(&mut self) -> Option<ClientEvent> {
        if self.done {
            return None;
        }
        if !self.disconnected {
            match self.control.try_recv() {
                Ok(ClientEvent::Disconnected) | Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.disconnected = true
                }
                Ok(e) => return Some(e),
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        match self.pty.try_recv() {
            Ok(e) => Some(e),
            Err(mpsc::error::TryRecvError::Disconnected) if self.disconnected => {
                self.done = true;
                Some(ClientEvent::Disconnected)
            }
            Err(_) => None,
        }
    }
}
