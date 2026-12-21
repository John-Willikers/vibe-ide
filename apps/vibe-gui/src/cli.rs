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
    /// with VS Code Remote-SSH. Needs key-based auth (no password prompts).
    #[arg(long, value_name = "HOST")]
    pub remote: Option<String>,

    /// The local `vibed` binary used to start the daemon. Default: next to
    /// this executable, else `vibed` on PATH.
    #[arg(long, value_name = "PATH")]
    pub vibed: Option<PathBuf>,

    /// Windows: write logs to the terminal that started vibe-gui instead of
    /// %LOCALAPPDATA%\Vibe IDE\logs\vibe-gui.log (same as
    /// VIBE_GUI_CONSOLE=1). Read in main before parsing; no effect elsewhere.
    #[arg(long)]
    pub console: bool,
}

/// Which daemon the GUI talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The daemon for `state_dir` on this machine.
    Local { state_dir: PathBuf },
    /// The daemon on an ssh host (anything `ssh` accepts, e.g. `user@box`
    /// or a `~/.ssh/config` alias).
    Remote { host: String },
}

impl Target {
    /// Short description for the UI ("local", "devbox").
    pub fn label(&self) -> String {
        match self {
            Target::Local { .. } => "local".into(),
            Target::Remote { host } => host.clone(),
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
/// `vibed` next to the current executable (`exists` decides); else plain
/// `vibed`, looked up on PATH when spawned.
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
        .map(|dir| dir.join("vibed"))
        .filter(|p| exists(p))
    {
        return sibling;
    }
    PathBuf::from("vibed")
}

/// Path of `vibed` on a remote host, relative to the remote shell's `~`.
pub const REMOTE_VIBED: &str = "~/.vibe/bin/vibed";

/// argv for bridging to a local daemon over stdio (starting it if needed).
pub fn local_attach_argv(vibed: &Path, state_dir: &Path) -> Vec<OsString> {
    vec![
        vibed.into(),
        "attach".into(),
        "--state-dir".into(),
        state_dir.into(),
    ]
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
    argv.extend(["--", host, REMOTE_VIBED, "attach"].map(OsString::from));
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // 2. sibling of the current exe when it exists
        assert_eq!(
            resolve_vibed(None, Some(exe), |p| p == Path::new("/opt/vibe/bin/vibed")),
            PathBuf::from("/opt/vibe/bin/vibed")
        );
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
    }
}
