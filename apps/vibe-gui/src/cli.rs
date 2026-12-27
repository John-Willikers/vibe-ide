//! Command line, connection targets and how to reach `vibed`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::Parser;

/// `vibe-gui [--state-dir DIR] [--remote HOST] [--vibed PATH]`. Without
/// `--remote` or `--state-dir` the GUI opens on the host picker.
#[derive(Debug, Clone, Parser)]
#[command(name = "vibe-gui", version, about = "Vibe IDE")]
pub struct Cli {
    /// Local daemon state directory (vibed.sock, config.toml). Default: ~/.vibe
    #[arg(long, value_name = "DIR", conflicts_with = "remote")]
    pub state_dir: Option<PathBuf>,

    /// Connect to the daemon on HOST over ssh (`ssh -T -o BatchMode=yes --
    /// HOST ~/.vibe/bin/vibed attach`). HOST is anything ssh accepts:
    /// `user@box`, or a Host alias from your ssh config (~/.ssh/config;
    /// on Windows C:\Users\<you>\.ssh\config), the same name you use
    /// with VS Code Remote-SSH. Needs key-based auth (no password prompts;
    /// a password-only host is offered key setup when the connect fails).
    #[arg(long, value_name = "HOST")]
    pub remote: Option<String>,

    /// The local `vibed` binary used to start the daemon. Default: next to
    /// this executable, else `vibed` on PATH.
    #[arg(long, value_name = "PATH")]
    pub vibed: Option<PathBuf>,

    /// The folder under the server's home holding vibed and its state.
    /// Default `.vibe`. A development build (e.g. started by Run) uses its
    /// own, like `.vibe-dev`, so it installs and talks to its own daemon and
    /// never replaces the real one. "This computer" then uses `~/<NAME>` as
    /// its state dir too. Same as VIBE_REMOTE_DIR.
    #[arg(long, value_name = "NAME")]
    pub remote_dir: Option<String>,

    /// Windows: write logs to the terminal that started vibe-gui instead of
    /// %LOCALAPPDATA%\Vibe IDE\logs\vibe-gui.log (same as
    /// VIBE_GUI_CONSOLE=1). Read in main before parsing; no effect elsewhere.
    #[arg(long)]
    pub console: bool,

    /// Dev only: open a window with a sample page in the HTML viewer
    /// (src/html_demo.rs) instead of the app.
    #[arg(long, hide = true)]
    pub html_demo: bool,
}

/// Which daemon the GUI talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl Cli {
    /// The connection target given on the command line: `--remote HOST`,
    /// or a local daemon with `--state-dir DIR`. `None` without either:
    /// the GUI shows the host picker.
    pub fn target(&self) -> anyhow::Result<Option<Target>> {
        if let Some(host) = &self.remote {
            let host = crate::logic::hosts::validate_host(host)
                .map_err(|e| anyhow::anyhow!("--remote: {e}"))?;
            return Ok(Some(Target::Remote { host }));
        }
        Ok(self
            .state_dir
            .clone()
            .map(|state_dir| Target::Local { state_dir }))
    }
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
/// Env var: the remote folder (see [`Cli::remote_dir`]).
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

/// The remote folder holding vibed and its state: `--remote-dir` (set into
/// [`REMOTE_DIR_ENV`] by main), else `.vibe`.
pub fn remote_dir() -> String {
    std::env::var(REMOTE_DIR_ENV)
        .ok()
        .filter(|d| valid_remote_dir(d))
        .unwrap_or_else(|| DEFAULT_REMOTE_DIR.to_string())
}

/// Where a host picker choice connects to.
pub fn target_of(choice: &crate::settings::HostChoice) -> anyhow::Result<Target> {
    use crate::settings::HostChoice;
    Ok(match choice {
        HostChoice::Remote(host) => Target::Remote { host: host.clone() },
        HostChoice::Wsl(distro) => Target::Wsl {
            distro: distro.clone(),
        },
        HostChoice::Local => Target::Local {
            state_dir: local_state_dir(vibe_config::Config::default_state_dir()?),
        },
    })
}

/// The state dir of "This computer": `default` (`~/.vibe`) normally; for
/// a development build ([`is_dev_remote`]) the same folder name as on
/// servers (`~/.vibe-dev`), so it never stops or replaces the installed
/// app's local daemon.
pub fn local_state_dir(default: std::path::PathBuf) -> std::path::PathBuf {
    local_state_dir_for(default, &remote_dir())
}

