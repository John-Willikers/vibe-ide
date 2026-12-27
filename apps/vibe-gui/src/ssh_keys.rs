//! Key setup: move an ssh host that only takes a password onto key login,
//! the way `ssh-copy-id` does (Windows' OpenSSH has no `ssh-copy-id`, and
//! Windows 10's can't be fed a password from a GUI).
//!
//! - [`KeySetup::probe`]: does key login already work, and if not, which
//!   auth methods does the server offer?
//! - [`KeySetup::password_check`]: key login works; does the server still
//!   take passwords (the "Password login is on" tip)?
//! - [`KeySetup::ensure_key`]: the user's key (the first `IdentityFile`
//!   with a `.pub`), or a new passphrase-less `~/.ssh/id_ed25519` made with
//!   `ssh-keygen`. An existing key is never touched.
//! - [`KeySetup::install_key`]: one login with the password (russh,
//!   password or keyboard-interactive) appends the public key to the
//!   server's `~/.ssh/authorized_keys` unless it is there, then
//!   [`KeySetup::verify`] checks that the system ssh logs in with
//!   `BatchMode=yes`. The password stays in memory for that call only
//!   ([`Password`] wipes it on drop) and is never logged.
//!
//! The host is resolved with `ssh -G`, so `~/.ssh/config` aliases work;
//! hosts behind a `ProxyJump`/`ProxyCommand` are refused with a hint to run
//! `ssh-copy-id` by hand. Everything here is blocking and takes a `cancel`
//! flag (set it to stop: the child is killed, the connection dropped); run
//! it off the UI thread. The russh login runs on its own small tokio
//! runtime. The pure parts are in [`crate::logic::ssh_keys`].

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client;
use russh::keys::{HashAlg, PublicKeyOrCertificate};

use crate::bootstrap::{self, Cancelled, SSH_OPTIONS, ShellOutput};
use crate::logic::key_setup::SetupStep;
use crate::logic::ssh_keys::{self as logic, AuthMethods, HostConfig};

/// The one-time password: wiped from memory when dropped.
pub type Password = zeroize::Zeroizing<String>;

/// Env var: the `ssh-keygen` to run (default: next to [`bootstrap::ssh_program`]
/// when that is a path, else `ssh-keygen` from PATH).
pub const SSH_KEYGEN_ENV: &str = "VIBE_SSH_KEYGEN";

/// How long the password login may take to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the whole password login and install may take.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(60);

/// What [`KeySetup::probe`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// `ssh -o BatchMode=yes host true` already works.
    KeyWorks,
    /// Key login fails; the server offers `methods`. `unsupported` says
    /// why [`KeySetup::install_key`] can't help (a proxy host, or no
    /// password login), when it can't.
    NeedsKey {
        methods: AuthMethods,
        unsupported: Option<String>,
    },
}

/// What [`KeySetup::password_check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordCheck {
    /// What the server offers to a client that has not logged in yet.
    pub methods: AuthMethods,
    /// `uname -sr` on the server (`Linux 6.8.0-1012-aws`); empty when it
    /// has no `uname`.
    pub uname: String,
}

/// The user's key pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// The private key file (the public one is `<path>.pub`).
    pub path: PathBuf,
    /// The public key line (`ssh-ed25519 AAAA… vibe-ide@pc`).
    pub public: String,
    /// `SHA256:…` (empty when the key type isn't one russh reads).
    pub fingerprint: String,
    /// Made just now by [`KeySetup::ensure_key`].
    pub created: bool,
}

/// The key [`KeySetup::install_key`] would use, found without making one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedKey {
    Existing(KeyInfo),
    /// No key yet: one would be created here.
    New(PathBuf),
}

/// A successful [`KeySetup::install_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub key: KeyInfo,
    /// False when the key was in `authorized_keys` already.
    pub added: bool,
}

/// Why a key setup step failed. Each message is shown to the user as is;
/// none of them ever holds the password.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeySetupError {
    #[error("cancelled")]
    Cancelled,
    /// `ssh -G` failed (a bad `~/.ssh/config`, say).
    #[error("could not read the ssh settings for {host}: {reason}")]
    Resolve { host: String, reason: String },
    #[error("{0}")]
    ProxyUnsupported(String),
    /// Connecting failed (refused, timed out, unknown host name…).
    #[error("could not connect to {host}: {reason}")]
    Connect { host: String, reason: String },
    /// The server offers neither password nor keyboard-interactive login.
    #[error(
        "{host} doesn't accept password logins, so the key can't be installed from here. \
         Add the public key to ~/.ssh/authorized_keys on the server another way."
    )]
    NoPasswordLogin { host: String },
    #[error("the server refused the password for {user}@{host}")]
    WrongPassword { user: String, host: String },
    /// The host key is not in known_hosts: show `fingerprint` and, once
    /// the user confirms it, call [`KeySetup::install_key`] again with it.
    #[error("{host}'s host key is not known yet ({fingerprint}); confirm it to continue")]
    HostKeyUnknown { host: String, fingerprint: String },
    /// The host key differs from the one in known_hosts.
    #[error(
        "host key changed: {host} now presents {fingerprint}, which doesn't match \
         {known_hosts} line {line}. This could be an attack, or the server was reinstalled. \
         If you trust the change, remove the old entry with `ssh-keygen -R {host}` and try again."
    )]
    HostKeyChanged {
        host: String,
        fingerprint: String,
        known_hosts: String,
        line: usize,
    },
    /// Finding, reading or making the local key failed.
    #[error("{0}")]
    Key(String),
    /// The remote `authorized_keys` update failed.
    #[error("could not add the key on the server: {0}")]
    Install(String),
    /// Key login still fails after the install; `hint` says what to check.
    #[error("{hint}")]
    VerifyFailed { hint: String },
}

