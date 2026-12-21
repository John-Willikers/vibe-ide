//! The `PATH` agents run with.
//!
//! A daemon started by a non-interactive `ssh host vibed attach` gets sshd's
//! minimal environment: on Ubuntu `~/.bashrc` returns early for
//! non-interactive shells and `~/.profile` (which adds `~/.local/bin`, where
//! `claude` usually lives) is never read. Like VS Code Remote, vibed asks the
//! user's login shell for its `PATH` once at startup ([`resolve_agent_path`])
//! and gives that to every agent, both to find the agent binary
//! ([`find_in_path`]) and in the agent's environment.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Variables a running Claude Code sets for the processes it starts. A
/// daemon launched from a Claude Code terminal inherits them, and an agent
/// that sees them believes it is a child session: among other things it
/// then doesn't save its transcript, so it can't be resumed. Agents never
/// get them.
pub const PARENT_SESSION_ENV: [&str; 10] = [
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_PID",
];

/// How long the login shell gets to print its `PATH`.
pub const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// The `PATH` for agents: the login shell's entries first, then the
/// daemon's own, then common user bin dirs that exist, and always
/// `~/.local/bin` (where Claude Code's installer puts it, so a Claude
/// installed after the daemon started is found). Falls back to the
/// daemon's `PATH` alone if the login shell fails.
pub fn resolve_agent_path() -> OsString {
    let login = login_shell_path(LOGIN_SHELL_TIMEOUT);
    let own = std::env::var_os("PATH");
    let local_bin = local_bin_dir();
    let extras: Vec<PathBuf> = common_bin_dirs()
        .into_iter()
        .filter(|d| d.is_dir() || Some(d) == local_bin.as_ref())
        .collect();
    merge_paths(login.as_deref(), own.as_deref(), &extras)
}

/// `$SHELL -l -c 'printf "%s" "$PATH"'` (`/bin/bash`, then `/bin/sh`, when
/// `$SHELL` is unset), stderr ignored, killed after `timeout`. Only the last
/// non-empty line of the output counts (a chatty `~/.profile` may print
/// before it), and it must look like a `PATH`: absolute entries only.
pub fn login_shell_path(timeout: Duration) -> Option<OsString> {
    let shell = std::env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["/bin/bash", "/bin/sh"]
                .into_iter()
                .find(|s| Path::new(s).exists())
                .map(OsString::from)
        })?;
    let output = run_with_timeout(
        Command::new(shell).args(["-l", "-c", r#"printf "%s" "$PATH""#]),
        timeout,
    )?;
    parse_shell_output(&output)
}

/// Runs `cmd` with stdin closed and stderr discarded; its stdout if it
/// exits successfully within `timeout`.
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Read on a thread so a shell writing more than a pipe buffer can't
    // deadlock against our wait.
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                // A background job may still hold the pipe; don't join.
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    // The shell exited; a leftover background job could keep stdout open,
    // so give the reader only a short grace.
    let grace = Instant::now() + Duration::from_millis(500);
    while !reader.is_finished() {
        if Instant::now() >= grace {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
    reader.join().ok()
}

/// The last non-empty line, whitespace-trimmed, if every `:`-separated
/// entry is an absolute path.
fn parse_shell_output(output: &[u8]) -> Option<OsString> {
    let text = std::str::from_utf8(output).ok()?;
    let line = text.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let valid = line
        .split(':')
        .all(|e| e.is_empty() || (e.starts_with('/') && !e.contains('\0')));
    (valid && line.contains('/')).then(|| OsString::from(line))
}

/// `login` entries, then `own` entries not already present, then `extras`
/// not already present. Empty entries are dropped (they mean "the current
/// directory", which an agent should never search).
pub fn merge_paths(login: Option<&OsStr>, own: Option<&OsStr>, extras: &[PathBuf]) -> OsString {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };
    for list in [login, own].into_iter().flatten() {
        std::env::split_paths(list).for_each(&mut push);
    }
    extras.iter().cloned().for_each(&mut push);
    std::env::join_paths(out).unwrap_or_default()
}

/// `~/.local/bin`, Claude Code's install dir.
pub fn local_bin_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".local/bin"))
}

/// Common per-user bin dirs (existing or not): `~/.local/bin`,
/// `~/.cargo/bin`, `~/bin`, `/usr/local/bin`, `/opt/homebrew/bin` and nvm's
/// default node.
pub fn common_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    if let Some(home) = &home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join("bin"));
    }
    dirs.push("/usr/local/bin".into());
    dirs.push("/opt/homebrew/bin".into());
    if let Some(nvm) = home.as_deref().and_then(nvm_default_bin) {
        dirs.push(nvm);
    }
    dirs
}

