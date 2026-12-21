//! Where the daemon's unix socket lives for a given state dir.
//!
//! Normally `<state_dir>/vibed.sock`. A unix socket path must fit in
//! `sockaddr_un.sun_path` (108 bytes on Linux, including the NUL), so when
//! that path is too long the socket moves to a short, per-state-dir path:
//!
//! - `$XDG_RUNTIME_DIR/vibed-<hash>.sock` (a per-user 0700 dir), or
//! - `/tmp/vibed-<uid>/<hash>.sock`, inside a private 0700 dir that must be
//!   owned by us, when `XDG_RUNTIME_DIR` is unset or itself too long.
//!
//! `<hash>` is a stable FNV-1a hash of the absolute state dir, so the daemon
//! and every client agree on the path without talking to each other. Both
//! sides must use [`prepare_socket_path`] (or [`socket_path`] when nothing
//! should be created), never build the path themselves.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::{CoreError, Result};

/// File name of the socket inside the state dir.
pub const SOCKET_FILE: &str = "vibed.sock";

/// Longest socket path that fits `sun_path` (108 bytes minus the NUL).
pub const MAX_SOCKET_PATH: usize = 107;

/// The socket path for `state_dir` (see the module docs). Pure: touches
/// nothing on disk. Prefer [`prepare_socket_path`] before binding or
/// connecting, which also checks the fallback directory is private.
pub fn socket_path(state_dir: &Path) -> PathBuf {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    resolve(state_dir, runtime_dir.as_deref(), euid()).path
}

/// [`socket_path`], after making sure a `/tmp` fallback directory exists,
/// is owned by the current user and is not accessible to anyone else (so
/// no other user can plant a socket there). Call it from both the daemon
/// (before binding) and clients (before connecting).
pub fn prepare_socket_path(state_dir: &Path) -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let r = resolve(state_dir, runtime_dir.as_deref(), euid());
    if let Some(dir) = &r.private_dir {
        ensure_private_owned_dir(dir)?;
    }
    Ok(r.path)
}

#[derive(Debug, PartialEq, Eq)]
struct Resolved {
    path: PathBuf,
    /// Fallback directory we own and must keep private.
    private_dir: Option<PathBuf>,
}

fn resolve(state_dir: &Path, runtime_dir: Option<&Path>, uid: u32) -> Resolved {
    let direct = state_dir.join(SOCKET_FILE);
    if fits(&direct) {
        return Resolved {
            path: direct,
            private_dir: None,
        };
    }
    let abs = std::path::absolute(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let hash = format!("{:016x}", fnv1a(abs.as_os_str()));
    if let Some(rt) = runtime_dir.filter(|d| d.is_absolute()) {
        let p = rt.join(format!("vibed-{hash}.sock"));
        if fits(&p) {
            return Resolved {
                path: p,
                private_dir: None,
            };
        }
    }
    let dir = PathBuf::from(format!("/tmp/vibed-{uid}"));
    Resolved {
        path: dir.join(format!("{hash}.sock")),
        private_dir: Some(dir),
    }
}

fn fits(p: &Path) -> bool {
    p.as_os_str().len() <= MAX_SOCKET_PATH
}

/// 64-bit FNV-1a: tiny and stable across builds (unlike `DefaultHasher`).
fn fnv1a(s: &OsStr) -> u64 {
    s.as_bytes().iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Create `dir` with mode 0700 if missing; otherwise require that it is a
/// real directory (not a symlink) owned by us, and tighten it to 0700.
fn ensure_private_owned_dir(dir: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != euid() {
        return Err(CoreError::Config(format!(
            "{} must be a directory owned by uid {}; remove it or set XDG_RUNTIME_DIR",
            dir.display(),
            euid()
        )));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deep(len: usize) -> PathBuf {
        let mut p = PathBuf::from("/home/u");
        while p.as_os_str().len() < len {
            p.push("abcdefghij");
        }
        p
    }

    #[test]
    fn short_state_dir_uses_the_socket_inside_it() {
        let r = resolve(
            Path::new("/home/u/.vibe"),
            Some(Path::new("/run/user/1")),
            1,
        );
        assert_eq!(r.path, Path::new("/home/u/.vibe/vibed.sock"));
        assert_eq!(r.private_dir, None);
    }

    #[test]
    fn boundary_is_sun_path_minus_nul() {
        // "/" + name + "/vibed.sock" is exactly MAX_SOCKET_PATH bytes.
        let fit = PathBuf::from(format!("/{}", "a".repeat(MAX_SOCKET_PATH - 12)));
        assert_eq!(fit.join(SOCKET_FILE).as_os_str().len(), MAX_SOCKET_PATH);
        assert_eq!(resolve(&fit, None, 1).path, fit.join(SOCKET_FILE));
        let over = PathBuf::from(format!("{}x", fit.display()));
        assert_ne!(resolve(&over, None, 1).path, over.join(SOCKET_FILE));
    }

    #[test]
    fn long_state_dir_falls_back_to_runtime_dir_then_tmp() {
        let state = deep(200);
        let r = resolve(&state, Some(Path::new("/run/user/1000")), 1000);
        let name = r.path.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(r.path.parent().unwrap(), Path::new("/run/user/1000"));
        assert!(
            name.starts_with("vibed-") && name.ends_with(".sock"),
            "{name}"
        );
        assert!(fits(&r.path));
        assert_eq!(r.private_dir, None);

        // Deterministic and specific to the state dir.
        assert_eq!(resolve(&state, Some(Path::new("/run/user/1000")), 1000), r);
        let other = resolve(&state.join("x"), Some(Path::new("/run/user/1000")), 1000);
        assert_ne!(other.path, r.path);

        for runtime in [None, Some(Path::new("relative")), Some(deep(150).as_path())] {
            let r = resolve(&state, runtime, 1000);
            assert_eq!(r.private_dir.as_deref(), Some(Path::new("/tmp/vibed-1000")));
            assert!(r.path.starts_with("/tmp/vibed-1000/"));
            assert!(fits(&r.path));
        }
    }

    #[test]
    fn private_dir_is_created_0700_and_must_be_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sockdir");
        ensure_private_owned_dir(&dir).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_owned_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);

        // A symlink (e.g. planted by someone else) is refused.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(ensure_private_owned_dir(&link).is_err());
    }
}
