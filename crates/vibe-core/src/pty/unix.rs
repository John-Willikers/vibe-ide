//! Unix side of the PTY runtime: raw fds on the master, `poll` with a wake
//! pipe, signals to the agent's process group.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use portable_pty::MasterPty;

use crate::error::{CoreError, Result};
use crate::proctree::Signal;

/// Interruptible writer to the PTY master: a non-blocking dup of the master
/// that polls for writability together with the process's "exited" pipe,
/// so a write into an agent that stopped reading returns
/// [`CoreError::NotRunning`] once the agent is gone instead of blocking
/// forever (it would otherwise keep its caller's thread and a dup of the
/// master alive).
pub(super) struct PtyWriter {
    fd: OwnedFd,
    exited: OwnedFd,
    session_id: String,
}

impl PtyWriter {
    pub fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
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

/// Reads the master until EOF, or until the waiter wakes it (see
/// [`Pipes::waker`]).
pub(super) struct Reader {
    file: File,
    wake: OwnedFd,
}

impl Reader {
    /// The next bytes into `buf`; `None` once the reader should stop.
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: self.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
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
                return None;
            }
            if fds[1].revents != 0 {
                // The waiter gave up on draining: the agent is gone and a
                // grandchild keeps the PTY open. Anything it prints from now
                // on is intentionally dropped (no live stream to send it to).
                return None;
            }
            if fds[0].revents == 0 {
                continue;
            }
            return match self.file.read(buf) {
                Ok(0) => None,
                Ok(n) => Some(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(_) => None, // EIO once the slave side is closed
            };
        }
    }
}

/// The I/O of a freshly spawned agent.
pub(super) struct Pipes {
    pub reader: Reader,
    pub writer: PtyWriter,
    /// Write end of the "exited" pipe, kept in `Running`; dropping it
    /// (with `Running`, in `on_exit`) wakes every write blocked in
    /// [`PtyWriter::write_all`].
    pub exited: OwnedFd,
    /// Dropped by the waiter to stop the reader when a grandchild still
    /// holds the PTY.
    pub waker: OwnedFd,
}

pub(super) fn open(master: &dyn MasterPty, session_id: &str) -> Result<Pipes> {
    let master_fd = master
        .as_raw_fd()
        .ok_or_else(|| CoreError::Pty("pty master has no fd".into()))?;
    let file = File::from(dup_cloexec(master_fd)?);
    let write_fd = dup_cloexec(master_fd)?;
    // Shared by every dup of the master: the reader copes with EAGAIN, the
    // writer polls.
    set_nonblocking(&write_fd)?;
    let (exited_rx, exited_tx) = pipe_cloexec()?;
    let writer = PtyWriter {
        fd: write_fd,
        exited: exited_rx,
        session_id: session_id.to_string(),
    };
    let (wake_rx, wake_tx) = pipe_cloexec()?;
    Ok(Pipes {
        reader: Reader {
            file,
            wake: wake_rx,
        },
        writer,
        exited: exited_tx,
        waker: wake_tx,
    })
}

/// Signal the agent's whole process group (it is a session leader, so its
/// pgid is its pid) and the agent itself.
///
/// The caller guarantees `pid` was not reaped yet: the waiter observes the
/// exit with `waitid(WNOWAIT)`, clears the pid under the `proc` lock, and
/// only then reaps. An un-reaped child (even a zombie) keeps its pid, and
/// with it the pgid, from being recycled.
pub(super) fn signal_agent(pid: u32, sig: Signal) {
    let sig = match sig {
        Signal::Probe => 0,
        Signal::Hangup => libc::SIGHUP,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: plain syscalls with no memory arguments; see above.
    unsafe {
        libc::kill(-(pid as libc::pid_t), sig);
        libc::kill(pid as libc::pid_t, sig);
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
pub(super) fn wait_exit_no_reap(pid: u32) {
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
