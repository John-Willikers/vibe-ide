//! The `PATH` agents run with.
//!
//! A daemon started by a non-interactive `ssh host vibed attach` gets sshd's
//! minimal environment: on Ubuntu `~/.bashrc` returns early for
//! non-interactive shells and `~/.profile` (which adds `~/.local/bin`, where
//! `claude` usually lives) is never read. Like VS Code Remote, vibed asks the
//! user's login shell for its `PATH` once at startup ([`resolve_agent_path`])
//! and gives that to every agent, both to find the agent binary
//! ([`find_in_path`]) and in the agent's environment.
//!
//! Windows has no login shell: the daemon's own `PATH` is merged with the
//! user's and the system's `Path` from the registry, so tools installed
//! after the GUI started (`winget install GitHub.cli`) are found anyway.
//! Executables are looked up with `PATHEXT` (`claude.exe`, `npx.cmd`).

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Variables a running Claude Code sets for the processes it starts. A
/// daemon launched from a Claude Code terminal inherits them, and an agent
/// that sees them believes it is a child session: among other things it
/// then doesn't save its transcript, so it can't be resumed. Likewise a
/// daemon started inside a Vibe session must not hand that session's hook
/// socket and token to its own agents (those get their own, or none).
/// Agents never get them.
pub const PARENT_SESSION_ENV: [&str; 12] = [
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
    "VIBE_HOOK_SOCK",
    "VIBE_HOOK_TOKEN",
];

/// How long the login shell gets to print its `PATH`.
pub const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// The `PATH` for agents: the login shell's entries first, then the
/// daemon's own, then common user bin dirs that exist, and always
/// `~/.local/bin` (where Claude Code's installer puts it, so a Claude
/// installed after the daemon started is found). Falls back to the
/// daemon's `PATH` alone if the login shell fails.
pub fn resolve_agent_path() -> OsString {
    #[cfg(unix)]
    let login = login_shell_path(LOGIN_SHELL_TIMEOUT);
    #[cfg(windows)]
    let login = registry_path();
    let own = std::env::var_os("PATH");
    let local_bin = local_bin_dir();
    let extras: Vec<PathBuf> = common_bin_dirs()
        .into_iter()
        // Windows: all of them, so a tool installed later (winget, the
        // Claude installer) is found without restarting the daemon.
        .filter(|d| cfg!(windows) || d.is_dir() || Some(d) == local_bin.as_ref())
        .collect();
    merge_paths(login.as_deref(), own.as_deref(), &extras)
}

/// The system's then the user's `Path` from the registry (environment
/// variables in them expanded), as Windows builds a new process's `PATH`.
#[cfg(windows)]
pub fn registry_path() -> Option<OsString> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let system = registry_string(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        "Path",
    );
    let user = registry_string(HKEY_CURRENT_USER, "Environment", "Path");
    let parts: Vec<OsString> = [system, user].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(OsStr::new(";")))
}

