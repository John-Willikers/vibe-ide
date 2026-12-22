//! Where the daemon's sockets (IPC endpoints, see `vibe-ipc`) live for a
//! given state dir.
//!
//! On Windows they are named pipes: `\\.\pipe\vibed-<user>-<hash>` and
//! `\\.\pipe\vibed-<user>-<hash>-hooks`, `<hash>` being the hash below
//! of the state dir (lowercased, as Windows paths are case-insensitive).
//! The pipes' DACL keeps other users out, so no directory is involved.
//!
//! On unix, normally `<state_dir>/vibed.sock`. A unix socket path must fit in
//! `sockaddr_un.sun_path` (108 bytes on Linux, 104 on macOS, including the
//! NUL), so when
//! that path is too long the socket moves to a short, per-state-dir path:
//!
//! - `$XDG_RUNTIME_DIR/vibed-<hash>.sock` (a per-user 0700 dir), or
//! - `/tmp/vibed-<uid>/<hash>.sock`, inside a private 0700 dir that must be
//!   owned by us, when `XDG_RUNTIME_DIR` is unset or itself too long.
//!
//! `<hash>` is a stable FNV-1a hash of the absolute state dir, so the daemon
//! and every client agree on the path without talking to each other. Both
//! sides must use [`prepare_socket_path`] (or `Config::socket_path`, which
//! calls it) before binding or connecting, never build the path themselves.
//!
//! Note: which fallback is chosen depends on `XDG_RUNTIME_DIR` (set, absolute
//! and short enough). The daemon and its clients must therefore see the same
//! `XDG_RUNTIME_DIR`; e.g. a daemon started from a desktop session and a
//! client in an ssh session without it would look in different places.
//! `vibed attach` sidesteps this for remote clients, since it resolves the
//! path itself on the daemon's host.

// The unix path resolution is unused on Windows (kept portable for tests).
#![cfg_attr(windows, allow(dead_code))]

use std::ffi::OsStr;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::Result;

/// File name of the socket inside the state dir.
pub const SOCKET_FILE: &str = "vibed.sock";

/// File name of the hook socket inside the state dir: where `vibe-hook`
/// (run by agents as a command hook) reports hook events. Its fallbacks
/// follow the same rules as the main socket's, with a `-hooks` suffix
/// (`vibed-<hash>-hooks.sock`, `/tmp/vibed-<uid>/<hash>-hooks.sock`).
pub const HOOK_SOCKET_FILE: &str = "hooks.sock";

/// Which of the daemon's sockets to resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Main,
    Hooks,
}

impl Kind {
    fn file(self) -> &'static str {
        match self {
            Kind::Main => SOCKET_FILE,
            Kind::Hooks => HOOK_SOCKET_FILE,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Kind::Main => "",
            Kind::Hooks => "-hooks",
        }
    }
}

/// Longest socket path that fits `sun_path`, minus the NUL: 108 bytes on
/// Linux, 104 on macOS and the BSDs.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub const MAX_SOCKET_PATH: usize = 107;
/// Longest socket path that fits `sun_path`, minus the NUL: 108 bytes on
/// Linux, 104 on macOS and the BSDs.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub const MAX_SOCKET_PATH: usize = 103;

/// Base directory of the last-resort fallback.
const TMP_BASE: &str = "/tmp";

/// The socket path for `state_dir` (see the module docs), for display and
/// diagnostics only. It checks nothing, so never bind or connect with it:
/// use [`prepare_socket_path`].
#[cfg(windows)]
pub fn socket_path(state_dir: &Path) -> PathBuf {
    pipe_name(Kind::Main, state_dir, &user_name())
}

/// The socket path for `state_dir` (see the module docs), for display and
/// diagnostics only. It checks nothing, so never bind or connect with it:
/// use [`prepare_socket_path`].
#[cfg(not(windows))]
pub fn socket_path(state_dir: &Path) -> PathBuf {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    resolve_kind(
        Kind::Main,
        state_dir,
        runtime_dir.as_deref(),
        Path::new(TMP_BASE),
        euid(),
    )
    .path
}

/// The socket path to bind or connect to for `state_dir`. When it is the
/// `/tmp/vibed-<uid>` fallback, that directory is created (mode 0700) if
/// missing, and an existing one must be a real directory (not a symlink),
/// owned by us, with no group/other permissions; otherwise this errors
/// instead of trusting a socket another user could have planted. Creating
/// the directory from a client is deliberate: whoever creates it first owns
/// it, so it is safer for us to claim it than to leave the name free.
#[cfg(unix)]
pub fn prepare_socket_path(state_dir: &Path) -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    prepare(state_dir, runtime_dir.as_deref(), Path::new(TMP_BASE))
}

/// [`prepare_socket_path`] for the hook socket ([`HOOK_SOCKET_FILE`]).
#[cfg(unix)]
pub fn prepare_hook_socket_path(state_dir: &Path) -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    prepare_kind(
        Kind::Hooks,
        state_dir,
        runtime_dir.as_deref(),
        Path::new(TMP_BASE),
    )
}

