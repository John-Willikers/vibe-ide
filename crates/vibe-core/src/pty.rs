//! Per-session PTY runtime: one agent process at a time, its output ring,
//! a headless terminal for snapshots and a live broadcast of output.
//!
//! Threads per running process:
//! - **reader**: PTY master -> (ring, headless `Term`, broadcast), all under
//!   the `out` lock, so [`Runtime::attach`] (which reads the ring and
//!   subscribes under the same lock) never loses or duplicates a byte. It
//!   `poll`s the master together with a wake pipe, so it also stops when a
//!   background grandchild keeps the PTY open after the agent exited.
//! - **waiter**: notices the exit (without reaping), forgets the pid, reaps,
//!   lets the reader drain, wakes it, closes the broadcast and records
//!   `Exited { code }`.
//! - **replies**: writes the headless terminal's answers to terminal queries
//!   (cursor position, device attributes, colors, size) back to the agent.
//!   The daemon always answers; clients never forward their own replies.
//!
//! Lock order when nested: `proc` before `out` before a reply queue.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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
use crate::ring::Ring;
use crate::snapshot::{TermDims, snapshot};

/// A live output chunk: absolute offset of its first byte, and the bytes.
pub type Chunk = (u64, Bytes);

/// Live chunks buffered per subscriber before it lags.
pub const BROADCAST_CAPACITY: usize = 1024;

/// How long the waiter lets the reader drain after the child exits.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How long `stop` waits after SIGHUP before SIGKILL, and after SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(3);

const READ_BUF: usize = 64 * 1024;
/// Pending terminal-query answers per process before new ones are dropped.
const REPLY_QUEUE: usize = 64;
/// How often `stop` re-checks whether process groups are gone.
const GROUP_POLL: Duration = Duration::from_millis(20);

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
}

pub(crate) struct Runtime {
    session_id: String,
    out: Mutex<Output>,
    proc: Mutex<Proc>,
    /// Signalled when a process exits (`proc.running` cleared).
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
    /// Process groups of every agent we started (each agent is a session
    /// leader, so pgid == its pid), kept after the leader exits so
    /// `stop` can still kill background jobs it left behind (dev servers,
    /// jobs ignoring SIGHUP). A group is forgotten once `kill(-pgid, 0)`
    /// reports ESRCH. Linux never reuses a pid while it is still the id of
    /// an existing process group, so signalling a group with members is
    /// safe even after its leader was reaped.
    groups: Vec<u32>,
}