impl From<anyhow::Error> for KeySetupError {
    fn from(e: anyhow::Error) -> Self {
        if e.is::<Cancelled>() {
            KeySetupError::Cancelled
        } else {
            KeySetupError::Key(format!("{e:#}"))
        }
    }
}

type Result<T> = std::result::Result<T, KeySetupError>;

/// Where the engine finds ssh and the user's files.
#[derive(Debug, Clone)]
pub struct KeySetup {
    /// The ssh program ([`bootstrap::ssh_program`]).
    pub ssh: OsString,
    /// Arguments put before every ssh call (tests: `-F <config>`).
    pub ssh_args: Vec<OsString>,
    pub keygen: OsString,
    /// The home dir `~` stands for (`%USERPROFILE%` on Windows).
    pub home: PathBuf,
    /// The new key's comment: `vibe-ide@<pc name>`.
    pub comment: String,
}

impl KeySetup {
    /// The system's ssh, ssh-keygen and home dir.
    pub fn system() -> Result<Self> {
        let home = dirs::home_dir()
            .ok_or_else(|| KeySetupError::Key("could not find your home folder".into()))?;
        let ssh = bootstrap::ssh_program();
        Ok(Self {
            keygen: keygen_program(&ssh),
            ssh,
            ssh_args: Vec::new(),
            home,
            comment: logic::key_comment(&sysinfo::System::host_name().unwrap_or_default()),
        })
    }

    fn ssh_command(&self) -> Command {
        let mut cmd = Command::new(&self.ssh);
        no_window(&mut cmd);
        cmd.args(&self.ssh_args);
        cmd
    }

    fn run(&self, cmd: Command, describe: &str, cancel: &AtomicBool) -> Result<ShellOutput> {
        bootstrap::run_command(cmd, describe, None, cancel).map_err(|e| {
            if e.is::<Cancelled>() {
                KeySetupError::Cancelled
            } else {
                KeySetupError::Connect {
                    host: describe.into(),
                    reason: format!("{e:#}"),
                }
            }
        })
    }

    /// `ssh -G <host>`: what ssh would connect to.
    pub fn resolve(&self, host: &str, cancel: &AtomicBool) -> Result<HostConfig> {
        let mut cmd = self.ssh_command();
        cmd.args(["-G", "--", host]);
        let out = self.run(cmd, &format!("ssh -G {host}"), cancel)?;
        let resolve_err = |reason: String| KeySetupError::Resolve {
            host: host.into(),
            reason,
        };
        if out.code != Some(0) {
            return Err(resolve_err(logic::last_line(&out.stderr).to_string()));
        }
        logic::parse_ssh_g(&out.stdout).ok_or_else(|| resolve_err("no hostname in `ssh -G`".into()))
    }

    /// `ssh -o BatchMode=yes … <host> true`, with the GUI's own options.
    fn batch_true(&self, host: &str, cancel: &AtomicBool) -> Result<ShellOutput> {
        let mut cmd = self.ssh_command();
        cmd.args(SSH_OPTIONS).args(["--", host, "true"]);
        self.run(cmd, &format!("ssh {host}"), cancel)
    }

    /// Does key login work on `host`, and if not, what does it offer?
    /// Unreachable hosts are a [`KeySetupError::Connect`].
    pub fn probe(&self, host: &str, cancel: &AtomicBool) -> Result<Probe> {
        let first = self.batch_true(host, cancel)?;
        if first.code == Some(0) {
            return Ok(Probe::KeyWorks);
        }
        if logic::is_unreachable(&first.stderr) {
            return Err(KeySetupError::Connect {
                host: host.into(),
                reason: logic::last_line(&first.stderr).to_string(),
            });
        }
        let out = self.no_auth(host, cancel)?;
        let Some(methods) = logic::parse_denied_methods(&out.stderr) else {
            let reason = match logic::last_line(&first.stderr) {
                "" => logic::last_line(&out.stderr).to_string(),
                l => l.to_string(),
            };
            return Err(KeySetupError::Connect {
                host: host.into(),
                reason,
            });
        };
        let unsupported = match self.resolve(host, cancel) {
            Ok(HostConfig {
                proxy: Some(proxy), ..
            }) => Some(logic::proxy_unsupported(host, &proxy)),
            Err(KeySetupError::Cancelled) => return Err(KeySetupError::Cancelled),
            Err(e) => Some(e.to_string()),
            Ok(_) if !methods.can_install() => {
                Some(KeySetupError::NoPasswordLogin { host: host.into() }.to_string())
            }
            Ok(_) => None,
        };
        Ok(Probe::NeedsKey {
            methods,
            unsupported,
        })
    }

