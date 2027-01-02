//! Command line, connection targets and how to reach `vibed`.

use std::path::PathBuf;

use clap::Parser;
pub use vibe_client::jarvis::OpenProject;

// The targets and command lines live in `vibe-client` (shared with Jarvis).
pub use vibe_client::target::*;

/// `vibe-gui [--state-dir DIR | --remote HOST | --wsl DISTRO] [--vibed PATH]
/// [--project NAME [--session ID | --new-session [--prompt TEXT]]]`.
/// Without `--remote`, `--wsl` or `--state-dir` the GUI opens on the host
/// picker (with `--project`: on this computer).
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

    /// Windows: connect to the daemon inside WSL distro DISTRO.
    #[arg(long, value_name = "DISTRO", conflicts_with_all = ["remote", "state_dir"])]
    pub wsl: Option<String>,

    /// Open straight into project NAME (its name or id) once connected.
    /// Without --remote, --wsl or --state-dir: on this computer.
    #[arg(long, value_name = "NAME")]
    pub project: Option<String>,

    /// With --project: show session ID (its id or first 8 characters).
    #[arg(
        long,
        value_name = "ID",
        requires = "project",
        conflicts_with = "new_session"
    )]
    pub session: Option<String>,

    /// With --project: start a new session in it.
    #[arg(long, requires = "project")]
    pub new_session: bool,

    /// With --new-session: the new session's first prompt.
    #[arg(long, value_name = "TEXT", requires = "new_session")]
    pub prompt: Option<String>,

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
    /// `--wsl DISTRO`, or a local daemon with `--state-dir DIR`. `None`
    /// without any: the GUI shows the host picker.
    pub fn target(&self) -> anyhow::Result<Option<Target>> {
        if let Some(host) = &self.remote {
            let host = validate_host(host).map_err(|e| anyhow::anyhow!("--remote: {e}"))?;
            return Ok(Some(Target::Remote { host }));
        }
        if let Some(distro) = &self.wsl {
            let distro = distro.trim();
            if distro.is_empty() || distro.starts_with('-') {
                anyhow::bail!("--wsl: invalid distro {distro:?}");
            }
            return Ok(Some(Target::Wsl {
                distro: distro.to_string(),
            }));
        }
        Ok(self
            .state_dir
            .clone()
            .map(|state_dir| Target::Local { state_dir }))
    }

    /// `--project` (with `--session` / `--new-session` / `--prompt`): what
    /// to open once connected.
    pub fn open_request(&self) -> Option<OpenProject> {
        let project = self
            .project
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())?;
        Some(OpenProject {
            host: String::new(),
            project: project.to_string(),
            session: self.session.clone(),
            new_session: self.new_session,
            prompt: self.prompt.clone().filter(|p| !p.trim().is_empty()),
            ..Default::default()
        })
    }
}

/// The command line that opens `req` on `target` (what Jarvis starts the
/// GUI with): `--remote HOST` / `--wsl DISTRO` / `--state-dir DIR`, then
/// `--project` and the rest.
pub fn open_args(target: Option<&Target>, req: &OpenProject) -> Vec<String> {
    vibe_client::jarvis::gui_args(target, req)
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

    #[test]
    fn project_flag_opens_a_project() {
        assert_eq!(parse(&[]).unwrap().open_request(), None);
        let cli = parse(&["--remote", "devbox", "--project", "vibe-ide"]).unwrap();
        assert_eq!(
            cli.target().unwrap(),
            Some(Target::Remote {
                host: "devbox".into()
            })
        );
        assert_eq!(
            cli.open_request(),
            Some(OpenProject {
                project: "vibe-ide".into(),
                ..Default::default()
            })
        );
        // No host flag: still no target (the app then uses this computer).
        let cli = parse(&["--project", "AOS-Godot", "--session", "abcd1234"]).unwrap();
        assert_eq!(cli.target().unwrap(), None);
        let req = cli.open_request().unwrap();
        assert_eq!(req.session.as_deref(), Some("abcd1234"));
        assert!(!req.new_session);
        // Blank: no request.
        assert_eq!(parse(&["--project", " "]).unwrap().open_request(), None);
    }

    #[test]
    fn new_session_with_a_prompt() {
        let req = parse(&[
            "--project",
            "vibe-ide",
            "--new-session",
            "--prompt",
            "fix the tray icon",
        ])
        .unwrap()
        .open_request()
        .unwrap();
        assert!(req.new_session);
        assert_eq!(req.prompt.as_deref(), Some("fix the tray icon"));
        // A prompt starting with a dash, as --prompt=...
        let req = parse(&["--project=x", "--new-session", "--prompt=-v is broken"])
            .unwrap()
            .open_request()
            .unwrap();
        assert_eq!(req.prompt.as_deref(), Some("-v is broken"));
    }

    #[test]
    fn project_flags_need_each_other() {
        // --session / --new-session without --project, --prompt without
        // --new-session, and both --session and --new-session: refused.
        for bad in [
            &["--session", "abc"][..],
            &["--new-session"],
            &["--project", "x", "--prompt", "hi"],
            &["--project", "x", "--session", "abc", "--new-session"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn wsl_flag_gives_a_wsl_target() {
        assert_eq!(
            parse(&["--wsl", "Ubuntu"]).unwrap().target().unwrap(),
            Some(Target::Wsl {
                distro: "Ubuntu".into()
            })
        );
        assert!(parse(&["--wsl", "Ubuntu", "--remote", "h"]).is_err());
        assert!(parse(&["--wsl=-x"]).unwrap().target().is_err());
    }

    #[test]
    fn jarvis_command_lines_parse_back() {
        let req = OpenProject {
            host: "devbox".into(),
            project: "-odd name".into(),
            session: None,
            new_session: true,
            prompt: Some("--help me".into()),
            ..Default::default()
        };
        for target in [
            None,
            Some(Target::Remote {
                host: "me@devbox".into(),
            }),
            Some(Target::Wsl {
                distro: "Ubuntu".into(),
            }),
            Some(Target::Local {
                state_dir: "/home/me/.vibe".into(),
            }),
        ] {
            let args = open_args(target.as_ref(), &req);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let cli = parse(&refs).unwrap();
            assert_eq!(cli.target().unwrap(), target, "{args:?}");
            let back = cli.open_request().unwrap();
            assert_eq!(
                back,
                OpenProject {
                    host: String::new(),
                    ..req.clone()
                }
            );
        }
        let with_session = OpenProject {
            project: "p".into(),
            session: Some("abcd1234".into()),
            ..Default::default()
        };
        let args = open_args(None, &with_session);
        assert_eq!(args, ["--project=p", "--session=abcd1234"]);
    }
}
