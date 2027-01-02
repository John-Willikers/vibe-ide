//! Connection targets and the command lines that reach `vibed` on them.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Which daemon a client talks to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// The daemon for `state_dir` on this machine.
    Local { state_dir: PathBuf },
    /// The daemon on an ssh host (anything `ssh` accepts, e.g. `user@box`
    /// or a `~/.ssh/config` alias).
    Remote { host: String },
    /// The daemon inside a WSL distro on this (Windows) computer, installed
    /// at `~/.vibe/bin/vibed` there like on an ssh host.
    Wsl { distro: String },
}

impl Target {
    /// Short description for the UI ("local", "devbox").
    pub fn label(&self) -> String {
        match self {
            Target::Local { .. } => "local".into(),
            Target::Remote { host } => host.clone(),
            Target::Wsl { distro } => format!("WSL: {distro}"),
        }
    }
}

/// Check a host typed by the user (or given with `--remote`): non-empty,
/// and nothing ssh could parse as an option.
pub fn validate_host(host: &str) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("Enter a host name.".into());
    }
    if host.starts_with('-') || host.chars().any(char::is_whitespace) {
        return Err(format!("Invalid host {host:?}."));
    }
    Ok(host.to_string())
}

/// The `vibed` binary to run locally, in order: the `--vibed` flag; a
/// `vibed` (`vibed.exe` on Windows) next to the current executable
/// (`exists` decides); else plain `vibed`, looked up on PATH when spawned.
pub fn resolve_vibed(
    flag: Option<&Path>,
    current_exe: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(p) = flag {
        return p.to_path_buf();
    }
    if let Some(sibling) = current_exe
        .and_then(Path::parent)
        .map(|dir| dir.join(format!("vibed{}", std::env::consts::EXE_SUFFIX)))
        .filter(|p| exists(p))
    {
        return sibling;
    }
    PathBuf::from("vibed")
}

/// The default remote folder (`~/.vibe`).
pub const DEFAULT_REMOTE_DIR: &str = ".vibe";
/// Env var: the remote folder (the GUI's `--remote-dir`).
pub const REMOTE_DIR_ENV: &str = "VIBE_REMOTE_DIR";

/// Whether `name` is a plain folder name under `~` (no `/`, no `..`).
pub fn valid_remote_dir(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// The remote folder holding vibed and its state: [`REMOTE_DIR_ENV`],
/// else `.vibe`.
pub fn remote_dir() -> String {
    std::env::var(REMOTE_DIR_ENV)
        .ok()
        .filter(|d| valid_remote_dir(d))
        .unwrap_or_else(|| DEFAULT_REMOTE_DIR.to_string())
}

/// The state dir of "This computer": `default` (`~/.vibe`) normally; for
/// a development build ([`is_dev_remote`]) the same folder name as on
/// servers (`~/.vibe-dev`), so it never stops or replaces the installed
/// app's local daemon.
pub fn local_state_dir(default: PathBuf) -> PathBuf {
    local_state_dir_for(default, &remote_dir())
}

fn local_state_dir_for(default: PathBuf, remote_dir: &str) -> PathBuf {
    match default.parent() {
        Some(home) if remote_dir != DEFAULT_REMOTE_DIR => home.join(remote_dir),
        _ => default,
    }
}

/// A development build talking to its own daemon (not `~/.vibe`).
pub fn is_dev_remote() -> bool {
    remote_dir() != DEFAULT_REMOTE_DIR
}

/// What a development build ([`is_dev_remote`]) adds to the names of
/// per-user things it must not share with the installed app (Jarvis's
/// pipe, folder, settings and log): `-dev`, else nothing.
pub fn dev_suffix() -> &'static str {
    dev_suffix_for(&remote_dir())
}

fn dev_suffix_for(remote_dir: &str) -> &'static str {
    if remote_dir == DEFAULT_REMOTE_DIR {
        ""
    } else {
        "-dev"
    }
}

/// Path of `vibed` on a remote host, relative to the remote shell's `~`.
pub fn remote_vibed() -> String {
    format!("~/{}/bin/vibed", remote_dir())
}

/// Env var: the ssh program to run instead of `ssh`.
pub const SSH_ENV: &str = "VIBE_SSH";

/// The ssh program: `$VIBE_SSH`, else `ssh`.
pub fn ssh_program() -> OsString {
    std::env::var_os(SSH_ENV)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "ssh".into())
}