    /// Ask for no auth at all: the server answers with its method list
    /// (stderr's `Permission denied (...)`). Host keys aren't checked (or
    /// learned) here: nothing is sent.
    fn no_auth(&self, host: &str, cancel: &AtomicBool) -> Result<ShellOutput> {
        let mut cmd = self.ssh_command();
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "PreferredAuthentications=none",
        ])
        .args(["-o", "ConnectTimeout=15", "-o", "LogLevel=ERROR"])
        .args(["-o", "StrictHostKeyChecking=no"])
        .arg("-o")
        .arg(format!("UserKnownHostsFile={NULL_DEVICE}"))
        .arg("-o")
        .arg(format!("GlobalKnownHostsFile={NULL_DEVICE}"))
        .args(["--", host, "true"]);
        self.run(cmd, &format!("ssh {host}"), cancel)
    }

    /// On a host key login works on: does the server still take
    /// passwords, and what is it (`uname -sr`)? `None` when key login
    /// fails or the server's method list can't be read. Needs no root.
    pub fn password_check(&self, host: &str, cancel: &AtomicBool) -> Result<Option<PasswordCheck>> {
        let mut cmd = self.ssh_command();
        cmd.args(SSH_OPTIONS).args(["--", host, "uname -sr"]);
        let uname = self.run(cmd, &format!("ssh {host}"), cancel)?;
        // 255: ssh itself failed (no key login). Anything else logged in;
        // a failing `uname` is a server without one (Windows).
        if uname.code == Some(255) || uname.code.is_none() {
            return Ok(None);
        }
        let out = self.no_auth(host, cancel)?;
        Ok(
            logic::parse_denied_methods(&out.stderr).map(|methods| PasswordCheck {
                methods,
                uname: if uname.code == Some(0) {
                    uname.stdout.trim().to_string()
                } else {
                    String::new()
                },
            }),
        )
    }

    /// The default key (no host config): see [`KeySetup::ensure_key_for`].
    pub fn ensure_key(&self, cancel: &AtomicBool) -> Result<KeyInfo> {
        self.ensure_key_in(&[], cancel)
    }

    /// The key ssh uses for `cfg`: the first of its `IdentityFile`s (or
    /// `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`) that has a `.pub`, else a
    /// new passphrase-less ed25519 key in the first free one of those.
    pub fn ensure_key_for(&self, cfg: &HostConfig, cancel: &AtomicBool) -> Result<KeyInfo> {
        self.ensure_key_in(&cfg.identity_files, cancel)
    }

    /// The key [`install_key`](Self::install_key) would use for `host`
    /// (see [`ensure_key_for`](Self::ensure_key_for)), without making one.
    pub fn planned_key(&self, host: &str, cancel: &AtomicBool) -> Result<PlannedKey> {
        let cfg = self.resolve(host, cancel)?;
        self.planned_key_in(&cfg.identity_files)
    }

    /// The key used for hosts with no `IdentityFile` of their own (the
    /// first of `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa` with a `.pub`),
    /// or where [`ensure_key`](Self::ensure_key) would make one. Creates
    /// nothing.
    pub fn default_key(&self) -> Result<PlannedKey> {
        self.planned_key_in(&[])
    }

    fn planned_key_in(&self, identity_files: &[String]) -> Result<PlannedKey> {
        let candidates = logic::key_candidates(identity_files, &self.home);
        let exists = |p: &Path| p.exists();
        if let Some(path) = logic::pick_existing_key(&candidates, exists) {
            return read_key(path, false).map(PlannedKey::Existing);
        }
        match logic::new_key_path(&candidates, exists) {
            Some(path) => Ok(PlannedKey::New(path)),
            None => Err(KeySetupError::Key(format!(
                "{} exists without its .pub file. Recreate the public key with \
                 `ssh-keygen -y -f {0} > {0}.pub`.",
                candidates[0].display()
            ))),
        }
    }

    fn ensure_key_in(&self, identity_files: &[String], cancel: &AtomicBool) -> Result<KeyInfo> {
        let path = match self.planned_key_in(identity_files)? {
            PlannedKey::Existing(key) => return Ok(key),
            PlannedKey::New(path) => path,
        };
        if let Some(dir) = path.parent() {
            make_ssh_dir(dir)?;
        }
        log::info!("ssh key setup: creating {}", path.display());
        let mut cmd = Command::new(&self.keygen);
        no_window(&mut cmd);
        cmd.args(["-q", "-t", "ed25519", "-N", "", "-C", &self.comment, "-f"])
            .arg(&path);
        let out = bootstrap::run_command(cmd, "ssh-keygen", None, cancel)?;
        if out.code != Some(0) {
            return Err(KeySetupError::Key(format!(
                "ssh-keygen failed: {}",
                logic::last_line(&out.stderr)
            )));
        }
        read_key(path, true)
    }

    /// Install the user's key on `host` with one password login, then
    /// [`verify`](Self::verify) it. `accept_host_key` is the fingerprint
    /// the user confirmed after a [`KeySetupError::HostKeyUnknown`]: that
    /// key is then added to known_hosts.
    pub fn install_key(
        &self,
        host: &str,
        password: &Password,
        accept_host_key: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<Installed> {
        self.install_key_with(host, password, accept_host_key, cancel, &|_| {})
    }

    /// [`install_key`](Self::install_key), calling `progress` as each step
    /// starts ([`SetupStep::CreatingKey`] only when a key is made).
    pub fn install_key_with(
        &self,
        host: &str,
        password: &Password,
        accept_host_key: Option<&str>,
        cancel: &AtomicBool,
        progress: &dyn Fn(SetupStep),
    ) -> Result<Installed> {
        progress(SetupStep::LoggingIn);
        let cfg = self.resolve(host, cancel)?;
        if let Some(proxy) = &cfg.proxy {
            return Err(KeySetupError::ProxyUnsupported(logic::proxy_unsupported(
                host, proxy,
            )));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(KeySetupError::Cancelled);
        }
        log::info!(
            "ssh key setup: logging in to {}@{}:{} with a password",
            cfg.user,
            cfg.hostname,
            cfg.port
        );
        let check = HostKeyCheck {
            name: cfg.known_hosts_name().to_string(),
            port: cfg.port,
            files: self.known_hosts_files(&cfg),
            accept: accept_host_key.map(str::to_string),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| KeySetupError::Key(format!("could not start the ssh client: {e}")))?;
        // Log in first: no key is made for a wrong password or a host key
        // the user hasn't confirmed yet.
        let mut session = runtime.block_on(async {
            tokio::select! {
                r = tokio::time::timeout(INSTALL_TIMEOUT, login(&cfg, password, check)) => {
                    r.unwrap_or_else(|_| Err(KeySetupError::Connect {
                        host: cfg.hostname.clone(),
                        reason: "timed out".into(),
                    }))
                }
                _ = cancelled(cancel) => Err(KeySetupError::Cancelled),
            }
        })?;
        if matches!(
            self.planned_key_in(&cfg.identity_files),
            Ok(PlannedKey::New(_))
        ) {
            progress(SetupStep::CreatingKey);
        }
        let key = self.ensure_key_for(&cfg, cancel)?;
        progress(SetupStep::InstallingKey);
        log::info!("ssh key setup: installing {} on {host}", key.fingerprint);
        let added = runtime.block_on(async {
            tokio::select! {
                r = tokio::time::timeout(INSTALL_TIMEOUT, append_key(&mut session, &key.public)) => {
                    r.unwrap_or_else(|_| Err(KeySetupError::Install("timed out".into())))
                }
                _ = cancelled(cancel) => Err(KeySetupError::Cancelled),
            }
        })?;
        log::info!(
            "ssh key setup: key {} on {host}",
            if added { "added" } else { "was already" }
        );
        progress(SetupStep::CheckingKey);
        self.verify(host, cancel)?;
        Ok(Installed { key, added })
    }

    /// Key login with the system ssh (`BatchMode=yes … true`), as the GUI
    /// connects.
    pub fn verify(&self, host: &str, cancel: &AtomicBool) -> Result<()> {
        let out = self.batch_true(host, cancel)?;
        if out.code == Some(0) {
            Ok(())
        } else {
            log::warn!(
                "ssh key setup: key login to {host} still fails: {}",
                logic::last_line(&out.stderr)
            );
            Err(KeySetupError::VerifyFailed {
                hint: logic::verify_hint(&out.stderr),
            })
        }
    }

    /// The `userknownhostsfile`s, expanded (`~/.ssh/known_hosts` when ssh
    /// listed none). The first is where new keys are learned.
    fn known_hosts_files(&self, cfg: &HostConfig) -> Vec<PathBuf> {
        let files: Vec<PathBuf> = cfg
            .user_known_hosts
            .iter()
            .filter(|f| !f.eq_ignore_ascii_case("none"))
            .map(|f| logic::expand_path(f, &self.home))
            .collect();
        if files.is_empty() {
            vec![self.home.join(".ssh").join("known_hosts")]
        } else {
            files
        }
    }
}

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