fn local_state_dir_for(default: std::path::PathBuf, remote_dir: &str) -> std::path::PathBuf {
    match default.parent() {
        Some(home) if remote_dir != DEFAULT_REMOTE_DIR => home.join(remote_dir),
        _ => default,
    }
}

/// A development build talking to its own daemon (not `~/.vibe`).
pub fn is_dev_remote() -> bool {
    remote_dir() != DEFAULT_REMOTE_DIR
}

/// Path of `vibed` on a remote host, relative to the remote shell's `~`.
pub fn remote_vibed() -> String {
    format!("~/{}/bin/vibed", remote_dir())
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
    crate::bootstrap::WslShell::new(distro).argv(&wsl_attach_script())
}

/// argv for bridging to a remote daemon over ssh, with
/// [`crate::bootstrap::SSH_OPTIONS`]. `-T`: no tty, the
/// protocol is binary. `BatchMode`: the GUI has no terminal for password
/// prompts, so fail fast instead of hanging (use keys / an ssh agent).
/// `--`: the host can never be parsed as an ssh option.
/// The ssh program is `$VIBE_SSH` or `ssh` ([`crate::bootstrap::ssh_program`]).
pub fn remote_attach_argv(host: &str) -> Vec<OsString> {
    remote_attach_argv_with(&crate::bootstrap::ssh_program(), host)
}

/// [`remote_attach_argv`] with an explicit ssh program.
pub fn remote_attach_argv_with(ssh: &std::ffi::OsStr, host: &str) -> Vec<OsString> {
    let mut argv = vec![ssh.to_os_string()];
    argv.extend(crate::bootstrap::SSH_OPTIONS.map(OsString::from));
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
    fn remote_dir_names_are_plain() {
        assert!(valid_remote_dir(".vibe-dev"));
        for bad in ["", ".", "..", "a/b", "../x", "a b", "~"] {
            assert!(!valid_remote_dir(bad), "{bad}");
        }
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("vibe-gui").chain(args.iter().copied()))
    }

    #[test]
    fn no_args_means_the_host_picker() {
        assert_eq!(parse(&[]).unwrap().target().unwrap(), None);
        assert_eq!(
            parse(&["--vibed", "/x/vibed"]).unwrap().target().unwrap(),
            None
        );
    }

    #[test]
    fn state_dir_flag_is_a_local_target() {
        let t = parse(&["--state-dir", "/tmp/s"])
            .unwrap()
            .target()
            .unwrap()
            .unwrap();
        assert_eq!(
            t,
            Target::Local {
                state_dir: "/tmp/s".into()
            }
        );
        assert_eq!(t.label(), "local");
    }

    #[test]
    fn remote_flag_gives_remote_target() {
        let t = parse(&["--remote", "me@devbox"])
            .unwrap()
            .target()
            .unwrap()
            .unwrap();
        assert_eq!(
            t,
            Target::Remote {
                host: "me@devbox".into()
            }
        );
        assert_eq!(t.label(), "me@devbox");
    }

    #[test]
    fn remote_rejects_option_like_or_empty_hosts() {
        for bad in ["-oProxyCommand=x", " ", "a b"] {
            let cli = parse(&[&format!("--remote={bad}")]).unwrap();
            assert!(cli.target().is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn remote_and_state_dir_conflict() {
        assert!(parse(&["--remote", "h", "--state-dir", "/x"]).is_err());
    }

    #[test]
    fn html_demo_flag_is_off_by_default() {
        assert!(!parse(&[]).unwrap().html_demo);
        assert!(parse(&["--html-demo"]).unwrap().html_demo);
    }

    #[test]
    fn vibed_flag_parses() {
        let cli = parse(&["--vibed", "/opt/vibed"]).unwrap();
        assert_eq!(cli.vibed.as_deref(), Some(Path::new("/opt/vibed")));
    }

    #[test]
    fn vibed_resolution_order() {
        let exe = Path::new("/opt/vibe/bin/vibe-gui");
        // 1. explicit flag, even if the sibling exists
        assert_eq!(
            resolve_vibed(Some(Path::new("/x/vibed")), Some(exe), |_| true),
            PathBuf::from("/x/vibed")
        );
        // 2. sibling of the current exe when it exists (`vibed.exe` on Windows)
        let sibling = PathBuf::from(format!(
            "/opt/vibe/bin/vibed{}",
            std::env::consts::EXE_SUFFIX
        ));
        assert_eq!(resolve_vibed(None, Some(exe), |p| p == sibling), sibling);
        // 3. PATH lookup otherwise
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
