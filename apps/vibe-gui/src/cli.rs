//! Command line, connection targets and how to reach `vibed`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::Parser;

/// `vibe-gui [--state-dir DIR] [--remote HOST] [--vibed PATH]`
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
    /// The connection target. `default_state_dir` is only called for a
    /// local target without `--state-dir`.
    pub fn target(
        &self,
        default_state_dir: impl FnOnce() -> anyhow::Result<PathBuf>,
    ) -> anyhow::Result<Target> {
        if let Some(host) = &self.remote {
            let host = host.trim();
            if host.is_empty() {
                anyhow::bail!("--remote needs a host name");
            }
            // Would be parsed by ssh as an option, not a host.
            if host.starts_with('-') || host.chars().any(char::is_whitespace) {
                anyhow::bail!("invalid --remote host {host:?}");
            }
            return Ok(Target::Remote { host: host.into() });
        }
        let state_dir = match &self.state_dir {
            Some(d) => d.clone(),
            None => default_state_dir()?,
        };
        Ok(Target::Local { state_dir })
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

/// argv for bridging to a remote daemon over ssh. `-T`: no tty, the
/// protocol is binary. `BatchMode`: the GUI has no terminal for password
/// prompts, so fail fast instead of hanging (use keys / an ssh agent).
/// `--`: the host can never be parsed as an ssh option.
pub fn remote_attach_argv(host: &str) -> Vec<OsString> {
    [
        "ssh",
        "-T",
        "-o",
        "BatchMode=yes",
        "--",
        host,
        REMOTE_VIBED,
        "attach",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("vibe-gui").chain(args.iter().copied()))
    }

    fn home_state() -> anyhow::Result<PathBuf> {
        Ok(PathBuf::from("/home/u/.vibe"))
    }

    #[test]
    fn no_args_is_local_default_state_dir() {
        let t = parse(&[]).unwrap().target(home_state).unwrap();
        assert_eq!(
            t,
            Target::Local {
                state_dir: "/home/u/.vibe".into()
            }
        );
        assert_eq!(t.label(), "local");
    }

    #[test]
    fn state_dir_flag_wins_and_default_is_not_consulted() {
        let t = parse(&["--state-dir", "/tmp/s"])
            .unwrap()
            .target(|| anyhow::bail!("must not be called"))
            .unwrap();
        assert_eq!(
            t,
            Target::Local {
                state_dir: "/tmp/s".into()
            }
        );
    }

    #[test]
    fn remote_flag_gives_remote_target() {
        let t = parse(&["--remote", "me@devbox"])
            .unwrap()
            .target(|| anyhow::bail!("must not be called"))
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
            assert!(cli.target(home_state).is_err(), "{bad:?} accepted");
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
            remote_attach_argv("box"),
            [
                "ssh",
                "-T",
                "-o",
                "BatchMode=yes",
                "--",
                "box",
                "~/.vibe/bin/vibed",
                "attach"
            ]
            .map(OsString::from)
        );
    }
}