fn no_window(cmd: &mut Command) {
    // No console window flashing up (Windows GUI).
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, vibe_transport::CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

/// [`SSH_KEYGEN_ENV`], else `ssh-keygen` next to `ssh` when that is a
/// path, else `ssh-keygen`.
fn keygen_program(ssh: &OsString) -> OsString {
    if let Some(p) = std::env::var_os(SSH_KEYGEN_ENV).filter(|p| !p.is_empty()) {
        return p;
    }
    let ssh = Path::new(ssh);
    let name = if cfg!(windows) {
        "ssh-keygen.exe"
    } else {
        "ssh-keygen"
    };
    match ssh.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) if dir.join(name).exists() => dir.join(name).into_os_string(),
        _ => "ssh-keygen".into(),
    }
}

/// `~/.ssh` (or the key's folder), private to the user on unix.
fn make_ssh_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| KeySetupError::Key(format!("could not create {}: {e}", dir.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn read_key(path: PathBuf, created: bool) -> Result<KeyInfo> {
    let pub_path = logic::pub_path(&path);
    let text = std::fs::read_to_string(&pub_path)
        .map_err(|e| KeySetupError::Key(format!("could not read {}: {e}", pub_path.display())))?;
    let public = logic::parse_public_key(&text).ok_or_else(|| {
        KeySetupError::Key(format!("{} is not an ssh public key", pub_path.display()))
    })?;
    let fingerprint = russh::keys::PublicKey::from_openssh(&public)
        .map(|k| k.fingerprint(HashAlg::Sha256).to_string())
        .unwrap_or_default();
    Ok(KeyInfo {
        path,
        public,
        fingerprint,
        created,
    })
}

/// Resolves once `cancel` is set.
async fn cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How the russh client judges the server's host key.
#[derive(Debug, Clone)]
struct HostKeyCheck {
    /// The name (and port) the key is recorded under.
    name: String,
    port: u16,
    /// known_hosts files; new keys go into the first.
    files: Vec<PathBuf>,
    /// The fingerprint the user confirmed.
    accept: Option<String>,
}

impl HostKeyCheck {
    /// The host as known_hosts writes it: `name`, or `[name]:port`.
    fn label(&self) -> String {
        if self.port == 22 {
            self.name.clone()
        } else {
            format!("[{}]:{}", self.name, self.port)
        }
    }

    /// The algorithms of the host keys known for this host, so the server
    /// is asked for one of those (as OpenSSH does) rather than a newer
    /// type the user would have to confirm again.
    fn known_algorithms(&self) -> Vec<russh::keys::Algorithm> {
        let mut out = Vec::new();
        for file in &self.files {
            if let Ok(keys) =
                russh::keys::known_hosts::known_host_keys_path(&self.name, self.port, file)
            {
                out.extend(keys.into_iter().map(|(_, k)| k.algorithm()));
            }
        }
        out
    }

    /// `Ok` when the key is in known_hosts, or is the one the user
    /// confirmed (then it is learned, into the first file). A different
    /// key of the same type is [`KeySetupError::HostKeyChanged`]; a key
    /// not recorded at all is [`KeySetupError::HostKeyUnknown`].
    fn check(&self, key: &PublicKeyOrCertificate) -> Result<()> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Err(KeySetupError::Connect {
                host: self.label(),
                reason: "the server presents a host certificate, which automatic key setup \
                         doesn't support; run `ssh-copy-id` in a terminal"
                    .into(),
            });
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        for file in &self.files {
            match russh::keys::known_hosts::check_known_hosts_path(&self.name, self.port, key, file)
            {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(russh::keys::Error::KeyChanged { line }) => {
                    log::warn!(
                        "ssh key setup: host key of {} changed ({}:{line})",
                        self.label(),
                        file.display()
                    );
                    return Err(KeySetupError::HostKeyChanged {
                        host: self.label(),
                        fingerprint,
                        known_hosts: file.display().to_string(),
                        line,
                    });
                }
                // A line russh can't read (a key type it lacks): skip the
                // file rather than fail.
                Err(e) => log::warn!("ssh key setup: could not read {}: {e}", file.display()),
            }
        }
        if self.accept.as_deref() != Some(fingerprint.as_str()) {
            return Err(KeySetupError::HostKeyUnknown {
                host: self.label(),
                fingerprint,
            });
        }
        let file = self.files.first().ok_or_else(|| {
            KeySetupError::Key("no known_hosts file to record the host key".into())
        })?;
        russh::keys::known_hosts::learn_known_hosts_path(&self.name, self.port, key, file)
            .map_err(|e| {
                KeySetupError::Key(format!(
                    "could not add the host key to {}: {e}",
                    file.display()
                ))
            })?;
        log::info!(
            "ssh key setup: added {}'s host key {fingerprint} to {}",
            self.label(),
            file.display()
        );
        Ok(())
    }
}

/// `default` narrowed to the families in `known` (any RSA hash counts as
/// RSA), or all of `default` when none is known or none matches.
fn prefer_known(
    default: &[russh::keys::Algorithm],
    known: &[russh::keys::Algorithm],
) -> Vec<russh::keys::Algorithm> {
    use russh::keys::Algorithm;
    let same = |a: &Algorithm, k: &Algorithm| match (a, k) {
        (Algorithm::Rsa { .. }, Algorithm::Rsa { .. }) => true,
        _ => a == k,
    };
    let narrowed: Vec<Algorithm> = default
        .iter()
        .filter(|a| known.iter().any(|k| same(a, k)))
        .cloned()
        .collect();
    if narrowed.is_empty() {
        default.to_vec()
    } else {
        narrowed
    }
}

/// The russh client: checks the host key and keeps why it was refused.
struct Client {
    check: HostKeyCheck,
    refused: Arc<Mutex<Option<KeySetupError>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        match self.check.check(server_public_key) {
            Ok(()) => Ok(true),
            Err(e) => {
                *self.refused.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                Ok(false)
            }
        }
    }
}