/// Options for every ssh run: no tty (the protocol is binary), no password
/// prompts (fail fast instead of hanging: there is no terminal for them),
/// and a dead link noticed within about a minute.
pub const SSH_OPTIONS: [&str; 9] = [
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// The WSL launcher (on PATH: `C:\\Windows\\System32\\wsl.exe`).
pub const WSL_PROGRAM: &str = "wsl.exe";

/// argv running `script` with `sh` in WSL distro `distro`:
/// `wsl.exe -d DISTRO --exec sh -c '<script>'`.
pub fn wsl_argv(distro: &str, script: &str) -> Vec<OsString> {
    [WSL_PROGRAM, "-d", distro, "--exec", "sh", "-c", script]
        .map(OsString::from)
        .to_vec()
}

/// argv for bridging to a local daemon over stdio (starting it if needed).
pub fn local_attach_argv(vibed: &Path, state_dir: &Path) -> Vec<OsString> {
    vec![
        vibed.into(),
        "attach".into(),
        "--state-dir".into(),
        state_dir.into(),
    ]
}

/// argv for `vibed --version` (the local daemon's bundled build).
pub fn local_version_argv(vibed: &Path) -> Vec<OsString> {
    vec![vibed.into(), "--version".into()]
}

/// argv for stopping the local daemon of `state_dir` gracefully.
pub fn local_stop_argv(vibed: &Path, state_dir: &Path) -> Vec<OsString> {
    vec![
        vibed.into(),
        "stop".into(),
        "--state-dir".into(),
        state_dir.into(),
    ]
}

/// The `sh` script that bridges to the daemon in a WSL distro (`exec`, so
/// killing the bridge leaves no `sh` behind). `~` expands in `sh`.
pub fn wsl_attach_script() -> String {
    let mut script = format!("exec {}", remote_vibed());
    if is_dev_remote() {
        script.push_str(&format!(" --state-dir ~/{}", remote_dir()));
    }
    script.push_str(" attach");
    script
}

/// argv for bridging to the daemon in WSL distro `distro`:
/// `wsl.exe -d DISTRO --exec sh -c 'exec ~/.vibe/bin/vibed attach'`.
pub fn wsl_attach_argv(distro: &str) -> Vec<OsString> {
    wsl_argv(distro, &wsl_attach_script())
}

/// argv for bridging to a remote daemon over ssh, with [`SSH_OPTIONS`].
/// `--`: the host can never be parsed as an ssh option. The ssh program
/// is [`ssh_program`].
pub fn remote_attach_argv(host: &str) -> Vec<OsString> {
    remote_attach_argv_with(&ssh_program(), host)
}

/// [`remote_attach_argv`] with an explicit ssh program.
pub fn remote_attach_argv_with(ssh: &OsStr, host: &str) -> Vec<OsString> {
    let mut argv = vec![ssh.to_os_string()];
    argv.extend(SSH_OPTIONS.map(OsString::from));
    argv.extend(["--", host].map(OsString::from));
    argv.push(remote_vibed().into());
    if is_dev_remote() {
        argv.extend(["--state-dir".into(), format!("~/{}", remote_dir()).into()]);
    }
    argv.push("attach".into());
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_dev_remote_dir_gets_the_dev_suffix() {
        assert_eq!(dev_suffix_for(".vibe"), "");
        assert_eq!(dev_suffix_for(".vibe-dev"), "-dev");
        assert_eq!(dev_suffix_for(".vibe-test"), "-dev");
    }

    #[test]
    fn remote_dir_names_are_plain() {
        assert!(valid_remote_dir(".vibe-dev"));
        for bad in ["", ".", "..", "a/b", "../x", "a b", "~"] {
            assert!(!valid_remote_dir(bad), "{bad}");
        }
    }

    #[test]
    fn hosts_are_validated() {
        assert_eq!(validate_host(" me@box "), Ok("me@box".into()));
        for bad in ["-oProxyCommand=x", " ", "a b"] {
            assert!(validate_host(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn vibed_resolution_order() {
        let exe = Path::new("/opt/vibe/bin/vibe-gui");
        assert_eq!(
            resolve_vibed(Some(Path::new("/x/vibed")), Some(exe), |_| true),
            PathBuf::from("/x/vibed")
        );
        let sibling = PathBuf::from(format!(
            "/opt/vibe/bin/vibed{}",
            std::env::consts::EXE_SUFFIX
        ));
        assert_eq!(resolve_vibed(None, Some(exe), |p| p == sibling), sibling);
        assert_eq!(
            resolve_vibed(None, Some(exe), |_| false),
            PathBuf::from("vibed")
        );
        assert_eq!(resolve_vibed(None, None, |_| true), PathBuf::from("vibed"));
    }

    #[test]
    fn attach_argvs() {
        assert_eq!(
            local_attach_argv(Path::new("/b/vibed"), Path::new("/s")),
            ["/b/vibed", "attach", "--state-dir", "/s"].map(OsString::from)
        );
        assert_eq!(
            remote_attach_argv_with("ssh".as_ref(), "box"),
            [
                "ssh",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=15",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "box",
                "~/.vibe/bin/vibed",
                "attach"
            ]
            .map(OsString::from)
        );
        assert_eq!(
            local_stop_argv(
                Path::new("C:/Vibe/vibed.exe"),
                Path::new("C:/Users/me/.vibe")
            ),
            [
                "C:/Vibe/vibed.exe",
                "stop",
                "--state-dir",
                "C:/Users/me/.vibe"
            ]
            .map(OsString::from)
        );
        assert_eq!(
            local_version_argv(Path::new("vibed.exe")),
            ["vibed.exe", "--version"].map(OsString::from)
        );
        assert_eq!(
            wsl_attach_argv("Ubuntu"),
            [
                "wsl.exe",
                "-d",
                "Ubuntu",
                "--exec",
                "sh",
                "-c",
                "exec ~/.vibe/bin/vibed attach"
            ]
            .map(OsString::from)
        );
        assert_eq!(
            Target::Wsl {
                distro: "Ubuntu".into()
            }
            .label(),
            "WSL: Ubuntu"
        );
    }

    #[test]
    fn dev_builds_keep_their_own_local_state_dir() {
        let home = PathBuf::from("/home/u");
        assert_eq!(
            local_state_dir_for(home.join(".vibe"), DEFAULT_REMOTE_DIR),
            home.join(".vibe")
        );
        assert_eq!(
            local_state_dir_for(home.join(".vibe"), ".vibe-dev"),
            home.join(".vibe-dev")
        );
    }
}
