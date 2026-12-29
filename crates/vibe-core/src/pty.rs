//! Per-session PTY runtime: one agent process at a time, its output ring,
//! a headless terminal for snapshots and a live broadcast of output.
//!
//! Threads per running process:
//! - **reader**: PTY master -> (ring, headless `Term`, broadcast), all under
//!   the `out` lock, so [`Runtime::attach`] (which reads the ring and
//!   subscribes under the same lock) never loses or duplicates a byte. On
//!   unix it `poll`s the master together with a wake pipe, so it also stops
//!   when a background grandchild keeps the PTY open after the agent
//!   exited; on Windows (ConPTY) it stops when the waiter closes the pseudo
//!   console.
//! - **waiter**: notices the exit (without reaping), forgets the pid, reaps,
//!   lets the reader drain, wakes it, closes the broadcast and records
//!   `Exited { code }`. On Windows it closes the pseudo console right after
//!   the exit, which flushes the last output and ends the reader. With
//!   [`SpawnSpec::hold_while_tree`] it first records the root's exit code
//!   ([`Runtime::root_exit`]) and keeps everything open (reader, writer,
//!   pseudo console) until the process tree is empty, so what the root
//!   left running keeps its output and input; `Exited` then carries the
//!   root's code.
//! - **replies**: writes the headless terminal's answers to terminal queries
//!   (cursor position, device attributes, colors, size) back to the agent.
//!   The daemon always answers; clients never forward their own replies.
//!
//! Lock order when nested: `proc` before `out` before a reply queue.
//!
//! Platform parts live in `pty/unix.rs` and `pty/windows.rs`; stopping goes
//! through the agent's process tree ([`crate::proctree`]).

use std::ffi::OsStr;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Config as TermConfig;
use alacritty_terminal::vte::ansi::{NamedColor, Processor, Rgb};
use bytes::Bytes;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::broadcast;
use vibe_proto::SessionStatus;

use crate::error::{CoreError, Result};
use crate::proctree::{self, Signal, Tree};
use crate::ring::Ring;
use crate::snapshot::{TermDims, snapshot};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

/// A live output chunk: absolute offset of its first byte, and the bytes.
pub type Chunk = (u64, Bytes);

/// Live chunks buffered per subscriber before it lags.
pub const BROADCAST_CAPACITY: usize = 1024;

/// How long the waiter lets the reader drain after the child exits.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How long `stop` waits after SIGHUP (Windows: closing the console)
/// before SIGKILL (terminating the job), and after that.
const STOP_GRACE: Duration = Duration::from_secs(3);

const READ_BUF: usize = 64 * 1024;
/// Pending terminal-query answers per process before new ones are dropped.
const REPLY_QUEUE: usize = 64;
/// How often `stop` re-checks whether process groups are gone.
const GROUP_POLL: Duration = Duration::from_millis(20);
/// How often a held terminal's waiter checks whether its tree emptied.
const TREE_POLL: Duration = Duration::from_millis(100);

/// Cell size in pixels assumed when answering text-area size queries.
const CELL_WIDTH_PX: u16 = 8;
const CELL_HEIGHT_PX: u16 = 16;
/// Dark-theme colors reported for OSC 10/11/12 queries.
const DEFAULT_FG: Rgb = Rgb {
    r: 0xd4,
    g: 0xd4,
    b: 0xd4,
};
const DEFAULT_BG: Rgb = Rgb {
    r: 0x1e,
    g: 0x1e,
    b: 0x1e,
};
const DEFAULT_CURSOR: Rgb = DEFAULT_FG;

/// What a client gets when it attaches to a session's output.
///
/// Write `snapshot` (if any), then `replay`, then every chunk from `rx`.
/// `replay` starts at absolute offset `replay_from`; the first live chunk
/// starts at `replay_from + replay.len()`. `rx` reports `Closed` once the
/// process has exited and all its output was delivered; `Lagged` means the
/// client fell behind and should re-attach with its last offset.
#[derive(Debug)]
pub struct Attachment {
    pub replay_from: u64,
    pub replay: Bytes,
    /// ANSI bytes redrawing the current screen, sent when the requested
    /// offset is no longer (or not yet) in the ring.
    pub snapshot: Option<Vec<u8>>,
    pub rx: broadcast::Receiver<Chunk>,
}