/// Connect to `cfg` (checking the host key) and log in with `password`.
async fn login(
    cfg: &HostConfig,
    password: &Password,
    check: HostKeyCheck,
) -> Result<client::Handle<Client>> {
    let host = cfg.hostname.clone();
    let connect_err = |reason: String| KeySetupError::Connect {
        host: host.clone(),
        reason,
    };
    let known = check.known_algorithms();
    let refused = Arc::new(Mutex::new(None));
    let client = Client {
        check,
        refused: refused.clone(),
    };
    let mut config = client::Config::default();
    config.inactivity_timeout = Some(INSTALL_TIMEOUT);
    config.preferred.key = prefer_known(&config.preferred.key, &known).into();
    let config = Arc::new(config);
    let connect = client::connect(config, (cfg.hostname.as_str(), cfg.port), client);
    let mut session = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Err(_) => return Err(connect_err("timed out".into())),
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            if let Some(why) = refused.lock().unwrap_or_else(|p| p.into_inner()).take() {
                return Err(why);
            }
            return Err(connect_err(e.to_string()));
        }
    };

    if !authenticate(&mut session, cfg, password).await? {
        return Err(KeySetupError::WrongPassword {
            user: cfg.user.clone(),
            host: cfg.hostname.clone(),
        });
    }
    Ok(session)
}

