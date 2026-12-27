//! Remote bootstrap: make sure the server runs the `vibed` this GUI was
//! built with, installing or upgrading it over ssh when it doesn't.
//!
//! 1. **Probe** (one ssh round trip): `uname -sm` and
//!    `~/.vibe/bin/vibed --version` (`vibed 0.1.0 (protocol 2)`; a CI
//!    build adds its build number and commit as SemVer build metadata,
//!    `vibed 0.1.0+build.57.a1b2c3d (protocol 13)`; older builds print no
//!    protocol and always count as out of date).
//! 2. If `vibed` is missing or older than ours (version, protocol, or CI
//!    build number when both have one),
//!    **upload** the matching binary that ships next to the GUI
//!    (`vibed-linux-x86_64`, `vibed-linux-aarch64`, see [`BUNDLE_PREFIX`])
//!    in one script ([`upload_script`]): stream it into `cat` to a temp
//!    name unique to that run (`vibed.new.<pid>`, so two GUIs never write
//!    the same file), check its size and sha256 against the local file,
//!    check that it runs and reports our version, then `mv -f` it over
//!    `vibed` (atomic: new attaches can only start the new daemon from then
//!    on). A server with a *newer* vibed (a higher protocol, version or
//!    build number) is never downgraded ([`Plan::ServerNewer`]), so two
//!    GUIs of different builds never take turns replacing it.
//! 3. **Restart**: `vibed stop` with the *new* binary stops the running
//!    daemon gracefully, whatever its version (the pid sits in the lock
//!    file). Sessions are saved and come back as Exited, ready to resume.
//!    The next `vibed attach` starts the new daemon. If the stop fails, the
//!    connection goes ahead with a warning ([`Outcome::warning`]).
//!
//! The ssh invocation is abstracted as a [`RemoteShell`] so the flow can be
//! tested against a local `sh` with `HOME` pointed at a temp dir
//! ([`LocalShell`]). A WSL distro on Windows is "a server" the same way
//! ([`WslShell`]: `wsl.exe -d <distro> --exec sh -c …`). Everything here is
//! blocking; the backend runs it on a blocking thread.
//!
//! "This computer" on Windows runs the `vibed.exe` next to the GUI; its
//! upgrade is decided from the running daemon's `Welcome` instead
//! ([`local_plan`], see `backend`).

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use sha2::{Digest as _, Sha256};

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
pub fn probe_script() -> String {
    let mut script = format!(
        "uname -sm; {} --version 2>/dev/null || echo missing",
        crate::cli::remote_vibed()
    );
    if crate::cli::is_dev_remote() {
        // Dev builds all say `0.1.0 (protocol N)`: compare the binaries.
        script.push_str(&format!(
            "; (sha256sum {0} 2>/dev/null || shasum -a 256 {0} 2>/dev/null) | sed 's/^\\([0-9a-f]*\\).*/sha256 \\1/'",
            crate::cli::remote_vibed()
        ));
    }
    script
}

/// The installed binary's sha256, from a dev [`probe_script`]'s output.
pub fn parse_installed_sha(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("sha256 "))
        .map(str::trim)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

/// Stop the running daemon (if any) with the installed binary; the next
/// attach starts a fresh one.
pub fn stop_script() -> String {
    let d = crate::cli::remote_dir();
    if crate::cli::is_dev_remote() {
        format!("\"$HOME/{d}/bin/vibed\" --state-dir \"$HOME/{d}\" stop")
    } else {
        format!("\"$HOME/{d}/bin/vibed\" stop")
    }
}

/// Exit status of [`upload_script`] when the upload arrived incomplete or
/// corrupted.
pub const UPLOAD_CORRUPT: i32 = 4;
/// Exit status of [`upload_script`] when the uploaded binary doesn't run
/// or reports another version.
pub const UPLOAD_BAD_BINARY: i32 = 5;

