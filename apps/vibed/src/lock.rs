//! Single-instance lock: an exclusive lock on `<state_dir>/vibed.lock`
//! (`flock` on unix, `LockFileEx` on Windows, through std's `File::lock`).
//!
//! The lock belongs to the open file, so it is held for as long as
//! [`DaemonLock`] lives and is released automatically if the process dies.
//! Two opens of the same file conflict even inside one process.
//!
//! The holder's pid is written into the lock file. Windows locks are
//! mandatory (nobody else can read a locked range), so there it also goes
//! to [`PID_FILE`], which is what [`holder_pid`] reads.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// File name of the lock inside the state dir.
pub const LOCK_FILE: &str = "vibed.lock";
/// Windows: where the holder's pid is readable while the lock is held.
pub const PID_FILE: &str = "vibed.pid";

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
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut file = opts.open(&path).map_err(io_err)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(LockError::Held(path)),
            Err(TryLockError::Error(e)) => return Err(io_err(e)),
        }
        // Record our pid for humans and tooling (`kill $(cat vibed.lock)`).
        file.set_len(0).map_err(io_err)?;
        writeln!(file, "{}", std::process::id()).map_err(io_err)?;
        if cfg!(windows) {
            std::fs::write(
                state_dir.join(PID_FILE),
                format!("{}\n", std::process::id()),
            )
            .map_err(io_err)?;
        }
        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Pid of the daemon holding `state_dir`'s lock, or `None` when no daemon