/// Append `public_key` over the logged-in `session`, then disconnect.
/// True when it was added, false when it was there already.
async fn append_key(session: &mut client::Handle<Client>, public_key: &str) -> Result<bool> {
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| KeySetupError::Install(e.to_string()))?;
    channel
        .exec(true, logic::install_command(public_key))
        .await
        .map_err(|e| KeySetupError::Install(e.to_string()))?;
    let (mut stdout, mut stderr, mut code) = (Vec::new(), Vec::new(), None);
    while let Some(msg) = channel.wait().await {
        match msg {
            russh::ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
            russh::ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
            russh::ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
            _ => {}
        }
    }
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    match (code, stdout.trim()) {
        (Some(0), out) if out.ends_with(logic::ADDED) => Ok(true),
        (Some(0), out) if out.ends_with(logic::PRESENT) => Ok(false),
        _ => {
            let why = match logic::last_line(&stderr) {
                "" => match code {
                    Some(c) => format!("the install command failed with exit status {c}"),
                    None => "the install command ended without an exit status".into(),
                },
                l => l.to_string(),
            };
            Err(KeySetupError::Install(why))
        }
    }
}

/// Password login, then keyboard-interactive (answering its password
/// prompts) for servers that only enable that. False when the server
/// refused the password; [`KeySetupError::NoPasswordLogin`] when it takes
/// neither method.
async fn authenticate(
    session: &mut client::Handle<Client>,
    cfg: &HostConfig,
    password: &Password,
) -> Result<bool> {
    use russh::MethodKind;
    use russh::client::KeyboardInteractiveAuthResponse as Kbd;

    let auth_err = |e: russh::Error| KeySetupError::Connect {
        host: cfg.hostname.clone(),
        reason: e.to_string(),
    };
    // russh takes owned Strings; these copies are not wiped (nothing
    // in this process logs or keeps them).
    let first = session
        .authenticate_password(cfg.user.clone(), password.as_str().to_string())
        .await
        .map_err(auth_err)?;
    let remaining = match first {
        russh::client::AuthResult::Success => return Ok(true),
        russh::client::AuthResult::Failure {
            remaining_methods, ..
        } => remaining_methods,
    };
    if !remaining.contains(&MethodKind::KeyboardInteractive) {
        return if remaining.contains(&MethodKind::Password) {
            Ok(false)
        } else {
            Err(KeySetupError::NoPasswordLogin {
                host: cfg.hostname.clone(),
            })
        };
    }
    let mut reply = session
        .authenticate_keyboard_interactive_start(cfg.user.clone(), None)
        .await
        .map_err(auth_err)?;
    // PAM may ask more than once (an empty round, then the password).
    for _ in 0..5 {
        match reply {
            Kbd::Success => return Ok(true),
            Kbd::Failure { .. } => return Ok(false),
            Kbd::InfoRequest { prompts, .. } => {
                let answers = prompts
                    .iter()
                    .map(|p| {
                        if p.echo {
                            String::new()
                        } else {
                            password.as_str().to_string()
                        }
                    })
                    .collect();
                reply = session
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(auth_err)?;
            }
        }
    }
    Ok(false)
}

/// [`KeySetup::probe`] with the system's ssh.
pub fn probe(host: &str, cancel: &AtomicBool) -> Result<Probe> {
    KeySetup::system()?.probe(host, cancel)
}