/// Windows: the daemon's pipe name (nothing to prepare).
#[cfg(windows)]
pub fn prepare_socket_path(state_dir: &Path) -> Result<PathBuf> {
    Ok(pipe_name(Kind::Main, state_dir, &user_name()))
}

/// Windows: the hook pipe's name (nothing to prepare).
#[cfg(windows)]
pub fn prepare_hook_socket_path(state_dir: &Path) -> Result<PathBuf> {
    Ok(pipe_name(Kind::Hooks, state_dir, &user_name()))
}

/// Neither unix nor Windows: there is no local daemon.
#[cfg(not(any(unix, windows)))]
pub fn prepare_socket_path(_state_dir: &Path) -> Result<PathBuf> {
    Err(crate::error::ConfigError::Unsupported(
        "local daemon not supported on this platform; use --remote HOST".into(),
    ))
}

/// Neither unix nor Windows: there is no local daemon.
#[cfg(not(any(unix, windows)))]
pub fn prepare_hook_socket_path(state_dir: &Path) -> Result<PathBuf> {
    prepare_socket_path(state_dir)
}

/// The current user's name (`%USERNAME%`), for pipe names.
#[cfg(windows)]
fn user_name() -> String {
    std::env::var("USERNAME").unwrap_or_default()
}

/// `\\.\pipe\vibed-<user>-<hash>[-hooks]` for `state_dir`. The user name
/// keeps different accounts' daemons apart (the DACL does the securing);
/// it is reduced to characters that are safe in a pipe name.
#[cfg_attr(not(windows), allow(dead_code))]
fn pipe_name(kind: Kind, state_dir: &Path, user: &str) -> PathBuf {
    let abs = std::path::absolute(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let lower = abs.to_string_lossy().to_lowercase();
    let hash = fnv1a(OsStr::new(&lower));
    let user: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let user = if user.is_empty() { "user".into() } else { user };
    PathBuf::from(format!(
        r"\\.\pipe\vibed-{user}-{hash:016x}{}",
        kind.suffix()
    ))
}

#[cfg(unix)]
fn prepare(state_dir: &Path, runtime_dir: Option<&Path>, tmp_base: &Path) -> Result<PathBuf> {
    prepare_kind(Kind::Main, state_dir, runtime_dir, tmp_base)
}

#[cfg(unix)]
fn prepare_kind(
    kind: Kind,
    state_dir: &Path,
    runtime_dir: Option<&Path>,
    tmp_base: &Path,
) -> Result<PathBuf> {
    let r = resolve_kind(kind, state_dir, runtime_dir, tmp_base, euid());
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

#[cfg(test)]
fn resolve(state_dir: &Path, runtime_dir: Option<&Path>, tmp_base: &Path, uid: u32) -> Resolved {
    resolve_kind(Kind::Main, state_dir, runtime_dir, tmp_base, uid)
}

fn resolve_kind(
    kind: Kind,
    state_dir: &Path,
    runtime_dir: Option<&Path>,
    tmp_base: &Path,
    uid: u32,
) -> Resolved {
    let direct = state_dir.join(kind.file());
    if fits(&direct) {
        return Resolved {
            path: direct,
            private_dir: None,
        };
    }
    let abs = std::path::absolute(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let hash = format!("{:016x}", fnv1a(abs.as_os_str()));
    if let Some(rt) = runtime_dir.filter(|d| d.is_absolute()) {
        let p = rt.join(format!("vibed-{hash}{}.sock", kind.suffix()));
        if fits(&p) {
            return Resolved {
                path: p,
                private_dir: None,
            };
        }
    }
    let dir = tmp_base.join(format!("vibed-{uid}"));
    Resolved {
        path: dir.join(format!("{hash}{}.sock", kind.suffix())),
        private_dir: Some(dir),
    }
}

fn fits(p: &Path) -> bool {
    p.as_os_str().len() <= MAX_SOCKET_PATH
}

/// 64-bit FNV-1a: tiny and stable across builds (unlike `DefaultHasher`).
fn fnv1a(s: &OsStr) -> u64 {
    // Raw bytes on unix, so the hash (and thus the path) is unchanged there.
    s.as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

#[cfg(unix)]
fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Non-unix: only names the (never used) `/tmp` fallback dir.
#[cfg(not(any(unix, windows)))]
fn euid() -> u32 {
    0
}

/// Create `dir` with mode 0700 if missing; otherwise require that it is a
/// real directory (not a symlink), owned by us, with no group/other
/// permissions. An existing open directory is an error rather than being
/// tightened: something may already have been planted in it.
#[cfg(unix)]
fn ensure_private_owned_dir(dir: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != euid() || meta.permissions().mode() & 0o077 != 0 {
        return Err(crate::error::ConfigError::Invalid(format!(
            "{} must be a directory owned by uid {} with mode 0700; \
             remove it or set XDG_RUNTIME_DIR",
            dir.display(),
            euid()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod pipe_tests {
    use super::*;

    #[test]
    fn pipe_names_are_per_user_state_dir_and_kind() {
        let dir = Path::new("/home/u/.vibe");
        let main = pipe_name(Kind::Main, dir, "Ann Lee");
        let hooks = pipe_name(Kind::Hooks, dir, "Ann Lee");
        let s = main.to_str().unwrap();
        assert!(s.starts_with(r"\\.\pipe\vibed-Ann_Lee-"), "{s}");
        assert_eq!(s.len(), r"\\.\pipe\vibed-Ann_Lee-".len() + 16);
        assert_eq!(hooks.to_str().unwrap(), format!("{s}-hooks"));
        // Stable, and case-insensitive like Windows paths.
        assert_eq!(pipe_name(Kind::Main, dir, "Ann Lee"), main);
        assert_eq!(
            pipe_name(Kind::Main, Path::new("/HOME/U/.vibe"), "Ann Lee"),
            main
        );
        assert_ne!(
            pipe_name(Kind::Main, Path::new("/home/u/.vibe-dev"), "Ann Lee"),
            main
        );
        assert_ne!(pipe_name(Kind::Main, dir, "bob"), main);
        assert!(
            pipe_name(Kind::Main, dir, "")
                .to_str()
                .unwrap()
                .contains("vibed-user-")
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn t() -> &'static Path {
        Path::new(TMP_BASE)
    }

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
            t(),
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
        assert_eq!(resolve(&fit, None, t(), 1).path, fit.join(SOCKET_FILE));
        let over = PathBuf::from(format!("{}x", fit.display()));
        assert_ne!(resolve(&over, None, t(), 1).path, over.join(SOCKET_FILE));
    }

    #[test]
    fn long_state_dir_falls_back_to_runtime_dir_then_tmp() {
        let state = deep(200);
        let r = resolve(&state, Some(Path::new("/run/user/1000")), t(), 1000);
        let name = r.path.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(r.path.parent().unwrap(), Path::new("/run/user/1000"));
        assert!(
            name.starts_with("vibed-") && name.ends_with(".sock"),
            "{name}"
        );
        assert!(fits(&r.path));
        assert_eq!(r.private_dir, None);

        // Deterministic and specific to the state dir.
        assert_eq!(
            resolve(&state, Some(Path::new("/run/user/1000")), t(), 1000),
            r
        );
        let other = resolve(
            &state.join("x"),
            Some(Path::new("/run/user/1000")),
            t(),
            1000,
        );
        assert_ne!(other.path, r.path);

        for runtime in [None, Some(Path::new("relative")), Some(deep(150).as_path())] {
            let r = resolve(&state, runtime, t(), 1000);
            assert_eq!(r.private_dir.as_deref(), Some(Path::new("/tmp/vibed-1000")));
            assert!(r.path.starts_with("/tmp/vibed-1000/"));
            assert!(fits(&r.path));
        }
    }

    #[test]
    fn fallback_dir_is_created_0700_and_must_be_private_and_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let state = deep(200);
        let dir = tmp.path().join(format!("vibed-{}", euid()));
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // Fresh: created owner-only, socket inside it.
        let sock = prepare(&state, None, tmp.path()).unwrap();
        assert_eq!(sock.parent().unwrap(), dir);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(prepare(&state, None, tmp.path()).unwrap(), sock);

        // World-writable: refused, not silently tightened.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(prepare(&state, None, tmp.path()).is_err());
        assert_eq!(mode(&dir), 0o777);
        fs::remove_dir(&dir).unwrap();

        // A symlink in its place (e.g. planted by another user) is refused.
        let elsewhere = tmp.path().join("elsewhere");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&elsewhere)
            .unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        assert!(prepare(&state, None, tmp.path()).is_err());
        fs::remove_file(&dir).unwrap();

        // A plain file in its place is refused too.
        fs::write(&dir, "x").unwrap();
        assert!(prepare(&state, None, tmp.path()).is_err());
    }

    #[test]
    fn hook_socket_sits_next_to_the_main_one_with_distinct_fallbacks() {
        let short = Path::new("/home/u/.vibe");
        let r = resolve_kind(Kind::Hooks, short, None, t(), 1);
        assert_eq!(r.path, Path::new("/home/u/.vibe/hooks.sock"));
        let state = deep(200);
        for runtime in [Some(Path::new("/run/user/1000")), None] {
            let main = resolve_kind(Kind::Main, &state, runtime, t(), 1000);
            let hooks = resolve_kind(Kind::Hooks, &state, runtime, t(), 1000);
            assert_ne!(main.path, hooks.path);
            assert_eq!(main.path.parent(), hooks.path.parent());
            assert_eq!(main.private_dir, hooks.private_dir);
            assert!(fits(&hooks.path));
            let name = hooks.path.file_name().unwrap().to_str().unwrap();
            assert!(name.ends_with("-hooks.sock"), "{name}");
        }
    }

    /// A directory owned by someone else (root's `/`) is refused.
    #[test]
    fn foreign_owned_dir_is_refused() {
        if euid() == 0 {
            return; // root owns everything; nothing to check
        }
        assert!(ensure_private_owned_dir(Path::new("/")).is_err());
    }
}