/// The install script. Stdin is the binary, `size` bytes with sha256
/// `sha256` (lowercase hex); it must report `vibed <want>`. Writes to
/// `~/.vibe/bin/vibed.new.$$` (unique per run), verifies size, checksum
/// (with `sha256sum` or `shasum`, size only if neither exists) and
/// version, then renames it over `~/.vibe/bin/vibed`. Removes the temp
/// file on any failure. Prints the binary's `--version`.
pub fn upload_script(size: u64, sha256: &str, want: &VibedVersion) -> String {
    format!(
        r#"d="$HOME/{dir}/bin"; t="$d/vibed.new.$$"
mkdir -p "$d" || exit 1
# Leftovers of interrupted uploads (not a concurrent one: older than 1 h).
find "$d" -maxdepth 1 -name 'vibed.new.*' -mmin +60 -exec rm -f {{}} + 2>/dev/null
trap 'rm -f "$t"' EXIT
cat > "$t" || exit 1
n=$(wc -c < "$t" | tr -d ' ')
if [ "$n" != "{size}" ]; then echo "upload incomplete: $n of {size} bytes arrived" >&2; exit {corrupt}; fi
if command -v sha256sum >/dev/null 2>&1; then s=$(sha256sum "$t")
elif command -v shasum >/dev/null 2>&1; then s=$(shasum -a 256 "$t")
else s="{sha256}"; fi
case "$s" in "{sha256}"*) ;; *) echo "upload corrupted: sha256 mismatch" >&2; exit {corrupt} ;; esac
chmod 755 "$t" || exit 1
v=$("$t" --version 2>&1) || {{ echo "the uploaded vibed does not run on this server: $v" >&2; exit {bad}; }}
echo "$v"
if [ "$v" != "vibed {want}" ]; then echo "the uploaded vibed reports $v, expected vibed {want}" >&2; exit {bad}; fi
mv -f "$t" "$d/vibed" || exit 1
"#,
        corrupt = UPLOAD_CORRUPT,
        bad = UPLOAD_BAD_BINARY,
        dir = crate::cli::remote_dir(),
    )
}

/// Size and lowercase-hex sha256 of the file at `path`.
pub fn file_digest(path: &Path) -> io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = match io::Read::read(&mut file, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok((size, hex))
}

/// The ssh program: `$VIBE_SSH`, else `ssh`.
pub fn ssh_program() -> OsString {
    std::env::var_os(SSH_ENV)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "ssh".into())
}

/// A `vibed` build: its crate version, wire protocol and CI build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VibedVersion {
    /// `major.minor.patch` (no build metadata).
    pub version: String,
    /// `None` for builds from before `--version` reported the protocol.
    pub protocol: Option<u32>,
    /// CI build number; `None` for local builds and older daemons.
    pub build: Option<u64>,
    /// Short commit of a CI build.
    pub commit: Option<String>,
}

impl VibedVersion {
    /// The daemon this GUI speaks to: the one bundled with it, built in
    /// the same CI run (same build number and commit).
    pub fn ours() -> Self {
        let info = crate::vibe_build_info();
        Self {
            version: info.version.clone(),
            protocol: Some(vibe_proto::PROTOCOL_VERSION),
            build: info.build,
            commit: info
                .build
                .and((!info.commit.is_empty()).then(|| info.short_commit().to_string())),
        }
    }

    /// The version as `--version` prints it: `0.1.0`, or
    /// `0.1.0+build.57.a1b2c3d` for a CI build.
    pub fn token(&self) -> String {
        match (self.build, &self.commit) {
            (Some(b), Some(c)) => format!("{}+build.{b}.{c}", self.version),
            (Some(b), None) => format!("{}+build.{b}", self.version),
            (None, _) => self.version.clone(),
        }
    }

    /// `0.1.0, protocol 6` or `0.1.0 build 57, protocol 13` (for use
    /// inside parentheses).
    pub fn short(&self) -> String {
        let version = match self.build {
            Some(b) => format!("{} build {b}", self.version),
            None => self.version.clone(),
        };
        match self.protocol {
            Some(p) => format!("{version}, protocol {p}"),
            None => version,
        }
    }

    /// `installed` is this very build: the same version and protocol, and
    /// the same build number when this one has one. A local build (no
    /// number) matches any build of its version and protocol.
    pub fn satisfied_by(&self, installed: &VibedVersion) -> bool {
        installed.version == self.version
            && installed.protocol == self.protocol
            && (self.build.is_none() || installed.build == self.build)
    }
}

/// The `--version` line after `vibed `: `0.1.0+build.57.a1b2c3d (protocol 13)`.
impl fmt::Display for VibedVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.protocol {
            Some(p) => write!(f, "{} (protocol {p})", self.token()),
            None => write!(f, "{} (unknown protocol)", self.token()),
        }
    }
}