/// Send `sig` to each process group; forget groups that no longer exist.
/// `sig == 0` just probes.
pub(crate) fn signal_groups(groups: &mut Vec<u32>, sig: libc::c_int) {
    groups.retain(|&pgid| {
        // SAFETY: plain syscall without memory arguments; see `Proc::groups`
        // for why the pgid cannot belong to an unrelated group.
        let r = unsafe { libc::kill(-(pgid as libc::pid_t), sig) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    });
}

struct Running {
    generation: u64,
    /// Cleared (under `proc`) as soon as the waiter sees the child exit,
    /// before it reaps it.
    pid: Option<u32>,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<PtyWriter>>,
    /// Write end of the "exited" pipe; dropping it (with `Running`, in
    /// `on_exit`) wakes every write blocked in [`PtyWriter::write_all`].
    _exited_tx: OwnedFd,
}

/// Interruptible writer to the PTY master: a non-blocking dup of the master
/// that polls for writability together with the process's "exited" pipe,
/// so a write into an agent that stopped reading returns
/// [`CoreError::NotRunning`] once the agent is gone instead of blocking
/// forever (it would otherwise keep its caller's thread and a dup of the
/// master alive).
struct PtyWriter {
    fd: OwnedFd,
    exited: OwnedFd,
    session_id: String,
}

impl PtyWriter {
    fn write_all(&self, mut buf: &[u8]) -> Result<()> {
        let not_running = || CoreError::NotRunning(self.session_id.clone());
        while !buf.is_empty() {
            let mut fds = [
                libc::pollfd {
                    fd: self.fd.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.exited.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid array of 2 pollfds that outlives the call.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            // Process gone, or every holder of the slave side closed it.
            if fds[1].revents != 0 || fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                return Err(not_running());
            }
            if fds[0].revents & libc::POLLOUT == 0 {
                continue;
            }
            // SAFETY: writes from a valid slice into a descriptor we own.
            let n = unsafe { libc::write(self.fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                match e.kind() {
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => continue,
                    _ if e.raw_os_error() == Some(libc::EIO) => return Err(not_running()),
                    _ => return Err(e.into()),
                }
            }
            buf = &buf[n as usize..];
        }
        Ok(())
    }
}

/// Set `O_NONBLOCK` on `fd`'s open file description (shared with its dups).
fn set_nonblocking(fd: &OwnedFd) -> std::io::Result<()> {
    // SAFETY: fcntl F_GETFL/F_SETFL on a descriptor we own; no pointers.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

impl Running {
    /// Signal the whole process group (the child is a session leader, so
    /// its pgid is its pid). A no-op once the child has exited.
    fn signal(&mut self, sig: libc::c_int) {
        if let Some(pid) = self.pid.filter(|&p| p > 0) {
            // SAFETY: plain syscalls with no memory arguments. `pid` is
            // `Some` only while the child has not been reaped: the waiter
            // observes the exit with `waitid(WNOWAIT)`, clears `pid` under
            // the `proc` lock we hold here, and only then reaps. An
            // un-reaped child (even a zombie) keeps its pid, and with it the
            // pgid, from being recycled.
            unsafe {
                libc::kill(-(pid as libc::pid_t), sig);
                libc::kill(pid as libc::pid_t, sig);
            }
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

/// Close-on-exec duplicate of `fd`.
fn dup_cloexec(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: fcntl(F_DUPFD_CLOEXEC) takes no pointers; on success the new
    // fd is exclusively ours.
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `new` is a freshly created, owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// Close-on-exec pipe as (read end, write end).
#[cfg(target_os = "linux")]
fn pipe_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for pipe2 to fill.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both are freshly created descriptors owned by us.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Close-on-exec pipe as (read end, write end). No `pipe2` here (macOS):
/// `pipe` then `FD_CLOEXEC`. Not atomic against a concurrent fork+exec in
/// another thread, which could inherit the fds for that instant; harmless
/// here (the pipe only wakes a poll loop).
#[cfg(not(target_os = "linux"))]
fn pipe_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for pipe to fill.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both are freshly created descriptors owned by us.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&r, &w] {
        // SAFETY: fcntl on a valid owned fd; takes no pointers.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((r, w))
}

/// Block until `pid` has exited, without reaping it.
fn wait_exit_no_reap(pid: u32) {
    loop {
        // SAFETY: zeroed siginfo_t is a valid out-parameter for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return; // exited, or not waitable (then `wait` reports it)
        }
    }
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
            let master_fd = pair
                .master
                .as_raw_fd()
                .ok_or_else(|| CoreError::Pty("pty master has no fd".into()))?;
            let reader = File::from(dup_cloexec(master_fd)?);
            let write_fd = dup_cloexec(master_fd)?;
            // Shared by every dup of the master: the reader copes with
            // EAGAIN, the writer polls.
            set_nonblocking(&write_fd)?;
            let (exited_rx, exited_tx) = pipe_cloexec()?;
            let writer = PtyWriter {
                fd: write_fd,
                exited: exited_rx,
                session_id: self.session_id.clone(),
            };
            let (wake_rx, wake_tx) = pipe_cloexec()?;
            Ok::<_, CoreError>((reader, writer, exited_tx, wake_rx, wake_tx))
        })();
        let (reader, writer, exited_tx, wake_rx, wake_tx) = match setup {
            Ok(v) => v,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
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
        if let Some(pid) = pid.filter(|&p| p > 0) {
            proc.groups.push(pid);
        }
        proc.running = Some(Running {
            generation,
            pid,
            master: pair.master,
            writer: Arc::clone(&writer),
            _exited_tx: exited_tx,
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
                    rt.read_loop(generation, reader, wake_rx, reply_tx);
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
        thread::Builder::new()
            .name("vibe-pty-waiter".into())
            .spawn(move || {
                if let Some(pid) = pid {
                    wait_exit_no_reap(pid);
                }
                rt.forget_pid(generation);
                let code = match child.wait() {
                    Ok(status) if status.signal().is_none() => Some(status.exit_code() as i32),
                    _ => None,
                };
                let _ = drained_rx.recv_timeout(DRAIN_GRACE);
                // Wake the reader in case a grandchild still holds the PTY.
                drop(wake_tx);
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
        mut reader: File,
        wake: OwnedFd,
        replies: mpsc::SyncSender<Vec<u8>>,
    ) {
        let mut buf = vec![0u8; READ_BUF];
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: reader.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` is a valid array of 2 pollfds that outlives the call.
            let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if r < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if fds[1].revents != 0 {
                // The waiter gave up on draining: the agent is gone and a
                // grandchild keeps the PTY open. Anything it prints from now
                // on is intentionally dropped (no live stream to send it to).
                break;
            }
            if fds[0].revents == 0 {
                continue;
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(_) => break, // EIO once the slave side is closed
            };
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

    /// The child of `generation` has exited but is not reaped yet: stop
    /// signalling its pid before it can be recycled.
    fn forget_pid(&self, generation: u64) {
        if let Some(r) = &mut lock(&self.proc).running
            && r.generation == generation
        {
            r.pid = None;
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
        let w = lock(&writer);
        w.write_all(bytes)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        check_size(cols, rows)?;
        let proc = lock(&self.proc);
        if let Some(r) = &proc.running {
            r.master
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

    /// Send SIGHUP to the running process (if any) without waiting.
    pub fn hangup(&self) {
        if let Some(r) = &mut lock(&self.proc).running {
            r.signal(libc::SIGHUP);
        }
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
            signal_groups(&mut proc.groups, 0);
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

    /// Kill the agent and its whole process group(s), including background
    /// jobs that outlived an already-exited agent: SIGHUP, then SIGKILL
    /// after [`STOP_GRACE`]. Returns once the agent has exited; errors only
    /// if the agent itself survives SIGKILL.
    pub fn stop(&self) -> Result<()> {
        for sig in [libc::SIGHUP, libc::SIGKILL] {
            {
                let mut proc = lock(&self.proc);
                if let Some(r) = &mut proc.running {
                    r.signal(sig);
                }
                signal_groups(&mut proc.groups, sig);
                if proc.running.is_none() && proc.groups.is_empty() {
                    return Ok(());
                }
            }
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

    fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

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
}