/// holds it (no lock file, or the lock is free).
///
/// Probes with a shared, non-blocking lock on a read-only descriptor, so
/// the pid the holder wrote is never touched. A holder that has just taken
/// the lock may not have written its pid yet; that is retried briefly.
pub fn holder_pid(state_dir: &Path) -> io::Result<Option<i32>> {
    let path = state_dir.join(LOCK_FILE);
    let pid_path = if cfg!(windows) {
        state_dir.join(PID_FILE)
    } else {
        path.clone()
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        match file.try_lock_shared() {
            // Nobody holds it exclusively; our shared lock goes with `file`.
            Ok(()) => return Ok(None),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let text = match std::fs::read_to_string(&pid_path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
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

/// What [`stop`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// No daemon was running for the state dir.
    NotRunning,
    /// The daemon with this pid shut down.
    Stopped(i32),
}

/// Ask the daemon for `state_dir` to shut down (so it persists its
/// sessions and hangs up its agents) and wait up to `timeout` for it to
/// release the lock: SIGTERM on unix; on Windows its stop event
/// ([`StopEvent`]), then, if it is still there after `timeout`,
/// `TerminateProcess` and another `timeout`.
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
    if !sys::is_vibed(pid) {
        anyhow::bail!(
            "pid {pid} holds the vibed lock but is not a vibed process; not signalling it"
        );
    }
    sys::ask_to_stop(state_dir, pid)?;
    if wait_released(state_dir, timeout)? {
        return Ok(Stopped::Stopped(pid));
    }
    #[cfg(windows)]
    {
        // Still holding the lock means still alive: pids aren't reused
        // while the process (and so its lock) exists.
        sys::terminate(pid)?;
        if wait_released(state_dir, timeout)? {
            return Ok(Stopped::Stopped(pid));
        }
    }
    anyhow::bail!(
        "vibed (pid {pid}) did not shut down within {}s",
        timeout.as_secs()
    )
}

/// Wait up to `timeout` for the lock to be free; true if it is.
fn wait_released(state_dir: &Path, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    while holder_pid(state_dir)?.is_some() {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(true)
}

#[cfg(windows)]
pub use sys::StopEvent;

#[cfg(unix)]
mod sys {
    use std::io;
    use std::path::Path;

    /// False only when we can tell `pid` is not a `vibed`: on Linux, its
    /// `/proc/<pid>/exe` names another program. (Any build of vibed counts,
    /// including one replaced on disk, which shows up as `vibed (deleted)`.)
    pub fn is_vibed(pid: i32) -> bool {
        match std::fs::read_link(format!("/proc/{pid}/exe")) {
            Ok(exe) => {
                let name = exe.file_name().map(|n| n.to_string_lossy().into_owned());
                name.is_none_or(|n| n.starts_with("vibed"))
            }
            // No /proc (macOS) or not ours to read: rely on the lock alone.
            Err(_) => true,
        }
    }

    /// SIGTERM.
    pub fn ask_to_stop(_state_dir: &Path, pid: i32) -> anyhow::Result<()> {
        // SAFETY: plain syscall.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let e = io::Error::last_os_error();
            // Gone between the probe and the signal: fine.
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(anyhow::Error::new(e).context(format!("signalling vibed (pid {pid})")));
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
        ResetEvent, SetEvent, TerminateProcess, WaitForSingleObject,
    };

    struct Handle(HANDLE);

    // SAFETY: kernel handles may be used from any thread.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: we own the handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    /// `Local\vibed-<user>-<hash>-stop`: named after the daemon's pipe, so
    /// it is per user and state dir.
    fn event_name(state_dir: &Path) -> io::Result<String> {
        let pipe = vibe_config::socket::prepare_socket_path(state_dir).map_err(io::Error::other)?;
        let base = pipe
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "vibed".into());
        Ok(format!(r"Local\{base}-stop"))
    }

    /// The event a running daemon waits on; `vibed stop` sets it.
    pub struct StopEvent(Handle);

    impl StopEvent {
        /// Create (or open) the state dir's stop event, unset.
        pub fn create(state_dir: &Path) -> io::Result<Self> {
            let name = wide(&event_name(state_dir)?);
            // SAFETY: NUL-terminated name; default security (our user).
            let h = unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) };
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            // A stop meant for a previous daemon must not stop this one.
            // SAFETY: valid event handle.
            unsafe { ResetEvent(h) };
            Ok(Self(Handle(h)))
        }

        /// Block until the event is set.
        pub fn wait(&self) {
            // SAFETY: valid event handle.
            unsafe { WaitForSingleObject(self.0.0, INFINITE) };
        }

        /// Whether it is set (without waiting).
        pub fn is_set(&self) -> bool {
            // SAFETY: valid event handle.
            unsafe { WaitForSingleObject(self.0.0, 0) == WAIT_OBJECT_0 }
        }
    }

    /// The image name of `pid` starts with `vibed` (any build counts); true
    /// when it can't be read (rely on the lock alone).
    pub fn is_vibed(pid: i32) -> bool {
        // SAFETY: plain Win32 calls; `buf` holds `len` UTF-16 units.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if h.is_null() {
                return true;
            }
            let h = Handle(h);
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) == 0
            {
                return true;
            }
            let exe = String::from_utf16_lossy(&buf[..len as usize]);
            let name = Path::new(&exe)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase());
            name.is_none_or(|n| n.starts_with("vibed"))
        }
    }

    /// Set the daemon's stop event.
    pub fn ask_to_stop(state_dir: &Path, pid: i32) -> anyhow::Result<()> {
        let name = wide(&event_name(state_dir)?);
        // SAFETY: NUL-terminated name.
        let h = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if h.is_null() {
            // An old daemon without the event: the caller falls back to
            // terminating it after the timeout.
            let e = io::Error::last_os_error();
            eprintln!("vibed: no stop event for pid {pid} ({e}); it will be terminated");
            return Ok(());
        }
        let h = Handle(h);
        // SAFETY: valid event handle.
        if unsafe { SetEvent(h.0) } == 0 {
            return Err(anyhow::Error::new(io::Error::last_os_error())
                .context(format!("signalling vibed (pid {pid})")));
        }
        Ok(())
    }

    /// `TerminateProcess`; a process that is already gone is fine.
    pub fn terminate(pid: i32) -> anyhow::Result<()> {
        // SAFETY: plain Win32 calls on a handle we own.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
            if h.is_null() {
                return Ok(());
            }
            let h = Handle(h);
            if TerminateProcess(h.0, 1) == 0 {
                return Err(anyhow::Error::new(io::Error::last_os_error())
                    .context(format!("terminating vibed (pid {pid})")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_is_refused_and_the_pid_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(holder_pid(dir.path()).unwrap(), None);
        let lock = DaemonLock::acquire(dir.path()).unwrap();
        assert!(matches!(
            DaemonLock::acquire(dir.path()),
            Err(LockError::Held(_))
        ));
        assert_eq!(
            holder_pid(dir.path()).unwrap(),
            Some(std::process::id() as i32)
        );
        drop(lock);
        assert_eq!(holder_pid(dir.path()).unwrap(), None);
        // Free again: the next daemon takes it.
        let _again = DaemonLock::acquire(dir.path()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn stop_event_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let ev = StopEvent::create(dir.path()).unwrap();
        assert!(!ev.is_set());
        sys::ask_to_stop(dir.path(), 0).unwrap();
        assert!(ev.is_set());
        ev.wait();
    }
}