/// [`KeySetup::password_check`] with the system's ssh.
pub fn password_check(host: &str, cancel: &AtomicBool) -> Result<Option<PasswordCheck>> {
    KeySetup::system()?.password_check(host, cancel)
}

/// [`KeySetup::default_key`] with the system's home dir.
pub fn default_key() -> Result<PlannedKey> {
    KeySetup::system()?.default_key()
}

/// [`KeySetup::ensure_key`] with the system's ssh-keygen and home dir.
pub fn ensure_key(cancel: &AtomicBool) -> Result<KeyInfo> {
    KeySetup::system()?.ensure_key(cancel)
}

/// [`KeySetup::install_key`] with the system's ssh.
pub fn install_key(
    host: &str,
    password: &Password,
    accept_host_key: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Installed> {
    KeySetup::system()?.install_key(host, password, accept_host_key, cancel)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn setup(home: &Path) -> KeySetup {
        KeySetup {
            ssh: "ssh".into(),
            ssh_args: Vec::new(),
            keygen: "ssh-keygen".into(),
            home: home.to_path_buf(),
            comment: "vibe-ide@test".into(),
        }
    }

    #[test]
    fn ensure_key_makes_id_ed25519_then_reuses_it() {
        let dir = tempfile::tempdir().unwrap();
        let ks = setup(dir.path());
        let no = AtomicBool::new(false);
        let made = ks.ensure_key(&no).unwrap();
        assert!(made.created);
        assert_eq!(made.path, dir.path().join(".ssh/id_ed25519"));
        assert!(made.public.starts_with("ssh-ed25519 "));
        assert!(made.public.ends_with(" vibe-ide@test"));
        assert!(made.fingerprint.starts_with("SHA256:"));
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir.path().join(".ssh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);

        let private = std::fs::read(&made.path).unwrap();
        let again = ks.ensure_key(&no).unwrap();
        assert!(!again.created);
        assert_eq!(again.public, made.public);
        assert_eq!(std::fs::read(&made.path).unwrap(), private, "untouched");
    }

    #[test]
    fn default_key_looks_without_creating() {
        let dir = tempfile::tempdir().unwrap();
        let ks = setup(dir.path());
        let path = dir.path().join(".ssh/id_ed25519");
        assert_eq!(ks.default_key().unwrap(), PlannedKey::New(path.clone()));
        assert!(!dir.path().join(".ssh").exists(), "nothing made");
        let made = ks.ensure_key(&AtomicBool::new(false)).unwrap();
        let PlannedKey::Existing(found) = ks.default_key().unwrap() else {
            panic!("the key made just now");
        };
        assert_eq!(found.path, path);
        assert_eq!(found.public, made.public);
        assert!(!found.created);
    }

    #[test]
    fn ensure_key_reuses_an_existing_rsa_key_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let ks = setup(dir.path());
        let no = AtomicBool::new(false);
        let rsa = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC0 me@old";
        std::fs::write(ssh.join("id_rsa"), "PRIVATE").unwrap();
        std::fs::write(ssh.join("id_rsa.pub"), format!("{rsa}\n")).unwrap();
        let k = ks.ensure_key(&no).unwrap();
        assert_eq!(
            (k.path, k.public.as_str(), k.created),
            (ssh.join("id_rsa"), rsa, false)
        );

        // An ed25519 private key without its .pub blocks a new key there.
        std::fs::remove_file(ssh.join("id_rsa.pub")).unwrap();
        std::fs::write(ssh.join("id_ed25519"), "PRIVATE").unwrap();
        let err = ks.ensure_key(&no).unwrap_err();
        assert!(err.to_string().contains("without its .pub"), "{err}");
        assert_eq!(
            std::fs::read_to_string(ssh.join("id_ed25519")).unwrap(),
            "PRIVATE"
        );
    }

    const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    fn presented(b64: &str) -> PublicKeyOrCertificate {
        PublicKeyOrCertificate::PublicKey {
            key: russh::keys::parse_public_key_base64(b64).unwrap(),
            hash_alg: None,
        }
    }

    fn fingerprint(b64: &str) -> String {
        russh::keys::parse_public_key_base64(b64)
            .unwrap()
            .fingerprint(HashAlg::Sha256)
            .to_string()
    }

    #[test]
    fn unknown_host_keys_are_learned_only_once_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let kh = dir.path().join(".ssh/known_hosts");
        let mut check = HostKeyCheck {
            name: "box".into(),
            port: 2222,
            files: vec![kh.clone(), dir.path().join("other")],
            accept: None,
        };
        let err = check.check(&presented(KEY_A)).unwrap_err();
        assert_eq!(
            err,
            KeySetupError::HostKeyUnknown {
                host: "[box]:2222".into(),
                fingerprint: fingerprint(KEY_A),
            }
        );
        assert!(!kh.exists(), "nothing learned without a confirmation");

        // Confirming another fingerprint doesn't let this key in.
        check.accept = Some(fingerprint(KEY_B));
        assert!(matches!(
            check.check(&presented(KEY_A)),
            Err(KeySetupError::HostKeyUnknown { .. })
        ));
        check.accept = Some(fingerprint(KEY_A));
        check.check(&presented(KEY_A)).unwrap();
        let text = std::fs::read_to_string(&kh).unwrap();
        assert_eq!(text.trim(), format!("[box]:2222 ssh-ed25519 {KEY_A}"));
        check.accept = None;
        check.check(&presented(KEY_A)).unwrap();
        assert_eq!(std::fs::read_to_string(&kh).unwrap(), text, "learned once");
        assert_eq!(check.known_algorithms(), [russh::keys::Algorithm::Ed25519]);
    }

    #[test]
    fn a_changed_host_key_is_a_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        let kh = dir.path().join("known_hosts");
        std::fs::write(
            &kh,
            format!("# comment\nother ssh-ed25519 {KEY_B}\nbox ssh-ed25519 {KEY_A}\n"),
        )
        .unwrap();
        let check = HostKeyCheck {
            name: "box".into(),
            port: 22,
            files: vec![kh.clone()],
            // Even a confirmed fingerprint doesn't override a mismatch.
            accept: Some(fingerprint(KEY_B)),
        };
        check.check(&presented(KEY_A)).unwrap();
        let err = check.check(&presented(KEY_B)).unwrap_err();
        assert_eq!(
            err,
            KeySetupError::HostKeyChanged {
                host: "box".into(),
                fingerprint: fingerprint(KEY_B),
                known_hosts: kh.display().to_string(),
                line: 2,
            }
        );
        assert!(err.to_string().starts_with("host key changed: box"));
    }

    #[test]
    fn asks_for_the_known_host_key_type() {
        use russh::keys::{Algorithm, HashAlg};
        let default = [
            Algorithm::Ed25519,
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512),
            },
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha256),
            },
        ];
        assert_eq!(
            prefer_known(&default, &[Algorithm::Rsa { hash: None }]),
            default[1..]
        );
        assert_eq!(prefer_known(&default, &[]), default);
        assert_eq!(prefer_known(&default, &[Algorithm::Dsa]), default);
    }

    #[test]
    fn cancelled_before_keygen() {
        let dir = tempfile::tempdir().unwrap();
        let err = setup(dir.path())
            .ensure_key(&AtomicBool::new(true))
            .unwrap_err();
        assert_eq!(err, KeySetupError::Cancelled);
    }

    #[test]
    fn proxy_hosts_are_refused_before_any_login() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        std::fs::write(
            &cfg,
            "Host jumped\n  HostName 10.9.9.9\n  ProxyJump bastion\n",
        )
        .unwrap();
        let mut ks = setup(dir.path());
        ks.ssh_args = vec!["-F".into(), cfg.into()];
        let pw = Password::new("secret".into());
        let err = ks
            .install_key("jumped", &pw, None, &AtomicBool::new(false))
            .unwrap_err();
        assert!(matches!(err, KeySetupError::ProxyUnsupported(_)), "{err}");
        assert!(err.to_string().contains("ssh-copy-id jumped"));
        assert!(!dir.path().join(".ssh").exists(), "no key made for it");
    }

    /// A fake `ssh`: key login works unless `no-key` exists; the no-auth
    /// login lists the methods in `methods`; `uname -sr` prints `uname`
    /// (exits 127 without it, like a Windows server).
    const FAKE_SSH: &str = r#"#!/bin/sh
