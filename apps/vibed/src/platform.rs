//! The few OS calls the daemon makes outside `vibe-core` and `vibe-ipc`,
//! with a unix and a Windows body each.

use std::io;
use std::path::Path;
use std::process::Command;

/// `path` canonicalized, without Windows' `\\?\` prefix on a drive path
/// (`\\?\C:\x` -> `C:\x`; UNC paths keep it): such paths compare with
/// ordinary ones (mount points, a source shown in Settings).
pub fn canonical(path: &Path) -> io::Result<std::path::PathBuf> {
    let c = path.canonicalize()?;
    Ok(match c.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if !s.starts_with("UNC\\") => s.into(),
        _ => c,
    })
}

/// The user's home dir: `$HOME` (`%USERPROFILE%` on Windows), if set.
pub fn home_dir() -> Option<std::path::PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
}

/// This machine's name (for the Welcome and the GUI's title).
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: buf is valid for buf.len() bytes; gethostname
        // NUL-terminates on success when the name fits (we cap at the first
        // NUL either way).
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc != 0 {
            return "localhost".into();
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{
            ComputerNameDnsHostname, GetComputerNameExW,
        };
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` UTF-16 units; on success `len` is the
        // name's length without the NUL.
        let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) };
        if ok == 0 || len == 0 {
            return std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into());
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// `chmod` (unix); a no-op on Windows, where files in the user's profile
/// are private already and there is no executable bit.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Test helper: write an executable script and wait until it can run.
/// While we hold it open for writing, another test thread may fork a
/// child that inherits that fd until it execs; running the script then
/// fails with ETXTBSY ("Text file busy"). Once a run gets past exec, no
/// stray copy is left.
#[cfg(all(test, unix))]
pub(crate) fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    set_mode(path, 0o755).unwrap();
    for _ in 0..200 {
        match std::process::Command::new(path)
            .stdin(std::process::Stdio::null())
            .output()
        {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            _ => return,
        }
    }
    panic!("{} stayed busy", path.display());
}

/// `--user uid:gid` for Docker, so files a container writes in the
/// worktree belong to us. `None` on Windows: Docker Desktop maps
/// ownership itself.
pub fn docker_user() -> Option<(u32, u32)> {
    #[cfg(unix)]
    {
        // SAFETY: getuid/getgid have no preconditions and cannot fail.
        Some(unsafe { (libc::getuid(), libc::getgid()) })
    }
    #[cfg(not(unix))]
    None
}

/// Make `cmd` start detached from us: unix, a new session (no controlling
/// terminal, no SIGHUP when the ssh session ends); Windows, a new process
/// group with its own hidden console (`CREATE_NO_WINDOW`). The hidden
/// console matters: everything the daemon starts (git, gh, agents' tools)
/// shares it instead of each opening a console window, which a daemon
/// without a console (`DETACHED_PROCESS`) would cause. It also breaks
/// away from a job the starter may be in, when the job allows it (see
/// [`spawn_detached`]).
fn detach(cmd: &mut Command, breakaway: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = breakaway;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let mut flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
        if breakaway {
            flags |= CREATE_BREAKAWAY_FROM_JOB;
        }
        cmd.creation_flags(flags);
    }
}

/// Spawn `cmd` detached (see [`detach`]). On Windows the daemon must
/// outlive the GUI that started it, so it first tries to leave the GUI's
/// job (if any); a job that forbids that makes the spawn fail with access
/// denied, and it is retried without.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<std::process::Child> {
    detach(cmd, true);
    match cmd.spawn() {
        Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied => {
            detach(cmd, false);
            cmd.spawn()
        }
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostname_is_not_empty() {
        assert!(!hostname().is_empty());
    }

    #[test]
    fn detached_child_runs_and_exits() {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd.exe");
            c.args(["/c", "exit 7"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "exit 7"]);
            c
        };
        let status = spawn_detached(&mut cmd).unwrap().wait().unwrap();
        assert_eq!(status.code(), Some(7));
    }
}
