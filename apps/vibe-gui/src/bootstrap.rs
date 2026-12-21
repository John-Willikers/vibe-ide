//! Remote bootstrap: make sure the server runs the `vibed` this GUI was
//! built with, installing or upgrading it over ssh when it doesn't.
//!
//! 1. **Probe** (one ssh round trip): `uname -sm` and
//!    `~/.vibe/bin/vibed --version` (`vibed 0.1.0 (protocol 2)`; older
//!    builds print no protocol and always count as out of date).
//! 2. If `vibed` is missing or its version or protocol differs from ours,
//!    **upload** the matching binary that ships next to the GUI
//!    (`vibed-linux-x86_64`, `vibed-linux-aarch64`, see [`BUNDLE_PREFIX`])
//!    to `~/.vibe/bin/vibed.new` by streaming it into `cat`, then run its
//!    `--version` to check it.
//! 3. **Swap and restart**: `mv -f vibed.new vibed` (atomic; new attaches
//!    can only start the new daemon from then on), then `vibed stop` with
//!    the *new* binary, which stops any running daemon gracefully, whatever
//!    its version (the pid sits in the lock file). Sessions are saved and
//!    come back as Exited, ready to resume. The next `vibed attach` starts
//!    the new daemon.
//!
//! The ssh invocation is abstracted as a [`RemoteShell`] so the flow can be
//! tested against a local `sh` with `HOME` pointed at a temp dir
//! ([`LocalShell`]). Everything here is blocking; the backend runs it on a
//! blocking thread.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context as _;

/// Bundled daemon binaries are named `<BUNDLE_PREFIX><arch>`, e.g.
/// `vibed-linux-x86_64`.
pub const BUNDLE_PREFIX: &str = "vibed-linux-";

/// Env var: the ssh program to run (default `ssh`). For tests and for
/// unusual setups (e.g. a wrapper script).
pub const SSH_ENV: &str = "VIBE_SSH";

/// Env var: an extra directory searched for bundled `vibed-linux-<arch>`
/// binaries, before the GUI executable's own directory.
pub const BUNDLE_DIR_ENV: &str = "VIBE_BUNDLE_DIR";

/// Reports the os/arch and the installed `vibed` (or `missing`).
pub const PROBE_SCRIPT: &str = "uname -sm; ~/.vibe/bin/vibed --version 2>/dev/null || echo missing";

/// Stdin is the new binary; prints its `--version`.
pub const UPLOAD_SCRIPT: &str = "mkdir -p ~/.vibe/bin && cat > ~/.vibe/bin/vibed.new && \
chmod 755 ~/.vibe/bin/vibed.new && ~/.vibe/bin/vibed.new --version";

/// Exit status of [`SWAP_SCRIPT`] when the binary was swapped in but the
/// old daemon could not be stopped.
pub const SWAP_STOP_FAILED: i32 = 3;

/// Put the new binary in place, then stop the running daemon (if any).
pub const SWAP_SCRIPT: &str = "mv -f ~/.vibe/bin/vibed.new ~/.vibe/bin/vibed || exit 1; \
~/.vibe/bin/vibed stop || exit 3";

/// Restart the daemon (the binary is current but the daemon isn't).
pub const STOP_SCRIPT: &str = "~/.vibe/bin/vibed stop";

/// The ssh program: `$VIBE_SSH`, else `ssh`.
pub fn ssh_program() -> OsString {
    std::env::var_os(SSH_ENV)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "ssh".into())
}

/// A `vibed` build: its crate version and wire protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VibedVersion {
    pub version: String,
    /// `None` for builds from before `--version` reported the protocol.
    pub protocol: Option<u32>,
}

impl VibedVersion {
    /// The daemon this GUI speaks to.
    pub fn ours() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: Some(vibe_proto::PROTOCOL_VERSION),
        }
    }
}

impl fmt::Display for VibedVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.protocol {
            Some(p) => write!(f, "{} (protocol {p})", self.version),
            None => write!(f, "{} (unknown protocol)", self.version),
        }
    }
}