/// What to run.
pub(crate) struct SpawnSpec<'a> {
    /// Program to run; resolved to an absolute path by the caller.
    pub command: &'a OsStr,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// `PATH` for the process; inherited from the daemon when `None`.
    pub path_env: Option<&'a OsStr>,
    /// Extra environment variables.
    pub env: &'a [(String, String)],
    /// Variables removed from the inherited environment.
    pub env_remove: &'a [String],
    /// Keep the terminal open after the process exits for as long as
    /// anything of its process tree lives (see the module docs).
    pub hold_while_tree: bool,
}

pub(crate) struct Runtime {
    session_id: String,
    out: Mutex<Output>,
    proc: Mutex<Proc>,
    /// Signalled when a process exits (`proc.running` cleared), and when
    /// a held process's root exits (`proc.root_exit` set).
    exited: Condvar,
}

type ColorFormatter = Arc<dyn Fn(Rgb) -> String + Sync + Send>;
type SizeFormatter = Arc<dyn Fn(WindowSize) -> String + Sync + Send>;

/// A terminal query answer, queued while the parser runs and resolved
/// right after it (still under `out`, where the term's state is at hand).
enum Reply {
    Text(String),
    Color(usize, ColorFormatter),
    TextAreaSize(SizeFormatter),
}

/// `EventListener` of the headless term: queues replies, ignores the rest
/// (notably `ClipboardLoad`: OSC 52 reads are never answered).
#[derive(Clone, Default)]
struct ReplyQueue(Arc<Mutex<Vec<Reply>>>);

impl EventListener for ReplyQueue {
    fn send_event(&self, event: Event) {
        let reply = match event {
            Event::PtyWrite(text) => Reply::Text(text),
            Event::ColorRequest(index, f) => Reply::Color(index, f),
            Event::TextAreaSizeRequest(f) => Reply::TextAreaSize(f),
            _ => return,
        };
        lock(&self.0).push(reply);
    }
}

struct Output {
    ring: Ring,
    term: Term<ReplyQueue>,
    parser: Processor,
    replies: ReplyQueue,
    /// `None` while no process is running: new subscribers get a closed rx.
    tx: Option<broadcast::Sender<Chunk>>,
    /// Generation of the process allowed to write into this output.
    generation: u64,
    cols: u16,
    rows: u16,
}

impl Output {
    /// Drain queued replies into the bytes to send to the agent.
    fn take_replies(&self) -> Vec<u8> {
        let queued = std::mem::take(&mut *lock(&self.replies.0));
        let mut bytes = Vec::new();
        for reply in queued {
            let text = match reply {
                Reply::Text(t) => t,
                Reply::Color(index, f) => {
                    // A color the program set itself (OSC 4/10/11) wins.
                    let set = (index < alacritty_terminal::term::color::COUNT)
                        .then(|| self.term.colors()[index])
                        .flatten();
                    f(set.unwrap_or_else(|| default_color(index)))
                }
                Reply::TextAreaSize(f) => f(WindowSize {
                    num_lines: self.rows,
                    num_cols: self.cols,
                    cell_width: CELL_WIDTH_PX,
                    cell_height: CELL_HEIGHT_PX,
                }),
            };
            bytes.extend_from_slice(text.as_bytes());
        }
        bytes
    }
}

/// Dark-theme default for a color index: the standard xterm 256-color
/// palette, then foreground / background / cursor.
fn default_color(index: usize) -> Rgb {
    const ANSI16: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, //
        0x7f7f7f, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    let hex = |h: u32| Rgb {
        r: (h >> 16) as u8,
        g: (h >> 8) as u8,
        b: h as u8,
    };
    match index {
        0..16 => hex(ANSI16[index]),
        16..232 => {
            let i = index - 16;
            let level = |x: usize| if x == 0 { 0 } else { (55 + x * 40) as u8 };
            Rgb {
                r: level(i / 36),
                g: level((i / 6) % 6),
                b: level(i % 6),
            }
        }
        232..256 => {
            let g = (8 + (index - 232) * 10) as u8;
            Rgb { r: g, g, b: g }
        }
        i if i == NamedColor::Background as usize => DEFAULT_BG,
        i if i == NamedColor::Cursor as usize => DEFAULT_CURSOR,
        _ => DEFAULT_FG,
    }
}