/// A `REG_SZ` / `REG_EXPAND_SZ` value (the latter expanded).
#[cfg(windows)]
fn registry_string(
    root: windows_sys::Win32::System::Registry::HKEY,
    key: &str,
    value: &str,
) -> Option<OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};
    let wide = |s: &str| -> Vec<u16> { OsStr::new(s).encode_wide().chain(Some(0)).collect() };
    let (key, value) = (wide(key), wide(value));
    let mut len = 0u32;
    // SAFETY: NUL-terminated names; first call only asks for the size.
    let rc = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` holds `len` bytes.
    let rc = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(OsString::from_wide(&buf[..end]))
}

/// `$SHELL -l -c 'printf "%s" "$PATH"'` (`/bin/bash`, then `/bin/sh`, when
/// `$SHELL` is unset), stderr ignored, killed after `timeout`. Only the last
/// non-empty line of the output counts (a chatty `~/.profile` may print
/// before it), and it must look like a `PATH`: absolute entries only.
#[cfg(unix)]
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

/// How long `<program> --help` may take (see [`supports_flag`]).
pub const HELP_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether `program --help` lists `flag`. Asked once per binary (path,
/// size and mtime: an update asks again). When the help can't be read the
/// answer is yes, so a working agent never loses a flag over a hiccup, and
/// it is asked again next time.
pub fn supports_flag(program: &Path, flag: &str) -> bool {
    let help = ask_once(program, "--help", || {
        run_with_timeout(Command::new(program).arg("--help"), HELP_TIMEOUT)
    });
    help.is_none_or(|h| help_lists(&h, flag))
}

/// The value [`accepts_hidden_flag`] passes to see the flag refused.
const PROBE_VALUE: &str = "vibe-probe";

/// Whether `program` knows `flag`, an option taking a value that `--help`
/// doesn't list (Claude Code's `--thinking-display`). It runs
/// `program <flag> vibe-probe -p`, which a Claude Code knowing the flag
/// refuses with "argument 'vibe-probe' is invalid" and one that doesn't
/// with "unknown option"; neither starts a conversation. Asked once per
/// binary, like [`supports_flag`], but when the answer can't be read it is
/// no: passing an unknown flag would stop the agent from starting.
pub fn accepts_hidden_flag(program: &Path, flag: &str) -> bool {
    let out = ask_once(program, flag, || {
        run_stderr_with_timeout(
            Command::new(program).args([flag, PROBE_VALUE, "-p"]),
            HELP_TIMEOUT,
        )
    });
    out.is_some_and(|o| refuses_value(&o, PROBE_VALUE))
}

/// Whether `stderr` refuses `value` as an option's argument (the flag
/// exists) rather than the option itself.
fn refuses_value(stderr: &str, value: &str) -> bool {
    stderr.contains(&format!("argument '{value}' is invalid"))
}

/// `ask()`'s output for `program` and `question`, run once per binary
/// (path, size and mtime) and cached while it answers; `None` (not cached)
/// when it didn't.
fn ask_once(
    program: &Path,
    question: &str,
    ask: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    type Key = (PathBuf, u64, Option<std::time::SystemTime>, String);
    static ANSWERS: OnceLock<Mutex<HashMap<Key, String>>> = OnceLock::new();
    let meta = std::fs::metadata(program).ok();
    let key = (
        program.to_path_buf(),
        meta.as_ref().map_or(0, |m| m.len()),
        meta.and_then(|m| m.modified().ok()),
        question.to_string(),
    );
    let cache = ANSWERS.get_or_init(Default::default);
    let cached = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    cached.or_else(|| {
        let out = String::from_utf8_lossy(&ask()?).into_owned();
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, out.clone());
        Some(out)
    })
}

/// Whether help text `help` lists `flag` as an option (not as part of a
/// longer one).
fn help_lists(help: &str, flag: &str) -> bool {
    help.match_indices(flag).any(|(i, _)| {
        let after = help[i + flag.len()..].chars().next();
        !matches!(after, Some(c) if c.is_alphanumeric() || c == '-')
    })
}

/// Runs `cmd` with stdin closed and stderr discarded; its stdout if it
/// exits successfully within `timeout`.
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    let (status, out) = run_capturing(cmd, timeout, false)?;
    status.success().then_some(out)
}

/// Runs `cmd` with stdin closed and stdout discarded; its stderr if it
/// exits within `timeout`, whatever its exit status.
fn run_stderr_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    run_capturing(cmd, timeout, true).map(|(_, err)| err)
}

/// Runs `cmd` with stdin closed, capturing stdout (or stderr when
/// `stderr`) and discarding the other; its exit status and the captured
/// output if it exits within `timeout`.
fn run_capturing(
    cmd: &mut Command,
    timeout: Duration,
    stderr: bool,
) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    let (out, err) = if stderr {
        (Stdio::null(), Stdio::piped())
    } else {
        (Stdio::piped(), Stdio::null())
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .ok()?;
    let mut pipe: Box<dyn Read + Send> = if stderr {
        Box::new(child.stderr.take()?)
    } else {
        Box::new(child.stdout.take()?)
    };
    // Read on a thread so a shell writing more than a pipe buffer can't
    // deadlock against our wait.
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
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
    // The process exited; a leftover background job could keep the pipe
    // open, so give the reader only a short grace.
    let grace = Instant::now() + Duration::from_millis(500);
    while !reader.is_finished() {
        if Instant::now() >= grace {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
    reader.join().ok().map(|buf| (status, buf))
}

/// The last non-empty line, whitespace-trimmed, if every `:`-separated
/// entry is an absolute path.
#[cfg_attr(not(unix), allow(dead_code))]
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

/// The home dir: `$HOME` (`%USERPROFILE%` on Windows).
fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `~/.local/bin`, Claude Code's install dir (on Windows too).
pub fn local_bin_dir() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".local").join("bin"))
}

/// Common per-user bin dirs (existing or not): `~/.local/bin`,
/// `~/.cargo/bin`, `~/bin`, `/usr/local/bin`, `/opt/homebrew/bin` and nvm's
/// default node. On Windows: `~\.local\bin`, `~\.cargo\bin`, npm's global
/// dir and the default install dirs of Git, GitHub CLI and Docker Desktop.
#[cfg(windows)]
pub fn common_bin_dirs() -> Vec<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut dirs = Vec::new();
    if let Some(home) = home_dir() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".cargo").join("bin"));
    }
    if let Some(appdata) = var("APPDATA") {
        dirs.push(appdata.join("npm"));
    }
    if let Some(pf) = var("ProgramFiles") {
        dirs.push(pf.join("Git").join("cmd"));
        dirs.push(pf.join("GitHub CLI"));
        dirs.push(pf.join("nodejs"));
        dirs.push(
            pf.join("Docker")
                .join("Docker")
                .join("resources")
                .join("bin"),
        );
    }
    dirs
}

/// Common per-user bin dirs (existing or not): `~/.local/bin`,
/// `~/.cargo/bin`, `~/bin`, `/usr/local/bin`, `/opt/homebrew/bin` and nvm's
/// default node.
#[cfg(not(windows))]
pub fn common_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = home_dir();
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
#[cfg_attr(windows, allow(dead_code))]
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

/// The first executable `command` in `path`. A command containing `/`
/// (or `\\` on Windows) is returned as is (relative ones resolve against
/// the agent's cwd). On Windows a command without one of `PATHEXT`'s
/// extensions is looked up with each of them (`npx` -> `npx.cmd`).
pub fn find_in_path(command: &str, path: &OsStr) -> Option<PathBuf> {
    let pathext = cfg!(windows).then(|| {
        std::env::var("PATHEXT")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_PATHEXT.into())
    });
    find_in_path_with(command, path, pathext.as_deref())
}

/// Where [`find_command`] looks: `agent_path`, then [`common_bin_dirs`]
/// (existing or not), then on Windows the registry `Path` read afresh, so
/// a tool installed after the daemon started is found without a restart.
/// Duplicates and empty entries are dropped.
pub fn command_search_path(agent_path: &OsStr) -> OsString {
    #[allow(unused_mut)]
    let mut extras = common_bin_dirs();
    #[cfg(windows)]
    if let Some(fresh) = registry_path() {
        extras.extend(std::env::split_paths(&fresh));
    }
    search_path_with(agent_path, &extras)
}

/// `agent_path`, then `extras` not already in it.
fn search_path_with(agent_path: &OsStr, extras: &[PathBuf]) -> OsString {
    merge_paths(Some(agent_path), None, extras)
}

/// `command` looked up in [`command_search_path`]`(agent_path)`: how
/// sessions, Claude config (MCP servers, plugins, marketplaces) and the
/// Setup page all find a tool, so they agree on what is installed.
pub fn find_command(command: &str, agent_path: &OsStr) -> Option<PathBuf> {
    find_in_path(command, &command_search_path(agent_path))
}

/// Windows' default `PATHEXT`.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// [`find_in_path`] with an explicit `PATHEXT` (`None`: unix rules).
fn find_in_path_with(command: &str, path: &OsStr, pathext: Option<&str>) -> Option<PathBuf> {
    let is_path = command.contains('/') || (pathext.is_some() && command.contains('\\'));
    if is_path {
        return Some(PathBuf::from(command));
    }
    if command.is_empty() {
        return None;
    }
    let names = candidates(command, pathext);
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|p| is_executable(p, pathext.is_some()))
}

/// File names `command` may have: itself on unix; on Windows itself if it
/// already ends in a `PATHEXT` extension, else itself with each extension
/// (a bare `claude` next to `claude.cmd` is npm's shell script, which
/// Windows can't run).
fn candidates(command: &str, pathext: Option<&str>) -> Vec<String> {
    let Some(pathext) = pathext else {
        return vec![command.to_string()];
    };
    let exts: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .collect();
    let lower = command.to_ascii_lowercase();
    if exts
        .iter()
        .any(|e| lower.ends_with(&e.to_ascii_lowercase()))
    {
        return vec![command.to_string()];
    }
    exts.iter()
        .map(|e| format!("{command}{}", e.to_ascii_lowercase()))
        .collect()
}

/// A regular file we may execute (Windows: any file; the extension decides).
pub fn is_executable(p: &Path, windows: bool) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if windows {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn os(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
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
    fn help_lists_whole_flags_only() {
        let help = "  --verbose   more\n  --forward-subagent-text   Forward subagent text\n";
        assert!(help_lists(help, "--forward-subagent-text"));
        assert!(help_lists(help, "--verbose"));
        assert!(!help_lists(help, "--forward-subagent"));
        assert!(!help_lists(help, "--replay-user-messages"));
    }

    #[cfg(unix)]
    #[test]
    fn supports_flag_asks_the_program_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("agent");
        let count = dir.path().join("count");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho x >> {}\necho '  --new-flag  yes'\n",
                count.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A script just written can fail to exec while another test's fork
        // still holds it open (ETXTBSY); that is not cached, so retry.
        let deadline = Instant::now() + Duration::from_secs(5);
        while supports_flag(&exe, "--other-flag") {
            assert!(Instant::now() < deadline, "--help never answered");
            thread::sleep(Duration::from_millis(20));
        }
        let asked = std::fs::read_to_string(&count).unwrap().lines().count();
        // Cached from now on.
        assert!(supports_flag(&exe, "--new-flag"));
        assert!(!supports_flag(&exe, "--other-flag"));
        assert_eq!(
            std::fs::read_to_string(&count).unwrap().lines().count(),
            asked
        );
        // Help that can't be read: keep the flag.
        assert!(supports_flag(&dir.path().join("missing"), "--other-flag"));
    }

    #[test]
    fn refuses_value_only_when_the_flag_exists() {
        let known = "error: option '--thinking-display <display>' argument 'vibe-probe' \
                     is invalid. Allowed choices are summarized, omitted, highlights.";
        assert!(refuses_value(known, "vibe-probe"));
        assert!(!refuses_value(
            "error: unknown option '--thinking-display'",
            "vibe-probe"
        ));
        assert!(!refuses_value("", "vibe-probe"));
    }

    #[cfg(unix)]
    #[test]
    fn accepts_hidden_flag_reads_the_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("agent");
        std::fs::write(
            &exe,
            "#!/bin/sh\nif [ \"$1\" = --known ]; then\n  \
             echo \"error: option '--known <v>' argument '$2' is invalid.\" >&2\nelse\n  \
             echo \"error: unknown option '$1'\" >&2\nfi\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // See supports_flag_asks_the_program_once (ETXTBSY isn't cached).
        let deadline = Instant::now() + Duration::from_secs(5);
        while !accepts_hidden_flag(&exe, "--known") {
            assert!(Instant::now() < deadline, "the probe never answered");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!accepts_hidden_flag(&exe, "--unknown"));
        // A program that can't be run: leave the flag out.
        assert!(!accepts_hidden_flag(&dir.path().join("missing"), "--known"));
    }

    #[test]
    fn pathext_candidates() {
        assert_eq!(candidates("claude", None), ["claude"]);
        assert_eq!(
            candidates("npx", Some(".COM;.EXE;;.BAT;.CMD;bogus")),
            ["npx.com", "npx.exe", "npx.bat", "npx.cmd"]
        );
        assert_eq!(candidates("gh.EXE", Some(".COM;.EXE")), ["gh.EXE"]);
        assert_eq!(candidates("x.tar", Some(".EXE")), ["x.tar.exe"]);
    }

    #[test]
    fn find_in_path_with_pathext() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("npx.cmd"), "").unwrap();
        std::fs::write(dir.path().join("npx"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.path().join("gh.exe"), "").unwrap();
        let path = std::env::join_paths(["/nonexistent", dir.path().to_str().unwrap()]).unwrap();
        let ext = Some(DEFAULT_PATHEXT);
        assert_eq!(
            find_in_path_with("npx", &path, ext),
            Some(dir.path().join("npx.cmd"))
        );
        assert_eq!(
            find_in_path_with("gh", &path, ext),
            Some(dir.path().join("gh.exe"))
        );
        assert_eq!(find_in_path_with("missing", &path, ext), None);
        assert_eq!(
            find_in_path_with(r"C:\tools\x.exe", &path, ext),
            Some(PathBuf::from(r"C:\tools\x.exe"))
        );
    }

    #[test]
    fn search_path_adds_bin_dirs_after_the_agent_path() {
        let bin = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        // Installed by hand into a common bin dir the agent PATH lacks.
        std::fs::write(bin.path().join("claude.exe"), "").unwrap();
        let agent = std::env::join_paths([elsewhere.path()]).unwrap();
        let path = search_path_with(&agent, &[bin.path().to_path_buf()]);
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [elsewhere.path(), bin.path()]
        );
        assert_eq!(
            find_in_path_with("claude", &path, Some(DEFAULT_PATHEXT)),
            Some(bin.path().join("claude.exe"))
        );
        // On neither: not found.
        let only_agent = search_path_with(&agent, &[]);
        assert_eq!(
            find_in_path_with("claude", &only_agent, Some(DEFAULT_PATHEXT)),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn find_command_searches_common_bin_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let exe = bin.path().join("claude");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = search_path_with(OsStr::new("/nonexistent"), &[bin.path().to_path_buf()]);
        assert_eq!(find_in_path("claude", &path), Some(exe));
        // The real lookup always includes the common dirs.
        let real = command_search_path(OsStr::new("/nonexistent"));
        let dirs: Vec<PathBuf> = std::env::split_paths(&real).collect();
        assert_eq!(dirs[0], PathBuf::from("/nonexistent"));
        for d in common_bin_dirs() {
            assert!(dirs.contains(&d), "{} missing", d.display());
        }
        assert_eq!(
            find_command("vibe-surely-not-installed", OsStr::new("/nonexistent")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_reports_a_path() {
        // Whatever the machine's shell is, it must answer with a PATH.
        let path = login_shell_path(LOGIN_SHELL_TIMEOUT).expect("login shell PATH");
        assert!(std::env::split_paths(&path).count() > 0);
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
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