d="$(dirname "$0")"
case "$*" in
  *PreferredAuthentications=none*)
    echo "me@box: Permission denied ($(cat "$d/methods"))." >&2; exit 255 ;;
  *"uname -sr"*)
    [ -f "$d/no-key" ] && { echo "me@box: Permission denied (publickey)." >&2; exit 255; }
    [ -f "$d/uname" ] || { echo "'uname' is not recognized" >&2; exit 127; }
    cat "$d/uname" ;;
  *) exit 2 ;;
esac
"#;

    #[test]
    fn password_check_reads_the_method_list_and_the_os() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        std::fs::write(&ssh, FAKE_SSH).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut ks = setup(dir.path());
        ks.ssh = ssh.into();
        let no = AtomicBool::new(false);
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();

        write("methods", "publickey,password");
        write("uname", "Linux 6.8.0-1012-aws\n");
        let c = ks.password_check("box", &no).unwrap().unwrap();
        assert!(c.methods.password && c.methods.publickey);
        assert_eq!(c.uname, "Linux 6.8.0-1012-aws");

        write("methods", "publickey");
        let c = ks.password_check("box", &no).unwrap().unwrap();
        assert!(!c.methods.can_install());

        std::fs::remove_file(dir.path().join("uname")).unwrap();
        let c = ks.password_check("box", &no).unwrap().unwrap();
        assert_eq!(c.uname, "");

        // Key login fails: nothing to say.
        write("no-key", "");
        assert_eq!(ks.password_check("box", &no).unwrap(), None);
    }
}