struct Proc {
    status: SessionStatus,
    running: Option<Running>,
    generation: u64,
    /// Process trees of every agent we started (each agent is a session
    /// leader on unix, so pgid == its pid; a Job Object on Windows), kept
    /// after the agent exits so `stop` can still kill background jobs it
    /// left behind (dev servers, jobs ignoring SIGHUP). A tree is
    /// forgotten once it has no processes left; see [`crate::proctree`].
    groups: Vec<Tree>,
    /// `Some(code)` once the latest process itself exited (reaped), even
    /// while its terminal is held open for the rest of its tree.
    root_exit: Option<Option<i32>>,
}

struct Running {
    generation: u64,
    /// Cleared (under `proc`) as soon as the waiter sees the child exit,
    /// before it reaps it.
    pid: Option<u32>,
    /// `None` once the pseudo console was closed (Windows).
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<sys::PtyWriter>>,
    /// Write end of the "exited" pipe; dropping it (with `Running`, in
    /// `on_exit`) wakes every write blocked in `PtyWriter::write_all`.
    #[cfg(unix)]
    _exited_tx: std::os::fd::OwnedFd,
    /// Kills the agent itself (its job may not exist if assigning failed).
    #[cfg(windows)]
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl Running {
    /// Signal the agent (unix: its whole process group). A no-op once the
    /// child has exited. On Windows only [`Signal::Kill`] does something
    /// here; a hangup closes the console (see [`Running::take_console`]).
    fn signal(&mut self, sig: Signal) {
        #[cfg(unix)]
        if let Some(pid) = self.pid.filter(|&p| p > 0) {
            sys::signal_agent(pid, sig);
        }
        #[cfg(windows)]
        if sig == Signal::Kill && self.pid.is_some() {
            let _ = self.killer.kill();
        }
    }

    /// The pseudo console, to be dropped (closed) outside the `proc` lock:
    /// closing it may wait for the reader to drain the output. Always
    /// `None` on unix, where the master lives until the process is gone.
    fn take_console(&mut self) -> Option<Box<dyn MasterPty + Send>> {
        if cfg!(windows) {
            self.master.take()
        } else {
            None
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // State is updated in small steps that leave it consistent, so a
    // panicking holder doesn't make it unusable.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn pty_err(e: impl std::fmt::Display) -> CoreError {
    CoreError::Pty(e.to_string())
}

fn check_size(cols: u16, rows: u16) -> Result<()> {
    if cols == 0 || rows == 0 {
        return Err(CoreError::Pty(format!("invalid size {cols}x{rows}")));
    }
    Ok(())
}

impl Runtime {
    pub fn new(
        session_id: &str,
        ring_capacity: usize,
        cols: u16,
        rows: u16,
        status: SessionStatus,
    ) -> Result<Arc<Self>> {
        check_size(cols, rows)?;
        let term_config = TermConfig {
            // Snapshots only need the visible screen.
            scrolling_history: 0,
            // Answer `CSI ? u` so agents (Claude Code) enable the kitty
            // keyboard protocol, e.g. for Shift+Enter.
            kitty_keyboard: true,
            ..TermConfig::default()
        };
        let dims = TermDims {
            cols: cols as usize,
            rows: rows as usize,
        };
        let replies = ReplyQueue::default();
        Ok(Arc::new(Self {
            session_id: session_id.to_string(),
            out: Mutex::new(Output {
                ring: Ring::new(ring_capacity),
                term: Term::new(term_config, &dims, replies.clone()),
                parser: Processor::new(),
                replies,
                tx: None,
                generation: 0,
                cols,
                rows,
            }),
            proc: Mutex::new(Proc {
                status,
                running: None,
                generation: 0,
                groups: Vec::new(),
                root_exit: None,
            }),
            exited: Condvar::new(),
        }))
    }

    pub fn status(&self) -> SessionStatus {
        lock(&self.proc).status.clone()
    }

    pub fn is_running(&self) -> bool {
        lock(&self.proc).running.is_some()
    }

    /// The running agent's pid (`None` while none runs, or once it exited).
    pub fn agent_pid(&self) -> Option<u32> {
        lock(&self.proc).running.as_ref().and_then(|r| r.pid)
    }

    /// Set the status a running agent reported (through its hooks). Ignored
    /// while no process runs, so a late hook can't hide an exit. True if
    /// the status changed.
    pub fn set_agent_status(&self, status: SessionStatus) -> bool {
        let mut proc = lock(&self.proc);
        if proc.running.is_none()
            || matches!(
                proc.status,
                SessionStatus::Ended | SessionStatus::Exited { .. }
            )
            || proc.status == status
        {
            return false;
        }
        proc.status = status;
        true
    }

    /// Current terminal size as `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        let out = lock(&self.out);
        debug_assert_eq!(out.term.columns(), out.cols as usize);
        (out.cols, out.rows)
    }

    /// Start a process in a fresh PTY at the current size. Output continues
    /// the same ring (offsets keep growing across restarts).
    pub fn spawn(self: &Arc<Self>, spec: SpawnSpec<'_>) -> Result<()> {
        let mut proc = lock(&self.proc);
        if proc.running.is_some() {
            return Err(CoreError::AlreadyRunning(self.session_id.clone()));
        }
        if proc.status == SessionStatus::Ended {
            return Err(CoreError::SessionNotFound(self.session_id.clone()));
        }
        let (cols, rows) = self.size();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(pty_err)?;
        let mut cmd = CommandBuilder::new(spec.command);
        cmd.args(spec.args);
        cmd.cwd(spec.cwd);
        for k in crate::agent_env::PARENT_SESSION_ENV {
            cmd.env_remove(k);
        }
        for k in spec.env_remove {
            cmd.env_remove(k);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("VIBE_SESSION_ID", &self.session_id);
        if let Some(path) = spec.path_env {
            cmd.env("PATH", path);
        }
        for (k, v) in spec.env {
            cmd.env(k, v);
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| CoreError::Pty(format!("failed to spawn {:?}: {e}", spec.command)))?;
        // Close our copy of the slave so the reader sees EOF on exit.
        drop(pair.slave);

        let setup = (|| {
            let pipes = sys::open(&*pair.master, &self.session_id)?;
            #[cfg(unix)]
            let tree = child.process_id().filter(|&p| p > 0).map(Tree::group);
            // Joined right after the start: whatever the agent starts from
            // then on is in the job too.
            #[cfg(windows)]
            let tree = child.as_raw_handle().map(Tree::job).transpose()?;
            Ok::<_, CoreError>((pipes, tree))
        })();
        let (pipes, tree) = match setup {
            Ok(v) => v,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        #[cfg(unix)]
        let sys::Pipes {
            reader,
            writer,
            exited: exited_tx,
            waker,
        } = pipes;
        #[cfg(windows)]
        let sys::Pipes { reader, writer } = pipes;
        let writer = Arc::new(Mutex::new(writer));

        proc.generation += 1;
        let generation = proc.generation;
        {
            let mut out = lock(&self.out);
            out.generation = generation;
            out.tx = Some(broadcast::channel(BROADCAST_CAPACITY).0);
            lock(&out.replies.0).clear(); // stale queries of an old process
        }
        let pid = child.process_id();
        proc.groups.extend(tree);
        proc.root_exit = None;
        proc.running = Some(Running {
            generation,
            pid,
            master: Some(pair.master),
            writer: Arc::clone(&writer),
            #[cfg(unix)]
            _exited_tx: exited_tx,
            #[cfg(windows)]
            killer: child.clone_killer(),
        });
        proc.status = SessionStatus::Working;
        drop(proc);

        // Replies thread: ends when the reader drops `reply_tx`. Bounded:
        // if the agent stops reading its input, replies pile up no further
        // than this and later ones are dropped (a late answer to a terminal
        // query is worthless). Its writes are interrupted when the agent
        // exits, so it ends with the process.
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Vec<u8>>(REPLY_QUEUE);
        let spawned_replies = thread::Builder::new()
            .name("vibe-pty-replies".into())
            .spawn(move || {
                for bytes in reply_rx {
                    if lock(&writer).write_all(&bytes).is_err() {
                        break;
                    }
                }
            });

        // The reader holds `drained_tx`; dropping it tells the waiter that
        // all output was consumed.
        let (drained_tx, drained_rx) = mpsc::channel::<()>();
        let rt = Arc::clone(self);
        let spawned_reader = spawned_replies.and_then(|_| {
            thread::Builder::new()
                .name("vibe-pty-reader".into())
                .spawn(move || {
                    rt.read_loop(generation, reader, reply_tx);
                    drop(drained_tx);
                })
        });
        if let Err(e) = spawned_reader {
            // No reader: tear the process down again.
            let _ = child.kill();
            let _ = child.wait();
            self.on_exit(generation, None);
            return Err(e.into());
        }

        let rt = Arc::clone(self);
        let hold = spec.hold_while_tree;
        thread::Builder::new()
            .name("vibe-pty-waiter".into())
            .spawn(move || {
                #[cfg(unix)]
                if let Some(pid) = pid {
                    sys::wait_exit_no_reap(pid);
                }
                // Windows: our handle on the child keeps its pid from being
                // recycled until `child` is dropped.
                #[cfg(windows)]
                let _ = pid;
                rt.forget_pid(generation);
                let code = match child.wait() {
                    Ok(status) if status.signal().is_none() => Some(status.exit_code() as i32),
                    _ => None,
                };
                rt.on_root_exit(generation, code);
                if hold {
                    // What the root left running keeps the terminal: its
                    // output still arrives, its input still goes in.
                    rt.wait_tree_empty(generation);
                }
                // ConPTY: closing the console flushes its last output and
                // ends the reader.
                #[cfg(windows)]
                rt.close_console(generation);
                let _ = drained_rx.recv_timeout(DRAIN_GRACE);
                // Wake the reader in case a grandchild still holds the PTY.
                #[cfg(unix)]
                drop(waker);
                rt.on_exit(generation, code);
            })
            // Without a waiter nobody would ever reap the child or report
            // its exit; this only fails if the OS is out of threads.
            .map_err(CoreError::Io)?;
        Ok(())
    }

    fn read_loop(
        &self,
        generation: u64,
        mut reader: sys::Reader,
        replies: mpsc::SyncSender<Vec<u8>>,
    ) {
        let mut buf = vec![0u8; READ_BUF];
        while let Some(n) = reader.read(&mut buf) {
            let chunk = Bytes::copy_from_slice(&buf[..n]);
            let mut out = lock(&self.out);
            if out.generation != generation {
                break; // a newer process owns the output now
            }
            let offset = out.ring.end_offset();
            out.ring.push(&chunk);
            let Output { parser, term, .. } = &mut *out;
            parser.advance(term, &chunk);
            let answer = out.take_replies();
            if let Some(tx) = &out.tx {
                // No receivers is fine; lagging receivers are the client's
                // problem (they re-attach from their last offset).
                let _ = tx.send((offset, chunk));
            }
            drop(out);
            // Written by the replies thread, never under `out`: a write can
            // block while the agent isn't reading its input.
            if !answer.is_empty() {
                let _ = replies.try_send(answer); // full: drop it
            }
        }
    }

    /// Close the pseudo console of `generation`'s process (Windows).
    #[cfg(windows)]
    fn close_console(&self, generation: u64) {
        let console = match &mut lock(&self.proc).running {
            Some(r) if r.generation == generation => r.take_console(),
            _ => None,
        };
        drop(console); // outside the lock: closing may wait for the reader
    }

    /// The child of `generation` has exited but is not reaped yet: stop
    /// signalling its pid before it can be recycled.
    fn forget_pid(&self, generation: u64) {
        if let Some(r) = &mut lock(&self.proc).running
            && r.generation == generation
        {
            r.pid = None;
        }
    }

    /// The root process of `generation` exited (and was reaped) with `code`.
    fn on_root_exit(&self, generation: u64, code: Option<i32>) {
        let mut proc = lock(&self.proc);
        if proc.generation == generation {
            proc.root_exit = Some(code);
            drop(proc);
            self.exited.notify_all();
        }
    }

    /// Block while `generation` is the running process and its tree has
    /// live processes (a held terminal whose root exited).
    fn wait_tree_empty(&self, generation: u64) {
        loop {
            {
                let mut proc = lock(&self.proc);
                if proc
                    .running
                    .as_ref()
                    .is_none_or(|r| r.generation != generation)
                {
                    return;
                }
                proctree::signal(&mut proc.groups, Signal::Probe);
                if proc.groups.is_empty() {
                    return;
                }
            }
            thread::sleep(TREE_POLL);
        }
    }

    /// `Some(code)` once the latest process itself exited, even if its
    /// terminal is still held open for what it left running
    /// ([`SpawnSpec::hold_while_tree`]); `None` while it runs.
    pub fn root_exit(&self) -> Option<Option<i32>> {
        lock(&self.proc).root_exit
    }

    /// Wait until the latest process itself exited (see
    /// [`root_exit`](Self::root_exit)), up to `deadline`.
    pub fn wait_root_exit(&self, deadline: Instant) -> Option<Option<i32>> {
        let mut proc = lock(&self.proc);
        loop {
            if proc.root_exit.is_some() || proc.running.is_none() {
                return proc.root_exit;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            proc = self
                .exited
                .wait_timeout(proc, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn on_exit(&self, generation: u64, code: Option<i32>) {
        // Status first: a subscriber that sees the stream close must already
        // see the exit status.
        {
            let mut proc = lock(&self.proc);
            if proc
                .running
                .as_ref()
                .is_some_and(|r| r.generation == generation)
            {
                // Drops master + writer and wakes blocked writes.
                proc.running = None;
                if proc.status != SessionStatus::Ended {
                    proc.status = SessionStatus::Exited { code };
                }
            }
        }
        {
            let mut out = lock(&self.out);
            // A restart in between has a newer generation and its own `tx`.
            if out.generation == generation {
                out.tx = None; // closes every live receiver after its backlog
            }
        }
        self.exited.notify_all();
    }

    /// Absolute offset one past the newest output byte.
    pub fn output_offset(&self) -> u64 {
        lock(&self.out).ring.end_offset()
    }

    /// See [`Attachment`]. `since_offset`:
    /// - `None`: everything if the ring still holds offset 0, else a snapshot;
    /// - `Some(o)` within the ring: replay from `o`;
    /// - `Some(o)` evicted or beyond the end (e.g. from before a daemon
    ///   restart): a snapshot, with live data from the current end.
    ///
    /// Tradeoff: the ring copy (up to the ring capacity) or the snapshot is
    /// built while holding `out`, which stalls the reader (and so the agent's
    /// output) for that long. That is what makes replay + subscribe atomic
    /// with respect to new output; attaches are rare, so it is accepted.
    pub fn attach(&self, since_offset: Option<u64>) -> Attachment {
        let out = lock(&self.out);
        let replay = match since_offset {
            None if out.ring.start_offset() == 0 => out.ring.read_from(0),
            None => None,
            Some(o) => out.ring.read_from(o),
        };
        let end = out.ring.end_offset();
        let (replay_from, replay, snapshot) = match replay {
            Some(bytes) => (end - bytes.len() as u64, bytes, None),
            None => (end, Bytes::new(), Some(snapshot(&out.term))),
        };
        let rx = match &out.tx {
            Some(tx) => tx.subscribe(),
            None => broadcast::channel(1).1, // sender dropped: already closed
        };
        Attachment {
            replay_from,
            replay,
            snapshot,
            rx,
        }
    }

    pub fn write_input(&self, bytes: &[u8]) -> Result<()> {
        let writer = match &lock(&self.proc).running {
            Some(r) => Arc::clone(&r.writer),
            None => return Err(CoreError::NotRunning(self.session_id.clone())),
        };
        // Not under `proc`: a write can block while the child isn't reading
        // (until it exits, which interrupts the write).
        let mut w = lock(&writer);
        w.write_all(bytes)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        check_size(cols, rows)?;
        let proc = lock(&self.proc);
        if let Some(master) = proc.running.as_ref().and_then(|r| r.master.as_ref()) {
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(pty_err)?;
        }
        let mut out = lock(&self.out);
        out.term.resize(TermDims {
            cols: cols as usize,
            rows: rows as usize,
        });
        out.cols = cols;
        out.rows = rows;
        Ok(())
    }

    /// Send SIGHUP to the running process (if any) without waiting
    /// (Windows: close its console).
    pub fn hangup(&self) {
        let console = lock(&self.proc).running.as_mut().and_then(|r| {
            r.signal(Signal::Hangup);
            r.take_console()
        });
        drop(console);
    }

    /// Wait until no process is running, up to `deadline`. True if none is.
    pub fn wait_stopped(&self, deadline: Instant) -> bool {
        let mut proc = lock(&self.proc);
        while proc.running.is_some() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            proc = self
                .exited
                .wait_timeout(proc, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// Wait until every tracked process group is gone, up to `deadline`.
    fn wait_groups_gone(&self, deadline: Instant) -> bool {
        loop {
            let mut proc = lock(&self.proc);
            proctree::signal(&mut proc.groups, Signal::Probe);
            if proc.groups.is_empty() {
                return true;
            }
            drop(proc);
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(GROUP_POLL);
        }
    }

    /// Whether any process of the agent's tree(s) is still alive, even if
    /// the agent itself has exited (e.g. a job it left in the background).
    pub fn tree_alive(&self) -> bool {
        let mut proc = lock(&self.proc);
        proctree::signal(&mut proc.groups, Signal::Probe);
        !proc.groups.is_empty()
    }

    /// The pids of every live process in the agent's tree(s), sorted,
    /// including ones whose parent already exited.
    pub fn tree_pids(&self) -> Vec<u32> {
        let mut proc = lock(&self.proc);
        proctree::signal(&mut proc.groups, Signal::Probe);
        let mut pids: Vec<u32> = proc
            .groups
            .iter()
            .filter_map(|t| t.pids().ok())
            .flatten()
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Kill the agent and its whole process group(s), including background
    /// jobs that outlived an already-exited agent: SIGHUP, then SIGKILL
    /// after [`STOP_GRACE`] (Windows: close the console, then terminate the
    /// job). Returns once the agent has exited; errors only if the agent
    /// itself survives SIGKILL.
    pub fn stop(&self) -> Result<()> {
        for sig in [Signal::Hangup, Signal::Kill] {
            let console = {
                let mut proc = lock(&self.proc);
                let console = proc.running.as_mut().and_then(|r| {
                    r.signal(sig);
                    r.take_console()
                });
                proctree::signal(&mut proc.groups, sig);
                if proc.running.is_none() && proc.groups.is_empty() {
                    return Ok(());
                }
                console
            };
            drop(console);
            let deadline = Instant::now() + STOP_GRACE;
            if self.wait_stopped(deadline) && self.wait_groups_gone(deadline) {
                return Ok(());
            }
        }
        if self.is_running() {
            return Err(CoreError::Pty(format!(
                "agent for session {} did not exit",
                self.session_id
            )));
        }
        Ok(()) // only unkillable stragglers (e.g. stuck in D state) remain
    }

    /// Mark the session ended so it can never be restarted. Fails if a
    /// process is (again) running.
    pub fn mark_ended(&self) -> Result<SessionStatus> {
        let mut proc = lock(&self.proc);
        if proc.running.is_some() {
            return Err(CoreError::AlreadyRunning(self.session_id.clone()));
        }
        Ok(std::mem::replace(&mut proc.status, SessionStatus::Ended))
    }

    /// Undo [`mark_ended`](Self::mark_ended) when ending failed half-way.
    pub fn unmark_ended(&self, previous: SessionStatus) {
        let mut proc = lock(&self.proc);
        if proc.status == SessionStatus::Ended {
            proc.status = previous;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn(rt: &Arc<Runtime>, dir: &Path, command: &str, args: &[String]) {
        rt.spawn(SpawnSpec {
            command: OsStr::new(command),
            args,
            cwd: dir,
            path_env: None,
            env: &[],
            env_remove: &[],
            hold_while_tree: false,
        })
        .unwrap();
    }

    fn output(rt: &Runtime) -> String {
        let a = rt.attach(Some(0));
        String::from_utf8_lossy(&a.replay).into_owned()
    }

    /// A short-lived agent: its output arrives, then its exit code, and the
    /// runtime can start it again.
    #[test]
    fn output_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::new("t", 1 << 16, 80, 24, SessionStatus::Starting).unwrap();
        let (cmd, args): (&str, Vec<String>) = if cfg!(windows) {
            (
                "cmd.exe",
                vec!["/c".into(), "echo hello-pty& exit 3".into()],
            )
        } else {
            ("sh", vec!["-c".into(), "printf hello-pty; exit 3".into()])
        };
        spawn(&rt, dir.path(), cmd, &args);
        wait_for("exit", Duration::from_secs(10), || {
            matches!(rt.status(), SessionStatus::Exited { .. })
        });
        assert_eq!(rt.status(), SessionStatus::Exited { code: Some(3) });
        assert!(output(&rt).contains("hello-pty"), "{:?}", output(&rt));
        spawn(&rt, dir.path(), cmd, &args);
        wait_for("second exit", Duration::from_secs(10), || {
            !rt.is_running() && output(&rt).matches("hello-pty").count() == 2
        });
    }

    /// Input reaches the agent, resizing works, and `stop` ends an agent
    /// that would otherwise run for a minute.
    #[test]
    fn input_resize_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::new("t", 1 << 16, 80, 24, SessionStatus::Starting).unwrap();
        let (cmd, args): (&str, Vec<String>) = if cfg!(windows) {
            (
                "powershell.exe",
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "$l = [Console]::In.ReadLine(); Write-Host \"got:$l\"; Start-Sleep 60".into(),
                ],
            )
        } else {
            (
                "sh",
                vec!["-c".into(), "read l; echo \"got:$l\"; sleep 60".into()],
            )
        };
        spawn(&rt, dir.path(), cmd, &args);
        rt.write_input(b"ping\r").unwrap();
        wait_for("echo", Duration::from_secs(20), || {
            output(&rt).contains("got:ping")
        });
        rt.resize(100, 30).unwrap();
        assert_eq!(rt.size(), (100, 30));
        let started = Instant::now();
        rt.stop().unwrap();
        assert!(!rt.is_running());
        assert!(started.elapsed() < STOP_GRACE * 2 + Duration::from_secs(2));
        assert!(matches!(rt.status(), SessionStatus::Exited { .. }));
        assert!(matches!(
            rt.write_input(b"x"),
            Err(CoreError::NotRunning(_))
        ));
    }

    fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn runtime_is_released_when_a_grandchild_keeps_the_pty_open() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::new("t", 1 << 16, 80, 24, SessionStatus::Starting).unwrap();
        let weak = Arc::downgrade(&rt);
        // The grandchild ignores SIGHUP and holds the PTY slave for 8 s.
        let args = vec![
            "-c".to_string(),
            "trap '' HUP; sleep 8 & echo $! > pid; printf hi; exit 0".to_string(),
        ];
        rt.spawn(SpawnSpec {
            command: OsStr::new("sh"),
            args: &args,
            cwd: dir.path(),
            path_env: None,
            env: &[],
            env_remove: &[],
            hold_while_tree: false,
        })
        .unwrap();
        wait_for("exit", Duration::from_secs(5), || {
            matches!(rt.status(), SessionStatus::Exited { .. })
        });
        assert_eq!(rt.status(), SessionStatus::Exited { code: Some(0) });
        drop(rt);
        // Reader, waiter and reply threads must all let go of the runtime
        // shortly after the drain grace, not when the grandchild exits.
        wait_for(
            "runtime release",
            DRAIN_GRACE + Duration::from_secs(2),
            || weak.upgrade().is_none(),
        );
        // Don't leave the background job behind.
        let pid: i32 = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: plain syscall; `pid` is our still-running grandchild.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    /// A held terminal outlives its root: what the root left running still
    /// prints and reads input, and the exit (with the root's code) comes
    /// once that is gone too.
    #[cfg(unix)]
    #[test]
    fn a_held_terminal_keeps_the_tree_s_output_and_input() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::new("t", 1 << 16, 80, 24, SessionStatus::Starting).unwrap();
        // The kernel hangs up the foreground group when the shell (the
        // session leader) exits: the child ignores it. A background job's
        // stdin is /dev/null unless redirected (from a copy: dash applies
        // `<&0` after that).
        let args = vec![
            "-c".to_string(),
            "trap '' HUP; exec 3<&0; (echo child-up; read l; echo \"child-got:$l\"; sleep 0.3) <&3 & \
             echo root-done; exit 4"
                .to_string(),
        ];
        rt.spawn(SpawnSpec {
            command: OsStr::new("sh"),
            args: &args,
            cwd: dir.path(),
            path_env: None,
            env: &[],
            env_remove: &[],
            hold_while_tree: true,
        })
        .unwrap();
        assert_eq!(
            rt.wait_root_exit(Instant::now() + Duration::from_secs(10)),
            Some(Some(4))
        );
        wait_for("output", Duration::from_secs(10), || {
            let out = output(&rt);
            out.contains("root-done") && out.contains("child-up")
        });
        // Still open: the child runs on.
        thread::sleep(TREE_POLL * 3);
        assert!(rt.is_running());
        assert_eq!(rt.status(), SessionStatus::Working);
        assert!(rt.tree_alive());
        rt.write_input(b"ping\r").unwrap();
        wait_for("the child's echo", Duration::from_secs(10), || {
            output(&rt).contains("child-got:ping")
        });
        wait_for("exit", Duration::from_secs(10), || !rt.is_running());
        assert_eq!(rt.status(), SessionStatus::Exited { code: Some(4) });
        assert!(!rt.tree_alive());
    }
}