/// `~/.nvm/versions/node/<v>/bin` for the version `~/.nvm/alias/default`
/// names: an exact version (`v22.1.0`) or a prefix (`22`, `22.1`), the
/// newest match winning. Aliases like `lts/*` or `node` aren't followed.
fn nvm_default_bin(home: &Path) -> Option<PathBuf> {
    let nvm = home.join(".nvm");
    let alias = std::fs::read_to_string(nvm.join("alias/default")).ok()?;
    let want = alias.trim().trim_start_matches('v');
    if want.is_empty() || !want.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let versions = nvm.join("versions/node");
    let best = std::fs::read_dir(&versions)
        .ok()?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| {
            let v = name.trim_start_matches('v');
            v == want || v.starts_with(&format!("{want}."))
        })
        .max_by_key(|name| {
            name.trim_start_matches('v')
                .split('.')
                .map(|p| p.parse::<u64>().unwrap_or(0))
                .collect::<Vec<_>>()
        })?;
    Some(versions.join(best).join("bin"))
}

/// The first executable `command` in `path`. A command containing `/` is
/// returned as is (relative ones resolve against the agent's cwd).
pub fn find_in_path(command: &str, path: &OsStr) -> Option<PathBuf> {
    if command.contains('/') {
        return Some(PathBuf::from(command));
    }
    if command.is_empty() {
        return None;
    }
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(command))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    #[test]
    fn merge_puts_login_first_and_dedups() {
        let merged = merge_paths(
            os("/home/u/.local/bin:/usr/bin:/bin"),
            os("/usr/bin:/sbin:/bin"),
            &[PathBuf::from("/home/u/.cargo/bin"), PathBuf::from("/sbin")],
        );
        assert_eq!(
            merged,
            OsString::from("/home/u/.local/bin:/usr/bin:/bin:/sbin:/home/u/.cargo/bin")
        );
    }

    #[test]
    fn merge_without_login_uses_own_and_drops_empty_entries() {
        let merged = merge_paths(None, os("/usr/bin::/bin:"), &[]);
        assert_eq!(merged, OsString::from("/usr/bin:/bin"));
        assert_eq!(merge_paths(None, None, &[]), OsString::new());
    }

    #[test]
    fn shell_output_takes_last_line_and_rejects_garbage() {
        assert_eq!(
            parse_shell_output(b"Welcome!\n/a/bin:/usr/bin  \n"),
            Some(OsString::from("/a/bin:/usr/bin"))
        );
        assert_eq!(parse_shell_output(b"not a path"), None);
        assert_eq!(parse_shell_output(b"/usr/bin:relative/bin"), None);
        assert_eq!(parse_shell_output(b""), None);
        assert_eq!(parse_shell_output(b"\xff\xfe"), None);
    }

    #[test]
    fn login_shell_reports_a_path() {
        // Whatever the machine's shell is, it must answer with a PATH.
        let path = login_shell_path(LOGIN_SHELL_TIMEOUT).expect("login shell PATH");
        assert!(std::env::split_paths(&path).count() > 0);
    }

    #[test]
    fn timeout_kills_a_hanging_command() {
        let start = Instant::now();
        let out = run_with_timeout(
            Command::new("sh").args(["-c", "sleep 10"]),
            Duration::from_millis(200),
        );
        assert!(out.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn find_in_path_finds_executables_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("tool");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("plain"), "").unwrap();
        let path = std::env::join_paths(["/nonexistent", dir.path().to_str().unwrap()]).unwrap();
        assert_eq!(find_in_path("tool", &path), Some(exe));
        assert_eq!(find_in_path("plain", &path), None);
        assert_eq!(find_in_path("missing", &path), None);
        assert_eq!(
            find_in_path("./rel/x", &path),
            Some(PathBuf::from("./rel/x"))
        );
    }

    #[test]
    fn nvm_default_picks_newest_matching_version() {
        let home = tempfile::tempdir().unwrap();
        let nvm = home.path().join(".nvm");
        for v in ["v20.1.0", "v22.1.0", "v22.10.2", "v22.9.0"] {
            std::fs::create_dir_all(nvm.join("versions/node").join(v).join("bin")).unwrap();
        }
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "22\n").unwrap();
        assert_eq!(
            nvm_default_bin(home.path()),
            Some(nvm.join("versions/node/v22.10.2/bin"))
        );
        std::fs::write(nvm.join("alias/default"), "lts/*\n").unwrap();
        assert_eq!(nvm_default_bin(home.path()), None);
    }
}