/// `major.minor.patch` of a version (a `-pre`/`+build` suffix is ignored).
fn semver(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|n| n.parse::<u64>().ok());
    let t = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(t)
}

/// True if `installed` is a newer build than `want`: a higher protocol;
/// or the same (or unknown) protocol and a higher version; or the same
/// version and a higher CI build number (both must have one).
pub fn is_newer(installed: &VibedVersion, want: &VibedVersion) -> bool {
    match (installed.protocol, want.protocol) {
        (Some(a), Some(b)) if a != b => return a > b,
        // Builds without a protocol in `--version` predate ours.
        (None, Some(_)) => return false,
        _ => {}
    }
    match (semver(&installed.version), semver(&want.version)) {
        (Some(a), Some(b)) if a != b => a > b,
        (Some(_), Some(_)) => matches!((installed.build, want.build), (Some(a), Some(b)) if a > b),
        _ => false,
    }
}

/// Parse `vibed 0.1.0 (protocol 2)`, `vibed 0.1.0+build.57.a1b2c3d
/// (protocol 13)`, or the older `vibed 0.1.0`.
pub fn parse_version(line: &str) -> Option<VibedVersion> {
    let rest = line.trim().strip_prefix("vibed ")?.trim();
    let (token, tail) = match rest.split_once(char::is_whitespace) {
        Some((v, t)) => (v, t.trim()),
        None => (rest, ""),
    };
    if token.is_empty() || !token.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let (version, meta) = match token.split_once('+') {
        Some((v, m)) => (v, Some(m)),
        None => (token, None),
    };
    // `build.<n>[.<commit>]`; other metadata is ignored.
    let mut meta = meta
        .and_then(|m| m.strip_prefix("build."))
        .map(|m| m.split('.'))
        .into_iter()
        .flatten();
    let build = meta.next().and_then(|n| n.parse().ok());
    let commit = build
        .and(meta.next())
        .filter(|c| !c.is_empty())
        .map(String::from);
    let protocol = tail
        .strip_prefix("(protocol ")
        .and_then(|t| t.strip_suffix(')'))
        .and_then(|n| n.trim().parse().ok());
    Some(VibedVersion {
        version: version.into(),
        protocol,
        build,
        commit,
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

/// Parse [`probe_script`]'s output. Login noise printed by shell startup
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
    /// The server has a newer vibed than this GUI: leave it alone.
    ServerNewer(VibedVersion),
}

pub fn plan(probe: &Probe, want: &VibedVersion) -> Plan {
    match &probe.installed {
        None => Plan::Install {
            reason: "vibed is not installed".into(),
        },
        Some(v) if want.satisfied_by(v) => Plan::UpToDate,
        Some(v) if is_newer(v, want) => Plan::ServerNewer(v.clone()),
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
         server with `cargo build --release -p vibed` and copy it to {} \
         (see \"Server setup\" in the README).",
        crate::cli::remote_vibed()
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

/// ssh options for every call: no tty (binary protocol), no password
/// prompts (the GUI has no terminal for them), give up on an unreachable
/// host after 15 s instead of the TCP default of minutes, and notice a
/// dead connection within ~45 s (keepalives every 15 s, 3 missed).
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

/// `'…'` for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl RemoteShell for SshShell {
    fn command(&self, script: &str) -> Command {
        let mut cmd = Command::new(&self.program);
        // No console window flashing up for each ssh call (Windows GUI).
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            vibe_transport::CREATE_NO_WINDOW,
        );
        cmd.args(SSH_OPTIONS)
            .args(["--", &self.host])
            .arg(format!("sh -c {}", sh_quote(script)));
        cmd
    }

    fn describe(&self) -> String {
        format!("ssh {}", self.host)
    }
}

/// The WSL launcher (on PATH: `C:\\Windows\\System32\\wsl.exe`).
pub const WSL_PROGRAM: &str = "wsl.exe";

/// A WSL distro on this (Windows) computer:
/// `wsl.exe -d DISTRO --exec sh -c '<script>'`. `--exec` hands the
/// arguments to `sh` as Windows split them (the inverse of how std quotes
/// them), where `--` would pass the command line through the distro's
/// default shell, which re-parses quotes and `$`.
#[derive(Debug, Clone)]
pub struct WslShell {
    pub distro: String,
}

impl WslShell {
    pub fn new(distro: &str) -> Self {
        Self {
            distro: distro.into(),
        }
    }

    /// argv running `script` with `sh` in the distro.
    pub fn argv(&self, script: &str) -> Vec<OsString> {
        [
            WSL_PROGRAM,
            "-d",
            &self.distro,
            "--exec",
            "sh",
            "-c",
            script,
        ]
        .map(OsString::from)
        .to_vec()
    }
}

impl RemoteShell for WslShell {
    fn command(&self, script: &str) -> Command {
        let argv = self.argv(script);
        let mut cmd = Command::new(&argv[0]);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            vibe_transport::CREATE_NO_WINDOW,
        );
        cmd.args(&argv[1..]);
        cmd
    }

    fn describe(&self) -> String {
        format!("wsl -d {}", self.distro)
    }
}

/// `wsl.exe -l -q`: the installed distros, one per line (UTF-16LE, see
/// [`crate::logic::hosts::parse_wsl_list`]).
pub fn wsl_list_command() -> Command {
    let mut cmd = Command::new(WSL_PROGRAM);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut cmd,
        vibe_transport::CREATE_NO_WINDOW,
    );
    cmd.args(["-l", "-q"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// The installed WSL distros (without Docker Desktop's); empty when WSL
/// is missing, has none, or fails. Blocking (a process spawn): call it off
/// the UI thread.
pub fn wsl_distros() -> Vec<String> {
    match wsl_list_command().output() {
        Ok(out) if out.status.success() => crate::logic::hosts::parse_wsl_list(&out.stdout),
        Ok(out) => {
            log::info!("`wsl -l -q` failed ({}): no WSL distros", out.status);
            Vec::new()
        }
        Err(e) => {
            log::info!("no WSL ({e})");
            Vec::new()
        }
    }
}

/// What to do about the daemon running on this computer, given the
/// `vibed.exe` bundled with the GUI (Windows "This computer").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalPlan {
    /// It is the bundled build: keep it.
    Keep,
    /// Stop it, so the next attach starts the bundled one; `reason` is
    /// for the log.
    Restart { reason: String },
    /// It is newer than the bundled one (another, newer install started
    /// it): keep it, with a warning, never downgrade.
    KeepNewer(VibedVersion),
}

/// The running daemon's version from its `Welcome`: `daemon_version` (a
/// plain `0.1.0`, or with `+build.<n>.<commit>` metadata) and the protocol.
pub fn welcome_version(daemon_version: &str, protocol: u32) -> VibedVersion {
    parse_version(&format!("vibed {daemon_version} (protocol {protocol})")).unwrap_or_else(|| {
        VibedVersion {
            version: daemon_version.into(),
            protocol: Some(protocol),
            build: None,
            commit: None,
        }
    })
}

/// Compare the running daemon with the bundled `vibed.exe` (as
/// [`plan`] does for a server). CI build numbers only count when both
/// sides report one: a `Welcome` without build metadata can't tell builds
/// of one version apart, and restarting on every connect would end the
/// user's sessions each time.
pub fn local_plan(bundled: &VibedVersion, running: &VibedVersion) -> LocalPlan {
    let same = running.version == bundled.version
        && running.protocol == bundled.protocol
        && (running.build.is_none() || bundled.build.is_none() || running.build == bundled.build);
    if same {
        LocalPlan::Keep
    } else if is_newer(running, bundled) {
        LocalPlan::KeepNewer(running.clone())
    } else {
        LocalPlan::Restart {
            reason: format!("the daemon runs vibed {running}, vibe-gui ships {bundled}"),
        }
    }
}

/// Warning for [`LocalPlan::KeepNewer`].
pub fn local_newer_text(running: &VibedVersion, bundled: &VibedVersion) -> String {
    format!(
        "This computer runs a newer vibed ({}) than the one that ships with this app ({}); \
         update this app.",
        running.short(),
        bundled.short()
    )
}

/// Why the bundled `vibed` at `path` can't serve this GUI, if it can't:
/// `--version` printed `stdout` (unparseable, or another protocol).
pub fn check_bundled(path: &Path, stdout: &str) -> anyhow::Result<VibedVersion> {
    let line = stdout.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let Some(v) = parse_version(line) else {
        anyhow::bail!(
            "{} --version printed {:?}, not a vibed version. Reinstall Vibe IDE.",
            path.display(),
            line.trim()
        );
    };
    if v.protocol != Some(vibe_proto::PROTOCOL_VERSION) {
        anyhow::bail!(
            "{} is vibed {v}, but this vibe-gui speaks protocol {}: they come from different \
             builds. Reinstall Vibe IDE (or build vibed and vibe-gui from one checkout).",
            path.display(),
            vibe_proto::PROTOCOL_VERSION
        );
    }
    Ok(v)
}

/// The error when the local `vibed` (`vibed.exe` on Windows) can't be run:
/// it ships next to `vibe-gui`, so it is missing from this install (or this
/// is a development build without it).
pub fn missing_vibed_text(vibed: &Path, exe_dir: Option<&Path>) -> String {
    let next_to = exe_dir.map_or_else(
        || "next to vibe-gui".to_string(),
        |d| format!("next to vibe-gui in {}", d.display()),
    );
    let where_ = if vibed.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        format!("at {}", vibed.display())
    } else {
        format!("{next_to} or on PATH")
    };
    format!(
        "vibed.exe (the Vibe IDE daemon) was not found {where_}. It ships with Vibe IDE: \
         reinstall it. For a development build, run `cargo build -p vibed` and copy \
         vibed.exe {next_to}, or pass --vibed PATH."
    )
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

/// Returned (in the error chain) when `cancel` stopped [`run_script`].
#[derive(Debug, thiserror::Error)]
#[error("cancelled")]
pub struct Cancelled;

/// Run `script`, feeding it the file at `stdin` (or nothing). Once
/// `cancel` is set the child (e.g. ssh) is killed and this returns
/// [`Cancelled`].
pub fn run_script(
    shell: &dyn RemoteShell,
    script: &str,
    stdin: Option<&Path>,
    cancel: &AtomicBool,
) -> anyhow::Result<ShellOutput> {
    run_command(shell.command(script), &shell.describe(), stdin, cancel)
}

/// Run `cmd` (described as `describe` in errors) like [`run_script`]:
/// stdout and stderr captured, the file at `stdin` fed in (or nothing),
/// killed with [`Cancelled`] once `cancel` is set.
pub fn run_command(
    mut cmd: Command,
    describe: &str,
    stdin: Option<&Path>,
    cancel: &AtomicBool,
) -> anyhow::Result<ShellOutput> {
    if cancel.load(Ordering::SeqCst) {
        return Err(Cancelled.into());
    }
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not run `{describe}`"))?;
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
    let read_all = |pipe: Option<Box<dyn io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let stdout = read_all(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = read_all(child.stderr.take().map(|p| Box::new(p) as _));
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for `{describe}`"))?
        {
            break status;
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Cancelled.into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if let Some(f) = feeder {
        // A broken pipe here shows up as the script's failure below.
        let _ = f.join();
    }
    let text = |h: std::thread::JoinHandle<Vec<u8>>| {
        String::from_utf8_lossy(&h.join().unwrap_or_default()).into_owned()
    };
    Ok(ShellOutput {
        code: status.code(),
        stdout: text(stdout),
        stderr: text(stderr),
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
    /// `restart_failed`: stopping the old daemon failed (its stderr), so
    /// it may still run the old version.
    Installed {
        previous: Option<VibedVersion>,
        restart_failed: Option<String>,
    },
    /// The server has a newer vibed with our protocol: left alone, and the
    /// connection can go ahead.
    ServerNewer(VibedVersion),
}

impl Outcome {
    /// A non-fatal problem to show the user, if any.
    pub fn warning(&self) -> Option<String> {
        match self {
            Outcome::Installed {
                restart_failed: Some(why),
                ..
            } => Some(format!(
                "Installed vibed {}, but couldn't restart the server daemon; it's still \
                 running the old version. {why}",
                VibedVersion::ours().version
            )),
            Outcome::ServerNewer(v) => Some(newer_text(v)),
            _ => None,
        }
    }
}

fn newer_text(v: &VibedVersion) -> String {
    format!(
        "Server has a newer vibed ({}); update this app (it ships vibed {}).",
        v.short(),
        VibedVersion::ours().short()
    )
}

/// Make the server's `~/.vibe/bin/vibed` match `want` (see the module
/// docs). With `restart_if_current`, a current binary still gets its daemon
/// restarted (a handshake said the *running* daemon is out of date).
pub fn ensure_vibed(
    shell: &dyn RemoteShell,
    want: &VibedVersion,
    bundle_dirs: &[PathBuf],
    restart_if_current: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Step),
) -> anyhow::Result<Outcome> {
    progress(Step::Checking);
    let out = run_script(shell, &probe_script(), None, cancel)?;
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
    let mut plan = plan(&probe, want);
    // A dev build (its own remote dir) replaces a dev vibed that differs
    // from the one it ships, even with the same version: two dev builds of
    // one protocol can still disagree on a message's fields.
    if crate::cli::is_dev_remote()
        && plan == Plan::UpToDate
        && let Some(installed) = parse_installed_sha(&out.stdout)
        && let Ok(binary) = find_bundled(&probe, bundle_dirs)
        && let Ok((_, ours)) = file_digest(&binary)
        && ours != installed
    {
        plan = Plan::Install {
            reason: "this dev build ships a different vibed".into(),
        };
    }
    match plan {
        Plan::UpToDate if restart_if_current => {
            progress(Step::Restarting);
            let out = run_script(shell, &stop_script(), None, cancel)?;
            if out.code != Some(0) {
                return Err(failed("restarting the daemon", shell, &out));
            }
            Ok(Outcome::Restarted)
        }
        Plan::UpToDate => Ok(Outcome::UpToDate),
        Plan::ServerNewer(v) if v.protocol == want.protocol => {
            log::warn!("{}", newer_text(&v));
            Ok(Outcome::ServerNewer(v))
        }
        Plan::ServerNewer(v) => anyhow::bail!("{}", newer_text(&v)),
        Plan::Install { reason } => {
            log::info!("installing vibed {want}: {reason}");
            let binary = find_bundled(&probe, bundle_dirs)?;
            let (bytes, sha256) =
                file_digest(&binary).with_context(|| format!("reading {}", binary.display()))?;
            progress(Step::Uploading {
                version: want.version.clone(),
                bytes,
            });
            let script = upload_script(bytes, &sha256, want);
            let out = run_script(shell, &script, Some(&binary), cancel)?;
            if out.code != Some(0) {
                return Err(failed("uploading vibed", shell, &out));
            }
            progress(Step::Restarting);
            let out = run_script(shell, &stop_script(), None, cancel)?;
            let restart_failed = (out.code != Some(0)).then(|| {
                let why = tail(&out.stderr, STDERR_TAIL);
                log::warn!("installed vibed {want}, but stopping the old daemon failed: {why}");
                why
            });
            Ok(Outcome::Installed {
                previous: probe.installed,
                restart_failed,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_sha_is_read_from_the_probe() {
        let h = "bf92cd44435385f9fb737388c1b24c888e7f82a555540bc294e483e263492bc8";
        let out = format!("motd\nLinux x86_64\nvibed 0.1.0 (protocol 19)\nsha256 {h}\n");
        assert_eq!(parse_installed_sha(&out).as_deref(), Some(h));
        assert!(
            parse_probe(&out).unwrap().installed.is_some(),
            "still parses"
        );
        assert_eq!(
            parse_installed_sha("Linux x86_64\nmissing\nsha256 \n"),
            None
        );
        assert_eq!(parse_installed_sha("sha256 nothex"), None);
    }

    fn v(version: &str, protocol: Option<u32>) -> VibedVersion {
        VibedVersion {
            version: version.into(),
            protocol,
            build: None,
            commit: None,
        }
    }

    /// A CI build.
    fn vb(version: &str, protocol: u32, build: u64) -> VibedVersion {
        VibedVersion {
            version: version.into(),
            protocol: Some(protocol),
            build: Some(build),
            commit: Some(format!("c{build:06}")),
        }
    }

    #[test]
    fn versions_with_build_numbers_round_trip() {
        let ci = vb("0.1.0", 13, 57);
        assert_eq!(ci.to_string(), "0.1.0+build.57.c000057 (protocol 13)");
        assert_eq!(
            parse_version(&format!("vibed {ci}")),
            Some(ci.clone()),
            "what the bundled vibed prints"
        );
        assert_eq!(ci.short(), "0.1.0 build 57, protocol 13");
        assert_eq!(
            parse_version("vibed 0.1.0+build.58 (protocol 13)"),
            Some(VibedVersion {
                commit: None,
                ..vb("0.1.0", 13, 58)
            })
        );
        // Other build metadata: just the version.
        assert_eq!(
            parse_version("vibed 0.1.0+local.thing (protocol 13)"),
            Some(v("0.1.0", Some(13)))
        );
        assert_eq!(
            parse_version("vibed 0.1.0+build.x.abc (protocol 13)"),
            Some(v("0.1.0", Some(13)))
        );
        // Our own build: the line `vibed --version` prints.
        let ours = VibedVersion::ours();
        assert_eq!(ours.build, crate::vibe_build_info().build);
        assert_eq!(parse_version(&format!("vibed {ours}")), Some(ours));
    }

    /// A GUI from before build numbers reads a CI build's line as the
    /// plain version and protocol (its parser stops at whitespace), so it
    /// never mistakes a newer server for an old one.
    #[test]
    fn old_parsers_still_read_the_protocol() {
        let line = format!("vibed {}", vb("0.1.0", 13, 57));
        let rest = line.strip_prefix("vibed ").unwrap();
        let (_, tail) = rest.split_once(char::is_whitespace).unwrap();
        let protocol: Option<u32> = tail
            .strip_prefix("(protocol ")
            .and_then(|t| t.strip_suffix(')'))
            .and_then(|n| n.trim().parse().ok());
        assert_eq!(protocol, Some(13));
    }

    #[test]
    fn build_numbers_decide_between_ci_builds() {
        let probe = |installed: VibedVersion| Probe {
            os: "Linux".into(),
            arch: "x86_64".into(),
            installed: Some(installed),
        };
        let want = vb("0.1.0", 13, 57);
        assert_eq!(plan(&probe(want.clone()), &want), Plan::UpToDate);
        // An older CI build, or a local / pre-build-number one: upgrade.
        for older in [vb("0.1.0", 13, 56), v("0.1.0", Some(13))] {
            assert!(
                matches!(plan(&probe(older.clone()), &want), Plan::Install { .. }),
                "{older:?}"
            );
        }
        // A newer build is never downgraded: GUIs of builds 57 and 58
        // sharing a server leave 58 in place instead of taking turns.
        let newer = vb("0.1.0", 13, 58);
        assert_eq!(plan(&probe(newer.clone()), &want), Plan::ServerNewer(newer));
        let older_gui = vb("0.1.0", 13, 57);
        let newer_gui = vb("0.1.0", 13, 58);
        let after_newer = plan(&probe(newer_gui.clone()), &older_gui);
        assert!(matches!(after_newer, Plan::ServerNewer(_)));
        assert!(matches!(
            plan(&probe(older_gui.clone()), &newer_gui),
            Plan::Install { .. }
        ));
        // A local GUI build (no number) is happy with any build of its
        // version and protocol.
        let local = v("0.1.0", Some(13));
        assert_eq!(plan(&probe(vb("0.1.0", 13, 3)), &local), Plan::UpToDate);
        // Version and protocol still come first.
        assert!(matches!(
            plan(&probe(vb("0.1.0", 12, 99)), &want),
            Plan::Install { .. }
        ));
        assert!(matches!(
            plan(&probe(vb("0.2.0", 13, 1)), &want),
            Plan::ServerNewer(_)
        ));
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
    fn newer_servers_are_never_downgraded() {
        let want = v("0.2.0", Some(6));
        let probe = |installed: VibedVersion| Probe {
            os: "Linux".into(),
            arch: "x86_64".into(),
            installed: Some(installed),
        };
        for newer in [
            v("0.3.0", Some(6)),
            v("0.2.1", Some(6)),
            v("0.1.0", Some(7)),
        ] {
            assert_eq!(
                plan(&probe(newer.clone()), &want),
                Plan::ServerNewer(newer.clone())
            );
        }
        for older in [
            v("0.1.9", Some(6)),
            v("0.2.0", Some(5)),
            v("9.0.0", Some(5)),
            v("9.0.0", None),
            v("0.2.0-dev", Some(6)),
            v("garbage", Some(6)),
        ] {
            assert!(
                matches!(plan(&probe(older.clone()), &want), Plan::Install { .. }),
                "{older:?}"
            );
        }
        assert_eq!(semver("1.2.3-rc.1"), Some((1, 2, 3)));
        assert_eq!(semver("1.2"), None);
    }

    #[test]
    fn digests_match_sha256sum() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("f");
        std::fs::write(&p, "abc").unwrap();
        assert_eq!(
            file_digest(&p).unwrap(),
            (
                3,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()
            )
        );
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
                "-o",
                "ConnectTimeout=15",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "box",
                r#"sh -c 'echo '\''hi'\''; uname'"#
            ]
        );
        assert_eq!(cmd.get_program(), "ssh");
    }

    #[test]
    fn wsl_commands_exec_sh_in_the_distro() {
        let shell = WslShell::new("Ubuntu-24.04");
        let cmd = shell.command("echo 'hi'; uname");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(cmd.get_program(), "wsl.exe");
        assert_eq!(
            args,
            [
                "-d",
                "Ubuntu-24.04",
                "--exec",
                "sh",
                "-c",
                "echo 'hi'; uname"
            ]
        );
        assert_eq!(shell.describe(), "wsl -d Ubuntu-24.04");
        let list = wsl_list_command();
        assert_eq!(list.get_program(), "wsl.exe");
        assert_eq!(list.get_args().collect::<Vec<_>>(), ["-l", "-q"]);
    }

    #[test]
    fn local_daemon_is_restarted_unless_it_is_the_bundled_build() {
        let bundled = vb("0.1.0", 13, 57);
        // Today's Welcome: no build metadata. Same version and protocol: keep.
        let plain = welcome_version("0.1.0", 13);
        assert_eq!(plain, v("0.1.0", Some(13)));
        assert_eq!(local_plan(&bundled, &plain), LocalPlan::Keep);
        // With build metadata, the build number decides.
        let running = welcome_version("0.1.0+build.57.c000057", 13);
        assert_eq!(running, bundled);
        assert_eq!(local_plan(&bundled, &running), LocalPlan::Keep);
        let older = welcome_version("0.1.0+build.50.abc", 13);
        assert!(matches!(
            local_plan(&bundled, &older),
            LocalPlan::Restart { .. }
        ));
        // An older version or protocol: restart.
        for older in [v("0.0.9", Some(13)), v("0.1.0", Some(12))] {
            assert!(
                matches!(local_plan(&bundled, &older), LocalPlan::Restart { .. }),
                "{older:?}"
            );
        }
        // A newer one (another install started it): never downgraded.
        for newer in [
            welcome_version("0.2.0", 13),
            welcome_version("0.1.0+build.58.x", 13),
            welcome_version("0.1.0", 14),
        ] {
            assert_eq!(
                local_plan(&bundled, &newer),
                LocalPlan::KeepNewer(newer.clone())
            );
        }
        let text = local_newer_text(&welcome_version("0.2.0", 13), &bundled);
        assert!(text.contains("0.2.0, protocol 13"), "{text}");
        // Garbage in the Welcome: not ours, restart.
        let odd = welcome_version("weird", 13);
        assert_eq!(odd.version, "weird");
        assert!(matches!(
            local_plan(&bundled, &odd),
            LocalPlan::Restart { .. }
        ));
    }

    #[test]
    fn bundled_vibed_must_speak_our_protocol() {
        let p = Path::new("C:/Vibe/vibed.exe");
        let ours = format!("vibed 0.1.0 (protocol {})\n", vibe_proto::PROTOCOL_VERSION);
        assert_eq!(
            check_bundled(p, &ours).unwrap().protocol,
            Some(vibe_proto::PROTOCOL_VERSION)
        );
        let other = format!(
            "vibed 0.1.0 (protocol {})",
            vibe_proto::PROTOCOL_VERSION + 1
        );
        let err = format!("{:#}", check_bundled(p, &other).unwrap_err());
        assert!(err.contains("different builds"), "{err}");
        let err = format!("{:#}", check_bundled(p, "oops").unwrap_err());
        assert!(err.contains("not a vibed version"), "{err}");
    }

    #[test]
    fn missing_vibed_says_where_and_what_to_do() {
        let dir = Path::new("C:/Program Files/Vibe IDE");
        let t = missing_vibed_text(&dir.join("vibed.exe"), Some(dir));
        assert!(
            t.contains("not found at C:/Program Files/Vibe IDE/vibed.exe"),
            "{t}"
        );
        assert!(t.contains("reinstall"), "{t}");
        assert!(t.contains("cargo build -p vibed"), "{t}");
        let t = missing_vibed_text(Path::new("vibed"), Some(dir));
        assert!(
            t.contains("not found next to vibe-gui in C:/Program Files/Vibe IDE or on PATH"),
            "{t}"
        );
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