/// Parse `vibed 0.1.0 (protocol 2)`, or the older `vibed 0.1.0`.
pub fn parse_version(line: &str) -> Option<VibedVersion> {
    let rest = line.trim().strip_prefix("vibed ")?.trim();
    let (version, tail) = match rest.split_once(char::is_whitespace) {
        Some((v, t)) => (v, t.trim()),
        None => (rest, ""),
    };
    if version.is_empty() || !version.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let protocol = tail
        .strip_prefix("(protocol ")
        .and_then(|t| t.strip_suffix(')'))
        .and_then(|n| n.trim().parse().ok());
    Some(VibedVersion {
        version: version.into(),
        protocol,
    })
}

/// What the probe found on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// `uname -s`, e.g. `Linux`.
    pub os: String,
    /// `uname -m`, e.g. `x86_64`.
    pub arch: String,
    /// `None` when `~/.vibe/bin/vibed` is missing or doesn't run.
    pub installed: Option<VibedVersion>,
}

/// Parse [`PROBE_SCRIPT`]'s output. Login noise printed by shell startup
/// files before it is skipped: the answer is the last `vibed …`/`missing`
/// line and the `uname` line right before it.
pub fn parse_probe(stdout: &str) -> anyhow::Result<Probe> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let at = lines
        .iter()
        .rposition(|l| *l == "missing" || l.starts_with("vibed "))
        .with_context(|| format!("unexpected probe output: {stdout:?}"))?;
    let uname = at
        .checked_sub(1)
        .map(|i| lines[i])
        .with_context(|| format!("no `uname` line in the probe output: {stdout:?}"))?;
    let mut words = uname.split_whitespace();
    let (Some(os), Some(arch), None) = (words.next(), words.next(), words.next()) else {
        anyhow::bail!("unexpected `uname -sm` output: {uname:?}");
    };
    let installed = match lines[at] {
        "missing" => None,
        // Something that isn't a version: treat as not installed.
        l => parse_version(l),
    };
    Ok(Probe {
        os: os.into(),
        arch: arch.into(),
        installed,
    })
}

/// What to do about the server's `vibed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// It matches this GUI.
    UpToDate,
    /// Install ours; `reason` is for the log.
    Install { reason: String },
}

pub fn plan(probe: &Probe, want: &VibedVersion) -> Plan {
    match &probe.installed {
        None => Plan::Install {
            reason: "vibed is not installed".into(),
        },
        Some(v) if v == want => Plan::UpToDate,
        Some(v) => Plan::Install {
            reason: format!("the server has vibed {v}, this GUI needs {want}"),
        },
    }
}

/// Our name for a `uname -m` architecture (`x86_64`, `aarch64`).
pub fn normalize_arch(uname_m: &str) -> Option<&'static str> {
    match uname_m {
        "x86_64" | "amd64" => Some("x86_64"),
        "aarch64" | "arm64" => Some("aarch64"),
        _ => None,
    }
}

/// File name of the bundled daemon for a probed server, if one is built.
pub fn bundled_name(os: &str, uname_m: &str) -> Option<String> {
    (os == "Linux")
        .then(|| normalize_arch(uname_m))
        .flatten()
        .map(|a| format!("{BUNDLE_PREFIX}{a}"))
}

/// True if a `vibed` built for this machine also runs on the server: same
/// OS and architecture (a source build next to the GUI, `target/release`).
fn native_matches(os: &str, uname_m: &str) -> bool {
    let local_os = match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        _ => return false,
    };
    os == local_os && normalize_arch(uname_m) == normalize_arch(std::env::consts::ARCH)
}

/// Where bundled binaries are looked for: `$VIBE_BUNDLE_DIR`, then the
/// directory of the running executable.
pub fn bundle_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os(BUNDLE_DIR_ENV).filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    if let Some(d) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        dirs.push(d);
    }
    dirs
}

