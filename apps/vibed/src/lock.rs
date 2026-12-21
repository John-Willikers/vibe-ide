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
