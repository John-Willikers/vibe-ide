//! Command line, connection targets and how to reach `vibed`.

use std::path::PathBuf;

use clap::Parser;

// The targets and command lines live in `vibe-client` (shared with Jarvis).
pub use vibe_client::target::*;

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

    /// Also start the `vibe-jarvis` next to this executable, with the same
    /// --remote-dir, for as long as the GUI runs (stopping the GUI stops
    /// it). For development builds started by Run: with `.vibe-dev` it is
    /// a dev Jarvis (its own pipe, settings and log), so it never meets
    /// an installed one.
    #[arg(long)]
    pub with_jarvis: bool,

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

impl Cli {
    /// The connection target given on the command line: `--remote HOST`,
    /// or a local daemon with `--state-dir DIR`. `None` without either:
    /// the GUI shows the host picker.
    pub fn target(&self) -> anyhow::Result<Option<Target>> {
        if let Some(host) = &self.remote {
            let host = validate_host(host).map_err(|e| anyhow::anyhow!("--remote: {e}"))?;
            return Ok(Some(Target::Remote { host }));
        }
        Ok(self
            .state_dir
            .clone()
            .map(|state_dir| Target::Local { state_dir }))
    }
}

/// Where a host picker choice connects to.
pub fn target_of(choice: &crate::settings::HostChoice) -> anyhow::Result<Target> {
    choice.target()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
    fn with_jarvis_is_a_flag() {
        assert!(
            parse(&["--with-jarvis", "--remote-dir", ".vibe-dev"])
                .unwrap()
                .with_jarvis
        );
        assert!(!parse(&[]).unwrap().with_jarvis);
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
}