/// The binary to upload to a server like `probe`: `vibed-linux-<arch>` in
/// one of `dirs`, else a plain `vibed` there when this machine has the
/// server's OS and architecture.
pub fn find_bundled(probe: &Probe, dirs: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let name = bundled_name(&probe.os, &probe.arch);
    let native = native_matches(&probe.os, &probe.arch);
    for dir in dirs {
        if let Some(n) = &name {
            let p = dir.join(n);
            if p.is_file() {
                return Ok(p);
            }
        }
        if native {
            let p = dir.join("vibed");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    let looked = dirs
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let what = match &name {
        Some(n) => format!("{n} was not found next to vibe-gui (looked in {looked})"),
        None => format!(
            "no vibed build for {} {} ships with vibe-gui",
            probe.os, probe.arch
        ),
    };
    anyhow::bail!(
        "cannot install vibed on this server: {what}. Install it by hand: build it on the \
         server with `cargo build --release -p vibed` and copy it to ~/.vibe/bin/vibed \
         (see \"Server setup\" in the README)."
    )
}

/// Runs POSIX `sh` scripts "on the server".
pub trait RemoteShell: Send + Sync {
    /// A command that runs `script` with `sh` on the remote side. Its
    /// stdin/stdout/stderr are set up by the caller.
    fn command(&self, script: &str) -> Command;
    /// For error messages ("ssh devbox").
    fn describe(&self) -> String;
}

/// The real thing: `ssh -T -o BatchMode=yes -- HOST "sh -c '<script>'"`.
/// The script is wrapped in `sh -c` so it works whatever the login shell
/// (bash, zsh, fish…).
#[derive(Debug, Clone)]
pub struct SshShell {
    pub program: OsString,
    pub host: String,
}

impl SshShell {
    pub fn new(host: &str) -> Self {
        Self {
            program: ssh_program(),
            host: host.into(),
        }
    }
}

/// `'…'` for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl RemoteShell for SshShell {
    fn command(&self, script: &str) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(["-T", "-o", "BatchMode=yes", "--", &self.host])
            .arg(format!("sh -c {}", sh_quote(script)));
        cmd
    }

    fn describe(&self) -> String {
        format!("ssh {}", self.host)
    }
}

/// Runs scripts locally with `HOME` set to `home`: a fake server for tests.
#[derive(Debug, Clone)]
pub struct LocalShell {
    pub home: PathBuf,
}

impl RemoteShell for LocalShell {
    fn command(&self, script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script).env("HOME", &self.home);
        cmd
    }

    fn describe(&self) -> String {
        format!("sh (HOME={})", self.home.display())
    }
}

/// One finished script run.
#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Run `script`, feeding it the file at `stdin` (or nothing).
pub fn run_script(
    shell: &dyn RemoteShell,
    script: &str,
    stdin: Option<&Path>,
) -> anyhow::Result<ShellOutput> {
    let mut cmd = shell.command(script);
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not run `{}`", shell.describe()))?;
    let feeder = match (stdin, child.stdin.take()) {
        (Some(path), Some(mut pipe)) => {
            let mut file =
                std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
            Some(std::thread::spawn(move || -> io::Result<()> {
                io::copy(&mut file, &mut pipe)?;
                pipe.flush()
                // `pipe` drops here: EOF for the remote `cat`.
            }))
        }
        _ => None,
    };
    let out = child
        .wait_with_output()
        .with_context(|| format!("waiting for `{}`", shell.describe()))?;
    if let Some(f) = feeder {
        // A broken pipe here shows up as the script's failure below.
        let _ = f.join();
    }
    Ok(ShellOutput {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Lines of stderr quoted in errors.
const STDERR_TAIL: usize = 8;

/// The last `n` non-empty lines of `text`.
pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn failed(what: &str, shell: &dyn RemoteShell, out: &ShellOutput) -> anyhow::Error {
    let status = match out.code {
        Some(c) => format!("exit status {c}"),
        None => "killed by a signal".into(),
    };
    let hint = if out.code == Some(255) {
        format!(
            " (could not log in: check that `{} true` works without a password prompt)",
            shell.describe()
        )
    } else {
        String::new()
    };
    let stderr = tail(&out.stderr, STDERR_TAIL);
    let stderr = if stderr.is_empty() {
        String::new()
    } else {
        format!(":\n{stderr}")
    };
    anyhow::anyhow!(
        "{what} failed (`{}`, {status}){hint}{stderr}",
        shell.describe()
    )
}

/// Progress of [`ensure_vibed`] (and then the connection), for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Checking,
    Uploading { version: String, bytes: u64 },
    Restarting,
    Connecting,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Checking => f.write_str("Checking server…"),
            Step::Uploading { version, bytes } => {
                write!(f, "Uploading vibed {version} ({})…", human_size(*bytes))
            }
            Step::Restarting => f.write_str("Restarting daemon…"),
            Step::Connecting => f.write_str("Connecting…"),
        }
    }
}

