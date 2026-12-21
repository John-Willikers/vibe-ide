//! Single-instance lock: an exclusive `flock` on `<state_dir>/vibed.lock`.
//!
//! `flock` locks belong to the open file description, so the lock is held
//! for as long as [`DaemonLock`] lives and is released automatically if the
//! process dies. Two opens of the same file conflict even inside one process.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// File name of the lock inside the state dir.
pub const LOCK_FILE: &str = "vibed.lock";

/// Held exclusive lock. The file contains the holder's pid.
#[derive(Debug)]
pub struct DaemonLock {
    _file: File,
    path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// Another daemon holds the lock.
    #[error(
        "another vibed is already running for this state dir (lock {} is held)",
        .0.display()
    )]
    Held(PathBuf),
    #[error("cannot lock {}: {err}", .0.display(), err = .1)]
    Io(PathBuf, #[source] io::Error),
}

impl DaemonLock {
    /// Take the lock without blocking; [`LockError::Held`] if it's taken.
    pub fn acquire(state_dir: &Path) -> Result<Self, LockError> {
        let path = state_dir.join(LOCK_FILE);
        let io_err = |e| LockError::Io(path.clone(), e);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(io_err)?;
        // SAFETY: plain syscall on a valid, owned fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let e = io::Error::last_os_error();
            return Err(if e.kind() == io::ErrorKind::WouldBlock {
                LockError::Held(path)
            } else {
                io_err(e)
            });
        }
        // Record our pid for humans and tooling (`kill $(cat vibed.lock)`).
        file.set_len(0).map_err(io_err)?;
        writeln!(file, "{}", std::process::id()).map_err(io_err)?;
        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Pid of the daemon holding `state_dir`'s lock, or `None` when no daemon
/// holds it (no lock file, or the lock is free).
///
/// Probes with a shared, non-blocking `flock` on a read-only descriptor, so
/// the pid the holder wrote is never touched. A holder that has just taken
/// the lock may not have written its pid yet; that is retried briefly.
pub fn holder_pid(state_dir: &Path) -> io::Result<Option<i32>> {
    let path = state_dir.join(LOCK_FILE);
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // SAFETY: plain syscall on a valid, owned fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if rc == 0 {
            // Nobody holds it exclusively; our shared lock goes with `file`.
            return Ok(None);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(e);
        }
        let text = std::fs::read_to_string(&path)?;
        if let Ok(pid) = text.trim().parse::<i32>()
            && pid > 0
        {
            return Ok(Some(pid));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "{} is locked but holds no pid",
                path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// False only when we can tell `pid` is not a `vibed`: on Linux, its
/// `/proc/<pid>/exe` names another program. (Any build of vibed counts,
/// including one replaced on disk, which shows up as `vibed (deleted)`.)
fn is_vibed(pid: i32) -> bool {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) => {
            let name = exe.file_name().map(|n| n.to_string_lossy().into_owned());
            name.is_none_or(|n| n.starts_with("vibed"))
        }
        // No /proc (macOS) or not ours to read: rely on the lock alone.
        Err(_) => true,
    }
}

/// What [`stop`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// No daemon was running for the state dir.
    NotRunning,
    /// The daemon with this pid shut down.
    Stopped(i32),
}

/// Ask the daemon for `state_dir` to shut down (SIGTERM, so it persists its
/// sessions and hangs up its agents) and wait up to `timeout` for it to
/// release the lock.
pub fn stop(state_dir: &Path, timeout: Duration) -> anyhow::Result<Stopped> {
    // Re-read the holder right before signalling: a stale pid (the daemon
    // exited, the pid got reused) must never be signalled. The lock is
    // only held by a live daemon, and two reads agreeing back to back
    // leave no room for it to change hands in between.
    let mut pid = None;
    for _ in 0..3 {
        let Some(first) = holder_pid(state_dir)? else {
            return Ok(Stopped::NotRunning);
        };
        match holder_pid(state_dir)? {
            None => return Ok(Stopped::NotRunning),
            Some(again) if again == first => {
                pid = Some(first);
                break;
            }
            Some(_) => continue,
        }
    }
    let pid = pid.ok_or_else(|| anyhow::anyhow!("the vibed lock keeps changing hands"))?;
    if !is_vibed(pid) {
        anyhow::bail!(
            "pid {pid} holds the vibed lock but is not a vibed process; not signalling it"
        );
    }
    // SAFETY: plain syscall.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        let e = io::Error::last_os_error();
        // Gone between the probe and the signal: fine.
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(anyhow::Error::new(e).context(format!("signalling vibed (pid {pid})")));
        }
    }
    let deadline = Instant::now() + timeout;
    while holder_pid(state_dir)?.is_some() {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "vibed (pid {pid}) did not shut down within {}s",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Stopped::Stopped(pid))
}
