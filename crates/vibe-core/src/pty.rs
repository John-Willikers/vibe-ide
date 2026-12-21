//! Per-session PTY runtime: one agent process at a time, its output ring,
//! a headless terminal for snapshots and a live broadcast of output.
//!
//! Threads per running process:
//! - **reader**: PTY master -> (ring, headless `Term`, broadcast), all under
//!   the `out` lock, so [`Runtime::attach`] (which reads the ring and
//!   subscribes under the same lock) never loses or duplicates a byte.
//! - **waiter**: blocks on the child; on exit lets the reader drain, closes
//!   the broadcast and records `Exited { code }`.
//!
//! Lock order when nested: `proc` before `out`.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Config as TermConfig;
use alacritty_terminal::vte::ansi::Processor;
use bytes::Bytes;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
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
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
}

pub(crate) struct Runtime {
    session_id: String,
    out: Mutex<Output>,
    proc: Mutex<Proc>,
    /// Signalled when a process exits (`proc.running` cleared).
    exited: Condvar,
}

struct Output {
    ring: Ring,
    term: Term<VoidListener>,
    parser: Processor,
    /// `None` while no process is running: new subscribers get a closed rx.
    tx: Option<broadcast::Sender<Chunk>>,
    /// Generation of the process allowed to write into this output.
    generation: u64,
    cols: u16,
    rows: u16,
}

struct Proc {
    status: SessionStatus,
    running: Option<Running>,
    generation: u64,
}

struct Running {
    generation: u64,
    pid: Option<u32>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Running {
    /// Signal the whole process group (the child is a session leader, so
    /// its pgid is its pid); falls back to portable-pty's SIGHUP killer.
    fn signal(&mut self, sig: libc::c_int) {
        match self.pid {
            Some(pid) if pid > 0 => {
                // SAFETY: plain syscalls with no memory arguments. The pid is
                // our un-reaped child (`running` is cleared before the next
                // spawn and only after the waiter reaped it, under the lock
                // we hold), so it cannot have been recycled yet.
                unsafe {
                    libc::kill(-(pid as libc::pid_t), sig);
                    libc::kill(pid as libc::pid_t, sig);
                }
            }
            _ => {
                let _ = self.killer.kill();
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
            ..TermConfig::default()
        };
        let dims = TermDims {
            cols: cols as usize,
            rows: rows as usize,
        };
        Ok(Arc::new(Self {
            session_id: session_id.to_string(),
            out: Mutex::new(Output {
                ring: Ring::new(ring_capacity),
                term: Term::new(term_config, &dims, VoidListener),
                parser: Processor::new(),
                tx: None,
                generation: 0,
                cols,
                rows,
            }),
            proc: Mutex::new(Proc {
                status,
                running: None,
                generation: 0,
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
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("VIBE_SESSION_ID", &self.session_id);
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| CoreError::Pty(format!("failed to spawn {:?}: {e}", spec.command)))?;
        // Close our copy of the slave so the reader sees EOF on exit.
        drop(pair.slave);

        let setup = (|| {
            let reader = pair.master.try_clone_reader().map_err(pty_err)?;
            let writer = pair.master.take_writer().map_err(pty_err)?;
            Ok::<_, CoreError>((reader, writer))
        })();
        let (reader, writer) = match setup {
            Ok(rw) => rw,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };

        proc.generation += 1;
        let generation = proc.generation;
        {
            let mut out = lock(&self.out);
            out.generation = generation;
            out.tx = Some(broadcast::channel(BROADCAST_CAPACITY).0);
        }
        proc.running = Some(Running {
            generation,
            pid: child.process_id(),
            killer: child.clone_killer(),
            master: pair.master,
            writer: Arc::new(Mutex::new(writer)),
        });
        proc.status = SessionStatus::Working;
        drop(proc);

        // The reader holds `drained_tx`; dropping it tells the waiter that
        // all output was consumed.
        let (drained_tx, drained_rx) = mpsc::channel::<()>();
        let rt = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("vibe-pty-reader".into())
            .spawn(move || {
                rt.read_loop(generation, reader);
                drop(drained_tx);
            });
        if let Err(e) = spawned {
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
                let code = match child.wait() {
                    Ok(status) if status.signal().is_none() => Some(status.exit_code() as i32),
                    _ => None,
                };
                let _ = drained_rx.recv_timeout(DRAIN_GRACE);
                rt.on_exit(generation, code);
            })
            // Without a waiter nobody would ever reap the child or report
            // its exit; this only fails if the OS is out of threads.
            .map_err(CoreError::Io)?;
        Ok(())
    }

    fn read_loop(&self, generation: u64, mut reader: Box<dyn Read + Send>) {
        let mut buf = vec![0u8; READ_BUF];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break, // EIO once the slave side is closed
            };
            let data = &buf[..n];
            let mut out = lock(&self.out);
            if out.generation != generation {
                break; // a newer process owns the output now
            }
            let offset = out.ring.end_offset();
            out.ring.push(data);
            let Output { parser, term, .. } = &mut *out;
            parser.advance(term, data);
            if let Some(tx) = &out.tx {
                // No receivers is fine; lagging receivers are the client's
                // problem (they re-attach from their last offset).
                let _ = tx.send((offset, Bytes::copy_from_slice(data)));
            }
        }
    }

    fn on_exit(&self, generation: u64, code: Option<i32>) {
        {
            let mut out = lock(&self.out);
            if out.generation == generation {
                out.tx = None; // closes every live receiver after its backlog
            }
        }
        let mut proc = lock(&self.proc);
        if proc
            .running
            .as_ref()
            .is_some_and(|r| r.generation == generation)
        {
            proc.running = None; // drops master + writer
            if proc.status != SessionStatus::Ended {
                proc.status = SessionStatus::Exited { code };
            }
        }
        drop(proc);
        self.exited.notify_all();
    }

    /// See [`Attachment`]. `since_offset`:
    /// - `None`: everything if the ring still holds offset 0, else a snapshot;
    /// - `Some(o)` within the ring: replay from `o`;
    /// - `Some(o)` evicted or beyond the end (e.g. from before a daemon
    ///   restart): a snapshot, with live data from the current end.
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
        // Not under `proc`: a write can block while the child isn't reading.
        let mut w = lock(&writer);
        w.write_all(bytes)?;
        w.flush()?;
        Ok(())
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

    /// SIGHUP, then SIGKILL if it lingers; returns once the process exited.
    /// A no-op when nothing runs.
    pub fn stop(&self) -> Result<()> {
        for sig in [libc::SIGHUP, libc::SIGKILL] {
            match &mut lock(&self.proc).running {
                Some(r) => r.signal(sig),
                None => return Ok(()),
            }
            if self.wait_stopped(Instant::now() + STOP_GRACE) {
                return Ok(());
            }
        }
        Err(CoreError::Pty(format!(
            "agent for session {} did not exit",
            self.session_id
        )))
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