/// `12 MB`, `640 KB`, `12 B` (decimal units, rounded).
pub fn human_size(bytes: u64) -> String {
    const K: u64 = 1000;
    if bytes >= K * K {
        format!("{} MB", (bytes + K * K / 2) / (K * K))
    } else if bytes >= K {
        format!("{} KB", (bytes + K / 2) / K)
    } else {
        format!("{bytes} B")
    }
}

/// What [`ensure_vibed`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The server's vibed already matched (and was left alone).
    UpToDate,
    /// It matched, and the daemon was restarted as asked.
    Restarted,
    /// Ours was installed, replacing `previous` (`None`: nothing there).
    Installed { previous: Option<VibedVersion> },
}

/// Make the server's `~/.vibe/bin/vibed` match `want` (see the module
/// docs). With `restart_if_current`, a current binary still gets its daemon
/// restarted (a handshake said the *running* daemon is out of date).
pub fn ensure_vibed(
    shell: &dyn RemoteShell,
    want: &VibedVersion,
    bundle_dirs: &[PathBuf],
    restart_if_current: bool,
    progress: &mut dyn FnMut(Step),
) -> anyhow::Result<Outcome> {
    progress(Step::Checking);
    let out = run_script(shell, PROBE_SCRIPT, None)?;
    if out.code != Some(0) {
        return Err(failed("checking the server", shell, &out));
    }
    let probe = parse_probe(&out.stdout)?;
    log::info!(
        "server: {} {}, vibed {}",
        probe.os,
        probe.arch,
        probe
            .installed
            .as_ref()
            .map_or("missing".into(), |v| v.to_string())
    );
    match plan(&probe, want) {
        Plan::UpToDate if restart_if_current => {
            progress(Step::Restarting);
            let out = run_script(shell, STOP_SCRIPT, None)?;
            if out.code != Some(0) {
                return Err(failed("restarting the daemon", shell, &out));
            }
            Ok(Outcome::Restarted)
        }
        Plan::UpToDate => Ok(Outcome::UpToDate),
        Plan::Install { reason } => {
            log::info!("installing vibed {want}: {reason}");
            let binary = find_bundled(&probe, bundle_dirs)?;
            let bytes = std::fs::metadata(&binary)
                .with_context(|| format!("reading {}", binary.display()))?
                .len();
            progress(Step::Uploading {
                version: want.version.clone(),
                bytes,
            });
            let out = run_script(shell, UPLOAD_SCRIPT, Some(&binary))?;
            if out.code != Some(0) {
                return Err(failed("uploading vibed", shell, &out));
            }
            let got = out.stdout.lines().rev().find_map(parse_version);
            if got.as_ref() != Some(want) {
                anyhow::bail!(
                    "the uploaded vibed ({}) reports {}, expected {want}",
                    binary.display(),
                    got.map_or_else(|| format!("{:?}", out.stdout.trim()), |v| v.to_string())
                );
            }
            progress(Step::Restarting);
            let out = run_script(shell, SWAP_SCRIPT, None)?;
            match out.code {
                Some(0) => {}
                Some(SWAP_STOP_FAILED) => log::warn!(
                    "installed vibed {want}, but stopping the old daemon failed: {}",
                    tail(&out.stderr, STDERR_TAIL)
                ),
                _ => return Err(failed("installing vibed", shell, &out)),
            }
            Ok(Outcome::Installed {
                previous: probe.installed,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(version: &str, protocol: Option<u32>) -> VibedVersion {
        VibedVersion {
            version: version.into(),
            protocol,
        }
    }

    #[test]
    fn versions_parse_new_and_old_formats() {
        assert_eq!(
            parse_version("vibed 0.1.0 (protocol 4)\n"),
            Some(v("0.1.0", Some(4)))
        );
        assert_eq!(parse_version("vibed 0.1.0"), Some(v("0.1.0", None)));
        assert_eq!(
            parse_version("vibed 0.2.0-dev (protocol x)"),
            Some(v("0.2.0-dev", None))
        );
        assert_eq!(parse_version("missing"), None);
        assert_eq!(parse_version("vibed: command not found"), None);
        assert_eq!(parse_version("vibed "), None);
        assert_eq!(
            VibedVersion::ours().protocol,
            Some(vibe_proto::PROTOCOL_VERSION)
        );
        assert_eq!(v("1.2.3", Some(7)).to_string(), "1.2.3 (protocol 7)");
    }

    #[test]
    fn probe_parses_and_skips_login_noise() {
        let p = parse_probe("Linux x86_64\nvibed 0.1.0 (protocol 2)\n").unwrap();
        assert_eq!(
            p,
            Probe {
                os: "Linux".into(),
                arch: "x86_64".into(),
                installed: Some(v("0.1.0", Some(2))),
            }
        );
        let p = parse_probe("Welcome to the box!\n\nLinux aarch64\nmissing\n").unwrap();
        assert_eq!(p.arch, "aarch64");
        assert_eq!(p.installed, None);
        assert!(parse_probe("").is_err());
        assert!(parse_probe("missing\n").is_err());
        assert!(parse_probe("Linux\nmissing\n").is_err());
    }

    #[test]
    fn plan_installs_unless_exactly_ours() {
        let want = v("0.1.0", Some(2));
        let probe = |installed| Probe {
            os: "Linux".into(),
            arch: "x86_64".into(),
            installed,
        };
        assert_eq!(plan(&probe(Some(want.clone())), &want), Plan::UpToDate);
        for other in [
            None,
            Some(v("0.1.0", None)),
            Some(v("0.1.0", Some(1))),
            Some(v("0.0.9", Some(2))),
        ] {
            assert!(
                matches!(plan(&probe(other.clone()), &want), Plan::Install { .. }),
                "{other:?}"
            );
        }
    }

    #[test]
    fn bundled_names() {
        assert_eq!(
            bundled_name("Linux", "x86_64").as_deref(),
            Some("vibed-linux-x86_64")
        );
        assert_eq!(
            bundled_name("Linux", "amd64").as_deref(),
            Some("vibed-linux-x86_64")
        );
        assert_eq!(
            bundled_name("Linux", "aarch64").as_deref(),
            Some("vibed-linux-aarch64")
        );
        assert_eq!(bundled_name("Linux", "riscv64"), None);
        assert_eq!(bundled_name("Darwin", "arm64"), None);
    }

    #[test]
    fn find_bundled_prefers_the_arch_binary_and_explains_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = [tmp.path().to_path_buf()];
        let probe = Probe {
            os: "Linux".into(),
            arch: "aarch64".into(),
            installed: None,
        };
        let err = format!("{:#}", find_bundled(&probe, &dirs).unwrap_err());
        assert!(err.contains("vibed-linux-aarch64 was not found"), "{err}");
        assert!(err.contains("Server setup"), "{err}");
        std::fs::write(tmp.path().join("vibed-linux-aarch64"), "x").unwrap();
        assert_eq!(
            find_bundled(&probe, &dirs).unwrap(),
            tmp.path().join("vibed-linux-aarch64")
        );
        let mac = Probe {
            os: "Darwin".into(),
            arch: "riscv".into(),
            installed: None,
        };
        let err = format!("{:#}", find_bundled(&mac, &dirs).unwrap_err());
        assert!(err.contains("no vibed build for Darwin riscv"), "{err}");
    }

    #[test]
    fn ssh_command_wraps_the_script_in_sh() {
        let shell = SshShell {
            program: "ssh".into(),
            host: "box".into(),
        };
        let cmd = shell.command("echo 'hi'; uname");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "--",
                "box",
                r#"sh -c 'echo '\''hi'\''; uname'"#
            ]
        );
        assert_eq!(cmd.get_program(), "ssh");
    }

    #[test]
    fn sizes_and_steps_read_well() {
        assert_eq!(human_size(12_400_000), "12 MB");
        assert_eq!(human_size(640_200), "640 KB");
        assert_eq!(human_size(12), "12 B");
        assert_eq!(
            Step::Uploading {
                version: "0.1.0".into(),
                bytes: 12_000_000
            }
            .to_string(),
            "Uploading vibed 0.1.0 (12 MB)…"
        );
        assert_eq!(Step::Checking.to_string(), "Checking server…");
        assert_eq!(tail("a\n\nb\nc\n", 2), "b\nc");
    }
}
