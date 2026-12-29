//! Server setup: what this server still needs before sessions can run
//! ([`Setup::probe`]: git, Claude Code and its login, the GitHub CLI and
//! account, Node.js; on Windows also Git Bash and Docker Desktop), the
//! fixes the daemon can run ([`Setup::run_action`], most of them as setup
//! terminals, see [`vibe_core::tools`]; on Windows the installs are
//! `winget install ...`), and the connectors (accounts on GitHub & co., see
//! [`vibe_connect`]).
//!
//! The `[[requires]]` of every installed plugin that some project enables
//! are checked too ([`plugin_items`]), grouped under the plugin's name, and
//! their `install.<os>` runs as a setup terminal
//! ([`Setup::install_requirement`]). Both get `VIBE_PLUGIN_DIR` (the
//! plugin's folder) and `VIBE_PROJECTS` (the main checkouts of the projects
//! that enable it, joined like `PATH`), so a check can look at what the
//! projects need, e.g. the Unity Editor version each one names.
//!
//! Nothing runs until a client asks. After a setup terminal exits or a
//! connector login finishes, the daemon re-checks and pushes the new
//! `Readiness` (and `Connectors`) to every client.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;
use vibe_connect::Hub;
use vibe_connect::github::GitHub;
use vibe_core::agent_env;
use vibe_core::tools::{ToolSpec, ToolTerminals};
use vibe_plugin::{Check, Plugin, PluginSet, Requirement};
use vibe_proto::{
    ConnectorState, ConnectorStatus, ErrorCode, Readiness, ReadinessItem, ReadinessState,
    SetupAction, ToolTerminal,
};

use crate::server::Push;

/// How long one probe command may take (`claude auth status` can be slow
/// on its first run).
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// `git config` and friends.
const QUICK_TIMEOUT: Duration = Duration::from_secs(10);

/// The official Claude Code installer (native build into `~/.local/bin`).
const CLAUDE_INSTALL: &str = r#"set -e
echo "Installing Claude Code with the official installer (https://claude.ai/install.sh)..."
echo
if command -v curl >/dev/null 2>&1; then
  curl -fsSL https://claude.ai/install.sh | bash
elif command -v wget >/dev/null 2>&1; then
  wget -qO- https://claude.ai/install.sh | bash
else
  echo "Neither curl nor wget is installed on this server: install one of them first." >&2
  exit 1
fi
echo
echo "Done. Next: log in to Claude Code."
"#;

/// Turns off ssh password login (Linux), run in a setup terminal so the
/// user answers `sudo` there. It refuses without an authorized key, only
/// adds the drop-in `00-vibe-no-passwords.conf` (sshd keeps the first value
/// it reads, and cloud-init's `50-cloud-init.conf` often says
/// `PasswordAuthentication yes`), never edits `sshd_config` itself, and
/// takes the drop-in out again unless `sshd -t` passes and `sshd -T` shows
/// password login off. Reload, not restart: open ssh sessions stay up.
/// `VIBE_SSHD_DIR` and `VIBE_AUTHORIZED_KEYS` replace `/etc/ssh` and
/// `~/.ssh/authorized_keys` (for tests).
pub const DISABLE_PASSWORD_LOGIN: &str = r#"set -u
dir="${VIBE_SSHD_DIR:-/etc/ssh}"
keys="${VIBE_AUTHORIZED_KEYS:-$HOME/.ssh/authorized_keys}"
main="$dir/sshd_config"
dropin="$dir/sshd_config.d/00-vibe-no-passwords.conf"
echo "Turning off password login for ssh on this server."
echo
if [ ! -s "$keys" ] || ! grep -q '^[[:space:]]*[^#[:space:]]' "$keys"; then
  echo "Stopped: $keys has no key in it, so turning passwords off could lock you out." >&2
  echo "Set up key login first, then try again." >&2
  exit 1
fi
echo "Your key is in $keys."
echo "sudo may ask for your password on this server."
echo
if ! sudo -v; then
  echo "Stopped: sudo failed, so nothing was changed." >&2
  exit 1
fi
if ! sudo grep -qiE '^[[:space:]]*Include[[:space:]]+([^#]*[[:space:]])?[^[:space:]]*sshd_config\.d/\*\.conf' "$main"; then
  echo "Stopped: $main has no 'Include $dir/sshd_config.d/*.conf' line, so a drop-in would be ignored." >&2
  echo "Nothing was changed. To turn password login off by hand:" >&2
  echo "  1. sudo nano $main" >&2
  echo "  2. Set 'PasswordAuthentication no' and 'KbdInteractiveAuthentication no'" >&2
  echo "     (change the lines that are there, or add them near the top)." >&2
  echo "  3. sudo sshd -t && (sudo systemctl reload ssh || sudo systemctl reload sshd)" >&2
  exit 1
fi
if ! sudo sshd -t; then
  echo "Stopped: the ssh server's config already fails 'sshd -t'. Nothing was changed." >&2
  exit 1
fi
sudo mkdir -p "$dir/sshd_config.d" || exit 1
printf '%s\n' \
  '# Written by Vibe IDE: ssh logins need a key. To undo, delete this file' \
  '# and run: sudo systemctl reload ssh' \
  'PasswordAuthentication no' \
  'KbdInteractiveAuthentication no' | sudo tee "$dropin" >/dev/null
if [ $? -ne 0 ]; then
  sudo rm -f "$dropin"
  echo "Stopped: could not write $dropin, so it was removed again. Nothing changed." >&2
  exit 1
fi
echo "Wrote $dropin."
if ! sudo sshd -t; then
  sudo rm -f "$dropin"
  echo "Stopped: the new config failed 'sshd -t', so $dropin was removed again. Nothing changed." >&2
  exit 1
fi
if ! sudo sshd -T 2>/dev/null | grep -qi '^passwordauthentication no'; then
  sudo rm -f "$dropin"
  echo "Stopped: sshd still turns password login on (a line it reads before the drop-in), so $dropin was removed again." >&2
  echo "Look for 'PasswordAuthentication yes' near the top of $main and change it to 'no'." >&2
  exit 1
fi
if ! { sudo systemctl reload ssh 2>/dev/null || sudo systemctl reload sshd; }; then
  echo >&2
  echo "Could not reload the ssh server: reload it by hand to apply $dropin." >&2
  exit 1
fi
echo
echo "Done: password login is off. Open ssh sessions stay connected; new logins need your key."
echo "To undo: sudo rm $dropin && sudo systemctl reload ssh"
"#;

/// The official Claude Code installer for Windows (PowerShell). It mirrors
/// the steps of `bootstrap.ps1` (where https://claude.ai/install.ps1
/// redirects: https://downloads.claude.ai/claude-code-releases/bootstrap.ps1;
/// check this against it when that changes), but prints each step and
/// downloads with `curl.exe --progress-bar`: `bootstrap.ps1` silences
/// progress, so its long download looked like a hang. Without `curl.exe`
/// (Windows 10 1803+ ships it) it falls back to `bootstrap.ps1` itself.
/// No double quotes: they don't survive the trip through the command line.
const CLAUDE_INSTALL_PS: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
function Fail($msg) { Write-Host ''; Write-Host ('Error: ' + $msg) -ForegroundColor Red; exit 1 }
Write-Host 'Installing Claude Code with the official installer (https://claude.ai/install.ps1)...'
Write-Host ''
if (-not (Get-Command curl.exe -ErrorAction SilentlyContinue)) {
  Write-Host 'curl.exe was not found, so the official script downloads Claude Code instead.'
  Write-Host 'The download can take several minutes with no output: please wait.'
  irm https://claude.ai/install.ps1 | iex
  if ($LASTEXITCODE) { exit $LASTEXITCODE }
  Write-Host ''; Write-Host 'Done. Next: log in to Claude Code.'
  exit 0
}
if (-not [Environment]::Is64BitProcess) { Fail 'Claude Code does not support 32-bit Windows. Please use a 64-bit version of Windows.' }
$base = 'https://downloads.claude.ai/claude-code-releases'
if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { $platform = 'win32-arm64' } else { $platform = 'win32-x64' }
Write-Host 'Looking up the latest version...'
try { $version = ([string](Invoke-RestMethod -Uri ($base + '/latest'))).Trim() } catch { Fail ('Could not get the latest version: ' + $_) }
if ($version -notmatch '^\d+\.\d+\.\d+') { Fail 'downloads.claude.ai did not answer with a version (it may be unreachable, or not available in your region: see https://www.anthropic.com/supported-countries).' }
Write-Host ('Version ' + $version + ' for ' + $platform + '.')
try { $manifest = Invoke-RestMethod -Uri ($base + '/' + $version + '/manifest.json') } catch { Fail ('Could not get the release manifest: ' + $_) }
$entry = $manifest.platforms.PSObject.Properties[$platform]
if (-not $entry -or -not $entry.Value.checksum) { Fail ('Platform ' + $platform + ' is not in the release manifest.') }
$checksum = $entry.Value.checksum
$dir = Join-Path $env:USERPROFILE '.claude\downloads'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$tmp = Join-Path $dir ('claude-' + $version + '-' + $platform + '.exe')
Write-Host ''
Write-Host 'Downloading Claude Code...'
curl.exe -fL --progress-bar -o $tmp ($base + '/' + $version + '/' + $platform + '/claude.exe')
if ($LASTEXITCODE -ne 0) { Remove-Item -Force $tmp -ErrorAction SilentlyContinue; Fail ('The download failed (curl exit code ' + $LASTEXITCODE + ').') }
Write-Host 'Checking the download...'
$actual = (Get-FileHash -Path $tmp -Algorithm SHA256).Hash.ToLower()
if ($actual -ne $checksum.ToLower()) { Remove-Item -Force $tmp -ErrorAction SilentlyContinue; Fail 'The download is corrupt (its SHA256 checksum does not match the manifest).' }
Write-Host 'Setting up Claude Code...'
& $tmp install latest
$code = $LASTEXITCODE
Start-Sleep -Seconds 1
Remove-Item -Force $tmp -ErrorAction SilentlyContinue
if ($code -ne 0) { Write-Host ''; Write-Host ('Error: claude install failed (exit code ' + $code + ').') -ForegroundColor Red; exit $code }
Write-Host ''
Write-Host 'Done. Next: log in to Claude Code.'
"#;

/// `powershell.exe` arguments that run [`CLAUDE_INSTALL_PS`].
fn claude_install_ps_args() -> Vec<String> {
    [
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        CLAUDE_INSTALL_PS,
    ]
    .map(String::from)
    .to_vec()
}

/// `winget install` arguments for a package, unattended.
pub(crate) fn winget_args(id: &str) -> Vec<String> {
    [
        "install",
        "--id",
        id,
        "--exact",
        "--source",
        "winget",
        "--accept-package-agreements",
        "--accept-source-agreements",
    ]
    .map(String::from)
    .to_vec()
}

/// Git Bash of a Git for Windows install, from its `git.exe`
/// (`<Git>\cmd\git.exe` or `<Git>\bin\git.exe` -> `<Git>\bin\bash.exe`),
/// unless `CLAUDE_CODE_GIT_BASH_PATH` names one (Claude Code honours it).
pub(crate) fn git_bash(git: &Path, override_path: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p)).filter(|p| p.is_file());
    }
    let root = git.parent()?.parent()?;
    [
        root.join("bin").join("bash.exe"),
        root.join("usr").join("bin").join("bash.exe"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

pub(crate) type Fail = (ErrorCode, String);

pub(crate) struct Setup {
    hub: Arc<Hub>,
    tools: Arc<ToolTerminals>,
    /// Where commands are looked up: the agent `PATH` plus the common
    /// user bin dirs, existing or not (Claude may be installed later).
    path: OsString,
    home: PathBuf,
    push: broadcast::Sender<Push>,
    last: Mutex<Option<Readiness>>,
    /// One probe at a time.
    probing: Mutex<()>,
    /// Where the plugins are, and the projects that may enable them.
    plugins: Mutex<Option<Arc<PluginSource>>>,
}

/// What [`Setup`] needs to find the plugins whose requirements it checks.
pub(crate) struct PluginSource {
    /// `<state_dir>/plugins`.
    pub dir: PathBuf,
    /// The projects' main checkouts (their `.vibe/plugins.toml` says which
    /// plugins they enable).
    pub worktrees: Box<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
}

impl Setup {
    pub fn new(
        agent_path: Option<OsString>,
        tools: Arc<ToolTerminals>,
        push: broadcast::Sender<Push>,
    ) -> Arc<Self> {
        let own = std::env::var_os("PATH");
        let path = agent_env::merge_paths(
            agent_path.as_deref(),
            agent_path.is_none().then_some(own.as_deref()).flatten(),
            &agent_env::common_bin_dirs(),
        );
        let lookup = path.clone();
        let resolve: vibe_connect::github::Resolve =
            Arc::new(move |cmd: &str| agent_env::find_in_path(cmd, &lookup));
        let hub = Hub::new(vec![Arc::new(GitHub::new(resolve, Some(path.clone())))]);
        let home = crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let setup = Arc::new(Self {
            hub,
            tools,
            path,
            home,
            push,
            last: Mutex::new(None),
            probing: Mutex::new(()),
            plugins: Mutex::new(None),
        });
        let weak = Arc::downgrade(&setup);
        setup.tools.set_on_exit(move |info| {
            if let Some(s) = Weak::upgrade(&weak) {
                let exited = matches!(info.status, vibe_proto::SessionStatus::Exited { .. });
                let _ = s.push.send(Push::Tool(info));
                if exited {
                    s.refresh();
                }
            }
        });
        let weak = Arc::downgrade(&setup);
        setup.hub.set_on_change(move || {
            if let Some(s) = Weak::upgrade(&weak) {
                s.connectors_changed();
            }
        });
        setup
    }

    /// Check the requirements of the plugins `source` finds.
    pub fn set_plugins(&self, source: PluginSource) {
        *lock(&self.plugins) = Some(Arc::new(source));
    }

    /// The plugins changed (installed, updated, removed, enabled): re-check
    /// in the background, so their requirements show up (or go) in Setup.
    pub fn plugins_changed(self: &Arc<Self>) {
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("setup-reprobe".into())
            .spawn(move || {
                me.refresh();
            });
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// The last check, or a fresh one.
    pub fn readiness(&self, refresh: bool) -> Readiness {
        if !refresh && let Some(r) = lock(&self.last).clone() {
            return r;
        }
        self.refresh()
    }

    /// Check again and push the result to every client.
    pub fn refresh(&self) -> Readiness {
        let _one = lock(&self.probing);
        let r = self.probe();
        *lock(&self.last) = Some(r.clone());
        let _ = self.push.send(Push::Readiness(Box::new(r.clone())));
        r
    }

    /// Push the connectors' statuses and re-check readiness.
    pub fn connectors_changed(&self) -> Vec<ConnectorStatus> {
        let list = self.hub.statuses();
        let _ = self.push.send(Push::Connectors(list.clone()));
        self.refresh();
        list
    }

    /// Run a fix. Terminal ones reply with the setup terminal.
    pub fn run_action(&self, action: SetupAction) -> Result<ActionResult, Fail> {
        let (title, program, args): (&str, PathBuf, Vec<String>) = match action {
            SetupAction::InstallClaude if cfg!(windows) => (
                "Install Claude Code",
                self.find("powershell")
                    .unwrap_or_else(|| "powershell.exe".into()),
                claude_install_ps_args(),
            ),
            SetupAction::InstallClaude => (
                "Install Claude Code",
                self.find("sh").unwrap_or_else(|| "/bin/sh".into()),
                vec!["-c".into(), CLAUDE_INSTALL.into()],
            ),
            SetupAction::InstallGit => (
                "Install Git for Windows",
                self.winget()?,
                winget_args("Git.Git"),
            ),
            SetupAction::InstallGitHubCli => (
                "Install the GitHub CLI",
                self.winget()?,
                winget_args("GitHub.cli"),
            ),
            SetupAction::InstallDocker => (
                "Install Docker Desktop",
                self.winget()?,
                winget_args("Docker.DockerDesktop"),
            ),
            SetupAction::UpdateClaude => {
                ("Update Claude Code", self.claude()?, vec!["update".into()])
            }
            SetupAction::LoginClaude => (
                "Log in to Claude Code",
                self.claude()?,
                vec!["auth".into(), "login".into()],
            ),
            SetupAction::LoginClaudeConsole => (
                "Log in to Claude Code (Console)",
                self.claude()?,
                vec!["auth".into(), "login".into(), "--console".into()],
            ),
            SetupAction::ClaudeSetupToken => (
                "Claude Code long-lived token",
                self.claude()?,
                vec!["setup-token".into()],
            ),
            SetupAction::ConnectGitHub => {
                self.hub
                    .login("github", None)
                    .map_err(|e| (ErrorCode::Conflict, e.to_string()))?;
                return Ok(ActionResult::Connectors(self.connectors_changed()));
            }
            SetupAction::ShareGitHubWithGit => {
                let host = self
                    .hub
                    .statuses()
                    .into_iter()
                    .find(|s| s.provider == "github" && s.state == ConnectorState::LoggedIn)
                    .map(|s| s.host)
                    .ok_or_else(|| (ErrorCode::Conflict, "Connect GitHub first.".to_string()))?;
                self.hub
                    .share_with_git("github", &host)
                    .map_err(|e| (ErrorCode::Internal, e.to_string()))?;
                self.connectors_changed();
                return Ok(ActionResult::Readiness(self.readiness(false)));
            }
            SetupAction::SetGitIdentity => {
                return Err((
                    ErrorCode::InvalidRequest,
                    "send SetGitIdentity with the name and email".into(),
                ));
            }
            SetupAction::InstallPluginRequirement => {
                return Err((
                    ErrorCode::InvalidRequest,
                    "send InstallPluginRequirement with the plugin and requirement".into(),
                ));
            }
            SetupAction::DisablePasswordLogin if !cfg!(target_os = "linux") => {
                return Err((
                    ErrorCode::Conflict,
                    "turning off password login is only automated on Linux servers".into(),
                ));
            }
            SetupAction::DisablePasswordLogin => (
                "Turn off password login",
                self.find("sh").unwrap_or_else(|| "/bin/sh".into()),
                vec!["-c".into(), DISABLE_PASSWORD_LOGIN.into()],
            ),
        };
        let find_link = matches!(
            action,
            SetupAction::LoginClaude
                | SetupAction::LoginClaudeConsole
                | SetupAction::ClaudeSetupToken
        );
        // Claude's own browser opener would fail on a headless server; the
        // user opens the printed link on their computer. A Windows daemon
        // runs on the user's desktop: let it open the browser.
        let env = if cfg!(windows) {
            vec![]
        } else {
            vec![("BROWSER".to_string(), "true".to_string())]
        };
        let info = self
            .tools
            .start(ToolSpec {
                title,
                program: &program,
                args: &args,
                cwd: &self.home,
                path_env: Some(&self.path),
                env: &env,
                find_link,
                hold_while_tree: false,
            })
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?;
        Ok(ActionResult::Tool(info))
    }

    /// `ClientMsg::InstallPluginRequirement`: the requirement's install
    /// command for this OS, as a setup terminal in the plugin's folder
    /// (`sh -c`; PowerShell on Windows), with `VIBE_PLUGIN_DIR` set.
    /// Readiness is re-checked when it exits, like every setup terminal.
    pub fn install_requirement(
        &self,
        plugin: &str,
        requirement: &str,
    ) -> Result<ToolTerminal, Fail> {
        let source = lock(&self.plugins)
            .clone()
            .ok_or_else(|| (ErrorCode::NotFound, "no plugins on this server".to_string()))?;
        let set = PluginSet::scan(&source.dir);
        if set.get(plugin).is_none() {
            return Err((
                ErrorCode::NotFound,
                format!("plugin {plugin:?} is not installed"),
            ));
        }
        // Like the check: only plugins some project uses.
        let enabled = enabled_anywhere(&set, &(source.worktrees)());
        let (p, projects) = enabled
            .into_iter()
            .find(|(p, _)| p.name() == plugin)
            .ok_or_else(|| {
                (
                    ErrorCode::Conflict,
                    format!("no project enables the {plugin} plugin"),
                )
            })?;
        let r = p
            .manifest
            .requires
            .iter()
            .find(|r| r.id == requirement)
            .ok_or_else(|| {
                (
                    ErrorCode::NotFound,
                    format!("plugin {plugin:?} has no requirement {requirement:?}"),
                )
            })?;
        let command = r.install.for_this_os().ok_or_else(|| {
            (
                ErrorCode::Conflict,
                no_installer_text(p, std::env::consts::OS),
            )
        })?;
        let (program, args) = if cfg!(windows) {
            (
                self.find("powershell")
                    .unwrap_or_else(|| "powershell.exe".into()),
                vec![
                    "-NoProfile".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-Command".into(),
                    command.to_string(),
                ],
            )
        } else {
            (
                self.find("sh").unwrap_or_else(|| "/bin/sh".into()),
                vec!["-c".into(), command.to_string()],
            )
        };
        let title = format!("Install {} ({} plugin)", r.label, p.name());
        let env = vec![
            ("VIBE_PLUGIN_DIR".to_string(), p.dir.display().to_string()),
            (
                PROJECTS_ENV.to_string(),
                projects_env(&projects).to_string_lossy().into_owned(),
            ),
        ];
        self.tools
            .start(ToolSpec {
                title: &title,
                program: &program,
                args: &args,
                cwd: &p.dir,
                path_env: Some(&self.path),
                env: &env,
                find_link: false,
                hold_while_tree: false,
            })
            .map_err(|e| (ErrorCode::Internal, e.to_string()))
    }

    /// Start `program args` as a setup terminal in the home folder, with
    /// the setup `PATH` (e.g. Claude installing an MCP server).
    pub fn start_terminal(
        &self,
        title: &str,
        program: &Path,
        args: &[String],
    ) -> Result<ToolTerminal, Fail> {
        self.tools
            .start(ToolSpec {
                title,
                program,
                args,
                cwd: &self.home,
                path_env: Some(&self.path),
                env: &[],
                find_link: true,
                hold_while_tree: false,
            })
            .map_err(|e| (ErrorCode::Internal, e.to_string()))
    }

    /// The setup `PATH` (the agent `PATH` plus the usual bin dirs).
    pub fn path(&self) -> &OsStr {
        &self.path
    }

    /// The daemon user's home folder.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// `git config --global user.name` / `user.email`.
    pub fn set_git_identity(&self, name: &str, email: &str) -> Result<Readiness, Fail> {
        let (name, email) = (name.trim(), email.trim());
        if name.is_empty() || email.is_empty() {
            return Err((
                ErrorCode::InvalidRequest,
                "Enter both a name and an email.".into(),
            ));
        }
        let git = self
            .find("git")
            .ok_or_else(|| (ErrorCode::Conflict, "git is not installed.".to_string()))?;
        for (key, value) in [("user.name", name), ("user.email", email)] {
            let out = run(
                &git,
                &["config", "--global", key, value],
                Some(&self.path),
                QUICK_TIMEOUT,
            )
            .ok_or_else(|| (ErrorCode::Internal, "git config did not finish".to_string()))?;
            if !out.ok {
                return Err((
                    ErrorCode::Internal,
                    format!("git config: {}", out.err.trim()),
                ));
            }
        }
        Ok(self.refresh())
    }

    /// `cmd` on the setup `PATH` ([`agent_env::find_command`]). On Windows
    /// the registry's `Path` is read again too, so a tool just installed
    /// (winget adds its dir there) is found without restarting anything.
    fn find(&self, cmd: &str) -> Option<PathBuf> {
        // The same lookup sessions and Claude config use, so they agree.
        agent_env::find_command(cmd, &self.path)
    }

    /// `winget` (Windows' package manager, part of App Installer).
    fn winget(&self) -> Result<PathBuf, Fail> {
        self.find("winget").ok_or_else(|| {
            (
                ErrorCode::Conflict,
                "winget is not available: install App Installer from the Microsoft Store, \
                 or install the tool by hand."
                    .to_string(),
            )
        })
    }

    fn claude(&self) -> Result<PathBuf, Fail> {
        self.find("claude").ok_or_else(|| {
            (
                ErrorCode::Conflict,
                "Claude Code is not installed: install it first.".to_string(),
            )
        })
    }

    /// Look at everything (blocking: runs a few commands).
    fn probe(&self) -> Readiness {
        let mut items = Vec::new();

        let git = self.find("git");
        items.push(match &git {
            Some(g) => item(
                "git",
                "git",
                ReadinessState::Ok,
                version_of(g, &["--version"], &self.path).unwrap_or_default(),
                vec![],
            ),
            None if cfg!(windows) => item(
                "git",
                "git",
                ReadinessState::Missing,
                "Not installed. Git for Windows also brings the Git Bash Claude Code needs.",
                vec![SetupAction::InstallGit],
            ),
            None => item(
                "git",
                "git",
                ReadinessState::Missing,
                "Not installed. Install it on the server (e.g. `sudo apt install git`).",
                vec![],
            ),
        });
        // Claude Code for Windows runs its tools in Git Bash.
        if cfg!(windows)
            && let Some(g) = &git
        {
            let override_path = std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH");
            items.push(match git_bash(g, override_path.as_deref()) {
                Some(b) => item(
                    "git-bash",
                    "Git Bash",
                    ReadinessState::Ok,
                    b.display().to_string(),
                    vec![],
                ),
                None => item(
                    "git-bash",
                    "Git Bash",
                    ReadinessState::Missing,
                    "Not found next to git. Claude Code needs Git for Windows' bash \
                     (or CLAUDE_CODE_GIT_BASH_PATH pointing at a bash.exe).",
                    vec![SetupAction::InstallGit],
                ),
            });
        }
        if let Some(g) = &git {
            let get = |key: &str| {
                run(
                    g,
                    &["config", "--global", "--get", key],
                    Some(&self.path),
                    QUICK_TIMEOUT,
                )
                .filter(|o| o.ok)
                .map(|o| o.out.trim().to_string())
                .filter(|s| !s.is_empty())
            };
            items.push(match (get("user.name"), get("user.email")) {
                (Some(n), Some(e)) => item(
                    "git-identity",
                    "git name and email",
                    ReadinessState::Ok,
                    format!("{n} <{e}>"),
                    vec![SetupAction::SetGitIdentity],
                ),
                _ => item(
                    "git-identity",
                    "git name and email",
                    ReadinessState::Warning,
                    "Not set: commits need them.",
                    vec![SetupAction::SetGitIdentity],
                ),
            });
        }

        let claude = self.find("claude");
        items.push(match &claude {
            Some(c) => item(
                "claude",
                "Claude Code",
                ReadinessState::Ok,
                version_of(c, &["--version"], &self.path).unwrap_or_else(|| c.display().to_string()),
                vec![SetupAction::UpdateClaude],
            ),
            None => item(
                "claude",
                "Claude Code",
                ReadinessState::Missing,
                if cfg!(windows) {
                    "Not installed. The official installer puts it in ~\\.local\\bin (no Node.js needed)."
                } else {
                    "Not installed. The official installer puts it in ~/.local/bin (no Node.js needed)."
                },
                vec![SetupAction::InstallClaude],
            ),
        });
        items.push(match &claude {
            Some(c) => claude_login(c, &self.path),
            None => item(
                "claude-login",
                "Claude Code login",
                ReadinessState::Missing,
                "Install Claude Code first.",
                vec![],
            ),
        });

        let gh = self.find("gh");
        items.push(match &gh {
            Some(g) => item(
                "gh",
                "GitHub CLI (gh)",
                ReadinessState::Ok,
                version_of(g, &["--version"], &self.path).unwrap_or_default(),
                vec![],
            ),
            None if cfg!(windows) => item(
                "gh",
                "GitHub CLI (gh)",
                ReadinessState::Missing,
                "Not installed. Pull requests, updates and the GitHub login need it.",
                vec![SetupAction::InstallGitHubCli],
            ),
            None => item(
                "gh",
                "GitHub CLI (gh)",
                ReadinessState::Missing,
                "Not installed. Pull requests, updates and the GitHub login need it: https://cli.github.com (e.g. `sudo apt install gh`).",
                vec![],
            ),
        });
        if gh.is_some() {
            let github = self
                .hub
                .statuses()
                .into_iter()
                .find(|s| s.provider == "github" && s.host == "github.com");
            if let Some(s) = github {
                items.extend(github_items(&s));
            }
        }

        let node = self.find("node");
        items.push(match &node {
            Some(n) => item(
                "node",
                "Node.js",
                ReadinessState::Ok,
                version_of(n, &["--version"], &self.path).unwrap_or_default(),
                vec![],
            ),
            None => item(
                "node",
                "Node.js",
                ReadinessState::Optional,
                "Not installed. Only the ACP agents (Gemini, Codex…) need it.",
                vec![],
            ),
        });

        // Run targets build in containers: Docker Desktop on Windows.
        if cfg!(windows) {
            items.push(match self.find("docker") {
                Some(d) => item(
                    "docker",
                    "Docker Desktop",
                    ReadinessState::Ok,
                    version_of(&d, &["--version"], &self.path).unwrap_or_default(),
                    vec![],
                ),
                None => item(
                    "docker",
                    "Docker Desktop",
                    ReadinessState::Optional,
                    "Not installed. Only the Run button's container targets need it.",
                    vec![SetupAction::InstallDocker],
                ),
            });
        }

        let source = lock(&self.plugins).clone();
        if let Some(source) = source {
            let set = PluginSet::scan(&source.dir);
            let enabled = enabled_anywhere(&set, &(source.worktrees)());
            let find = |cmd: &str| self.find(cmd);
            items.extend(plugin_items(
                &enabled,
                &find,
                &self.path,
                &self.home,
                std::env::consts::OS,
            ));
        }

        Readiness {
            items,
            checked_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        }
    }
}

pub(crate) enum ActionResult {
    Tool(ToolTerminal),
    Readiness(Readiness),
    Connectors(Vec<ConnectorStatus>),
}

/// The environment variable that tells a plugin's checks and installs the
/// projects enabling it (see [`projects_env`]).
pub(crate) const PROJECTS_ENV: &str = "VIBE_PROJECTS";

/// [`PROJECTS_ENV`]'s value: the projects' folders joined like `PATH`
/// (`:` on Linux and macOS, `;` on Windows). A folder whose path holds the
/// separator is left out.
pub(crate) fn projects_env(projects: &[PathBuf]) -> OsString {
    std::env::join_paths(
        projects
            .iter()
            .filter(|p| std::env::join_paths([p]).is_ok()),
    )
    .unwrap_or_default()
}

/// A plugin with the projects that enable it.
pub(crate) type EnabledPlugin<'a> = (&'a Plugin, Vec<PathBuf>);

/// The installed plugins enabled by at least one of the projects at
/// `worktrees`, by name, each with those projects. A project whose
/// `.vibe/plugins.toml` doesn't read is skipped (Settings → Plugins shows
/// why).
pub(crate) fn enabled_anywhere<'a>(
    set: &'a PluginSet,
    worktrees: &[PathBuf],
) -> Vec<EnabledPlugin<'a>> {
    let mut out: Vec<EnabledPlugin<'a>> = Vec::new();
    for wt in worktrees {
        let Ok(enabled) = set.enabled_for(wt) else {
            continue;
        };
        for p in enabled.plugins {
            match out.iter_mut().find(|(q, _)| q.name() == p.name()) {
                Some((_, projects)) => projects.push(wt.clone()),
                None => out.push((p, vec![wt.clone()])),
            }
        }
    }
    out.sort_by(|a, b| a.0.name().cmp(b.0.name()));
    out
}

/// One readiness item per `[[requires]]` of `plugins`, grouped by plugin.
/// `find` looks a program up on the setup `PATH` (with `PATHEXT` on
/// Windows); `os` picks the install command (as in
/// [`std::env::consts::OS`]).
pub(crate) fn plugin_items(
    plugins: &[EnabledPlugin<'_>],
    find: &Find<'_>,
    path: &OsStr,
    home: &Path,
    os: &str,
) -> Vec<ReadinessItem> {
    let all: Vec<(&Plugin, OsString, &Requirement)> = plugins
        .iter()
        .flat_map(|(p, projects)| {
            let env = projects_env(projects);
            p.manifest
                .requires
                .iter()
                .map(move |r| (*p, env.clone(), r))
        })
        .collect();
    // In parallel, so a few slow checks cost one timeout, not one each.
    let mut items: Vec<ReadinessItem> = std::thread::scope(|s| {
        let handles: Vec<_> = all
            .iter()
            .map(|(p, projects, r)| {
                s.spawn(move || requirement_item(p, projects, r, find, path, home, os))
            })
            .collect();
        handles
            .into_iter()
            .zip(&all)
            .map(|(h, (p, _, r))| {
                h.join().unwrap_or_else(|_| ReadinessItem {
                    id: format!("{}/{}", p.name(), r.id),
                    title: r.label.clone(),
                    state: ReadinessState::Warning,
                    detail: "The check crashed.".into(),
                    actions: vec![],
                    group: Some(p.name().to_string()),
                    link: None,
                    action_label: None,
                })
            })
            .collect()
    });
    block_until_after(&mut items, &all);
    items
}

/// A requirement that isn't met while one of its `after` isn't either gets
/// no action, just "Do <that one's label> first." (the first unmet one, in
/// `after` order). `items[i]` is the item of `all[i]`.
fn block_until_after(items: &mut [ReadinessItem], all: &[(&Plugin, OsString, &Requirement)]) {
    let met: std::collections::BTreeMap<String, bool> = items
        .iter()
        .map(|i| (i.id.clone(), i.state == ReadinessState::Ok))
        .collect();
    for (item, (p, _, r)) in items.iter_mut().zip(all) {
        if item.state == ReadinessState::Ok {
            continue;
        }
        let first_unmet = r.after.iter().find(|a| {
            !met.get(&format!("{}/{a}", p.name()))
                .copied()
                .unwrap_or(false)
        });
        let Some(first) = first_unmet else {
            continue;
        };
        let label = p
            .manifest
            .requires
            .iter()
            .find(|q| &q.id == first)
            .map_or(first.as_str(), |q| q.label.as_str());
        item.detail = format!("Do {label} first.");
        item.actions.clear();
        item.link = None;
    }
}

/// Looks a program up on the setup `PATH`.
pub(crate) type Find<'a> = dyn Fn(&str) -> Option<PathBuf> + Sync + 'a;

/// How long one plugin check command may take.
const PLUGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Check one requirement: met when any of its checks passes.
fn requirement_item(
    p: &Plugin,
    projects: &OsStr,
    r: &Requirement,
    find: &Find<'_>,
    path: &OsStr,
    home: &Path,
    os: &str,
) -> ReadinessItem {
    let mut why = Vec::new();
    let mut found = None;
    for c in r.checks() {
        match run_check(&c, &p.dir, projects, find, path, home) {
            Ok(detail) => {
                found = Some(detail);
                break;
            }
            Err(e) => why.push(e),
        }
    }
    let installer = r.install.for_os(os).is_some();
    let (state, detail, actions, link) = match found {
        Some(detail) => (ReadinessState::Ok, detail, vec![], None),
        None if installer => (
            ReadinessState::Missing,
            format!("Not found: {}.", why.join("; ")),
            vec![SetupAction::InstallPluginRequirement],
            None,
        ),
        None => (
            ReadinessState::Missing,
            format!(
                "Not found: {}. {}",
                why.join("; "),
                no_installer_text(p, os)
            ),
            vec![],
            p.manifest.homepage.clone(),
        ),
    };
    ReadinessItem {
        id: format!("{}/{}", p.name(), r.id),
        title: r.label.clone(),
        state,
        detail,
        actions,
        group: Some(p.name().to_string()),
        link,
        action_label: r.action.clone(),
    }
}

/// Why a requirement can't be installed from here.
fn no_installer_text(p: &Plugin, os: &str) -> String {
    let os = match os {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    };
    match &p.manifest.homepage {
        Some(h) => format!(
            "The {} plugin has no installer for {os}: see {h}.",
            p.name()
        ),
        None => format!(
            "The {} plugin has no installer for {os}: install it by hand.",
            p.name()
        ),
    }
}

/// Longest version line shown.
const MAX_DETAIL: usize = 160;

/// Run one check. `Ok`: what to show (the first line the command printed,
/// usually its version, or the path found); `Err`: why it failed, short.
fn run_check(
    c: &Check,
    plugin_dir: &Path,
    projects: &OsStr,
    find: &Find<'_>,
    path: &OsStr,
    home: &Path,
) -> Result<String, String> {
    match c {
        Check::Path(p) => {
            let full = check_path(p, plugin_dir, home);
            if full.exists() {
                Ok(full.display().to_string())
            } else {
                Err(format!("no {p}"))
            }
        }
        Check::Command(argv) => {
            let Some((program, args)) = argv.split_first() else {
                return Err("an empty check".into());
            };
            let is_path = program.contains('/') || (cfg!(windows) && program.contains('\\'));
            let resolved = if is_path {
                Some(check_path(program, plugin_dir, home)).filter(|p| p.is_file())
            } else {
                find(program)
            };
            let Some(resolved) = resolved else {
                return Err(if is_path {
                    format!("no {program}")
                } else {
                    format!("`{program}` is not on the PATH")
                });
            };
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = match run_with(
                &resolved,
                &args,
                Some(path),
                Some(plugin_dir),
                &[
                    ("VIBE_PLUGIN_DIR", plugin_dir.as_os_str()),
                    (PROJECTS_ENV, projects),
                ],
                PLUGIN_CHECK_TIMEOUT,
            ) {
                Ok(out) => out,
                Err(RunError::Timeout) => {
                    return Err(format!("`{}` did not answer in time", argv.join(" ")));
                }
                Err(RunError::Spawn(e)) => {
                    return Err(format!("`{program}` could not start: {e}"));
                }
            };
            if !out.ok {
                return Err(format!("`{}` failed", argv.join(" ")));
            }
            // Some tools print their version on stderr (`java -version`).
            Ok([&out.out, &out.err]
                .into_iter()
                .flat_map(|s| s.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| truncate(l, MAX_DETAIL))
                .unwrap_or_else(|| resolved.display().to_string()))
        }
    }
}

/// A check's path: `~` is the home folder, a relative path is in the
/// plugin's folder.
fn check_path(p: &str, plugin_dir: &Path, home: &Path) -> PathBuf {
    if p == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return home.join(rest);
    }
    let path = Path::new(p);
    if path.is_absolute() || p.starts_with('/') || p.starts_with('\\') {
        path.to_path_buf()
    } else {
        plugin_dir.join(path)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

/// The GitHub account and whether git uses it.
fn github_items(s: &ConnectorStatus) -> Vec<ReadinessItem> {
    let mut v = Vec::new();
    let title = "GitHub account";
    v.push(match (&s.state, &s.account) {
        (ConnectorState::LoggedIn, Some(a)) => item(
            "github",
            title,
            ReadinessState::Ok,
            format!("{} on {}", a.login, s.host),
            vec![],
        ),
        (ConnectorState::LoggingIn { user_code, .. }, _) => item(
            "github",
            title,
            ReadinessState::NeedsLogin,
            format!("Waiting for you to enter the code {user_code} on GitHub."),
            vec![SetupAction::ConnectGitHub],
        ),
        _ => item(
            "github",
            title,
            ReadinessState::NeedsLogin,
            s.error.clone().unwrap_or_else(|| {
                "Not connected. Connect it once for pull requests, pushes and updates.".into()
            }),
            vec![SetupAction::ConnectGitHub],
        ),
    });
    if s.state == ConnectorState::LoggedIn {
        v.push(if s.shared_with_git {
            item(
                "github-git",
                "git uses the GitHub login",
                ReadinessState::Ok,
                "git push and clone over HTTPS sign in as this account.",
                vec![],
            )
        } else {
            item(
                "github-git",
                "git uses the GitHub login",
                ReadinessState::Warning,
                "git over HTTPS doesn't use it yet, so pushes may ask for a password.",
                vec![SetupAction::ShareGitHubWithGit],
            )
        });
    }
    v
}

/// `claude auth status --json`.
fn claude_login(claude: &Path, path: &OsStr) -> ReadinessItem {
    let title = "Claude Code login";
    let login_actions = vec![
        SetupAction::LoginClaude,
        SetupAction::LoginClaudeConsole,
        SetupAction::ClaudeSetupToken,
    ];
    let Some(out) = run(
        claude,
        &["auth", "status", "--json"],
        Some(path),
        PROBE_TIMEOUT,
    ) else {
        return item(
            "claude-login",
            title,
            ReadinessState::Warning,
            "`claude auth status` did not answer in time.",
            login_actions,
        );
    };
    match parse_claude_status(&out.out) {
        Some(ClaudeAuth {
            logged_in: true,
            email,
            method,
        }) => {
            let who = match (email, method) {
                (Some(e), Some(m)) => format!("{e} ({m})"),
                (Some(e), None) => e,
                (None, Some(m)) => format!("Logged in ({m})"),
                (None, None) => "Logged in".into(),
            };
            item(
                "claude-login",
                title,
                ReadinessState::Ok,
                who,
                vec![SetupAction::LoginClaude, SetupAction::LoginClaudeConsole],
            )
        }
        Some(_) => item(
            "claude-login",
            title,
            ReadinessState::NeedsLogin,
            "Not logged in. Sign in with your Claude subscription or a Console account.",
            login_actions,
        ),
        None => item(
            "claude-login",
            title,
            ReadinessState::Warning,
            "Couldn't tell (this Claude Code may be too old for `claude auth status`); update it, or log in if sessions ask.",
            login_actions,
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ClaudeAuth {
    pub logged_in: bool,
    pub email: Option<String>,
    pub method: Option<String>,
}

/// `{"loggedIn": true, "authMethod": "claude.ai", "email": ...}`.
pub(crate) fn parse_claude_status(json: &str) -> Option<ClaudeAuth> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .filter(|x| !x.is_empty())
    };
    Some(ClaudeAuth {
        logged_in: v.get("loggedIn")?.as_bool()?,
        email: s("email"),
        method: s("authMethod"),
    })
}

fn item(
    id: &str,
    title: &str,
    state: ReadinessState,
    detail: impl Into<String>,
    actions: Vec<SetupAction>,
) -> ReadinessItem {
    ReadinessItem {
        id: id.into(),
        title: title.into(),
        state,
        detail: detail.into(),
        actions,
        group: None,
        link: None,
        action_label: None,
    }
}

/// First line of `<program> <args>`, e.g. `git version 2.25.1`.
fn version_of(program: &Path, args: &[&str], path: &OsStr) -> Option<String> {
    let out = run(program, args, Some(path), PROBE_TIMEOUT).filter(|o| o.ok)?;
    out.out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

pub(crate) struct Output {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

/// Run to completion, killed after `timeout` (then `None`).
pub(crate) fn run(
    program: &Path,
    args: &[&str],
    path: Option<&OsStr>,
    timeout: Duration,
) -> Option<Output> {
    run_in(program, args, path, None, timeout)
}

/// [`run`] in the folder `cwd` (the daemon's own when `None`).
pub(crate) fn run_in(
    program: &Path,
    args: &[&str],
    path: Option<&OsStr>,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Option<Output> {
    run_with(program, args, path, cwd, &[], timeout).ok()
}

/// Why [`run_with`] has no output.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RunError {
    /// It couldn't start (the OS error).
    Spawn(String),
    /// It didn't exit within the timeout (and was killed).
    Timeout,
}

/// Once the program exited, how long its output may still take to reach
/// end of file. A process it left in the background (`tool &`, a helper
/// that forks a server) keeps the pipes open: what arrived by then is
/// the output.
const OUTPUT_GRACE: Duration = Duration::from_millis(500);

/// [`run_in`] with extra environment variables, and why it failed. Never
/// blocks much past `timeout`, even when the program leaves a background
/// process holding its stdout or stderr open.
pub(crate) fn run_with(
    program: &Path,
    args: &[&str],
    path: Option<&OsStr>,
    cwd: Option<&Path>,
    env: &[(&str, &OsStr)],
    timeout: Duration,
) -> Result<Output, RunError> {
    run_full(program, args, path, cwd, env, None, timeout)
}

/// [`run_in`] with `input` piped to its stdin.
pub(crate) fn run_input(
    program: &Path,
    args: &[&str],
    path: Option<&OsStr>,
    cwd: Option<&Path>,
    input: &[u8],
    timeout: Duration,
) -> Option<Output> {
    run_full(program, args, path, cwd, &[], Some(input), timeout).ok()
}

fn run_full(
    program: &Path,
    args: &[&str],
    path: Option<&OsStr>,
    cwd: Option<&Path>,
    env: &[(&str, &OsStr)],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<Output, RunError> {
    let mut cmd = Command::new(program);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    cmd.args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    for k in agent_env::PARENT_SESSION_ENV {
        cmd.env_remove(k);
    }
    let mut child = cmd.spawn().map_err(|e| RunError::Spawn(e.to_string()))?;
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        // From a thread, so a program that answers before reading all of
        // it can't stall us; dropping it closes the pipe.
        let input = input.to_vec();
        std::thread::spawn(move || {
            let _ = std::io::Write::write_all(&mut stdin, &input);
        });
    }
    // Readers send chunks (stream 0: stdout, 1: stderr) and `None` at end
    // of file; they're left behind if a pipe never closes.
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Option<Vec<u8>>)>();
    let mut open = 0;
    let readers: [Option<Box<dyn Read + Send>>; 2] = [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ];
    for (i, r) in readers.into_iter().enumerate() {
        let Some(mut r) = r else { continue };
        open += 1;
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send((i, Some(buf[..n].to_vec()))).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send((i, None));
        });
    }
    drop(tx);
    let mut bytes: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    let mut drain = |until: Instant, open: &mut i32| {
        while *open > 0 {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok((i, Some(chunk))) => bytes[i].extend_from_slice(&chunk),
                Ok((_, None)) => *open -= 1,
                Err(_) => break,
            }
        }
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        // Keep the pipes drained while it runs (a full pipe would stall it).
        drain(Instant::now() + Duration::from_millis(20), &mut open);
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => {
                if open == 0 {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Timeout);
            }
        }
    };
    drain((Instant::now() + OUTPUT_GRACE).min(deadline), &mut open);
    let [out, err] = bytes;
    Ok(Output {
        ok: status.success(),
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn run_input_pipes_stdin() {
        let out = run_input(
            Path::new("/bin/sh"),
            &["-c", "cat; echo done >&2"],
            None,
            None,
            b"{\"k\":\"v\"}",
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(out.ok);
        assert_eq!(
            (out.out.as_str(), out.err.trim()),
            ("{\"k\":\"v\"}", "done")
        );
    }

    #[test]
    fn windows_claude_install_shows_its_download() {
        let args = claude_install_ps_args();
        assert_eq!(args[args.len() - 2], "-Command");
        let script = args.last().unwrap();
        assert_eq!(script, CLAUDE_INSTALL_PS);
        for needle in [
            "curl.exe",
            "--progress-bar",
            "Get-FileHash",
            "install latest",
        ] {
            assert!(script.contains(needle), "{needle}");
        }
        assert!(script.starts_with("$ErrorActionPreference = 'Stop'"));
        // Double quotes get mangled on the way through the command line.
        assert!(!script.contains('"'));
    }

    #[test]
    fn winget_installs_are_unattended_and_exact() {
        let args = winget_args("GitHub.cli");
        assert_eq!(args[..4], ["install", "--id", "GitHub.cli", "--exact"]);
        assert!(args.contains(&"--accept-package-agreements".to_string()));
        assert!(args.contains(&"--accept-source-agreements".to_string()));
    }

    #[test]
    fn git_bash_is_found_next_to_git_for_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Git");
        let git = root.join("cmd").join("git.exe");
        assert_eq!(git_bash(&git, None), None);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin").join("bash.exe"), "").unwrap();
        assert_eq!(
            git_bash(&git, None),
            Some(root.join("bin").join("bash.exe"))
        );
        // CLAUDE_CODE_GIT_BASH_PATH wins, if it exists.
        let other = tmp.path().join("bash.exe");
        assert_eq!(git_bash(&git, Some(other.as_os_str())), None);
        std::fs::write(&other, "").unwrap();
        assert_eq!(git_bash(&git, Some(other.as_os_str())), Some(other));
    }

    #[test]
    fn reads_claude_auth_status() {
        let json = r#"{"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "email": "a@b.c"}"#;
        assert_eq!(
            parse_claude_status(json),
            Some(ClaudeAuth {
                logged_in: true,
                email: Some("a@b.c".into()),
                method: Some("claude.ai".into()),
            })
        );
        assert_eq!(
            parse_claude_status(r#"{"loggedIn": false}"#).map(|a| a.logged_in),
            Some(false)
        );
        assert_eq!(parse_claude_status("error: unknown command 'auth'"), None);
    }

    // Runs `/bin/sh`.
    #[cfg(unix)]
    #[test]
    fn run_times_out_and_captures() {
        let out = run(
            Path::new("/bin/sh"),
            &["-c", "echo hi; echo err >&2"],
            None,
            QUICK_TIMEOUT,
        )
        .unwrap();
        assert!(out.ok);
        assert_eq!(out.out.trim(), "hi");
        assert_eq!(out.err.trim(), "err");
        assert!(
            run(
                Path::new("/bin/sh"),
                &["-c", "sleep 5"],
                None,
                Duration::from_millis(100)
            )
            .is_none()
        );
    }

    /// A plugin `demo` in `root/demo` with these `[[requires]]`.
    fn demo_plugin(root: &Path, requires: &str) -> Plugin {
        let dir = root.join("demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            format!(
                "schema = 1\nname = \"demo\"\nversion = \"1.0.0\"\n\
                 homepage = \"https://example.com/demo\"\n{requires}"
            ),
        )
        .unwrap();
        Plugin::load(&dir).unwrap()
    }

    fn items_for(p: &Plugin, home: &Path, os: &str) -> Vec<ReadinessItem> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let find = |cmd: &str| agent_env::find_in_path(cmd, &path);
        plugin_items(&[(p, vec![])], &find, &path, home, os)
    }

    #[test]
    fn plugin_requirement_paths_pass_and_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("tools")).unwrap();
        let p = demo_plugin(
            tmp.path(),
            r#"
[[requires]]
id = "in-home"
label = "In home"
path = "~/tools"
install.linux = "true"

[[requires]]
id = "missing"
label = "Missing"
any_of = ["~/nope", "nope-either"]
install.linux = "mkdir -p ~/nope"
install.windows = "mkdir nope"
"#,
        );
        let items = items_for(&p, &home, "linux");
        assert_eq!(items.len(), 2);

        let ok = &items[0];
        assert_eq!(ok.id, "demo/in-home");
        assert_eq!(ok.title, "In home");
        assert_eq!(ok.group.as_deref(), Some("demo"));
        assert_eq!(ok.state, ReadinessState::Ok);
        assert_eq!(ok.detail, home.join("tools").display().to_string());
        assert!(ok.actions.is_empty());
        assert_eq!(ok.link, None);

        let missing = &items[1];
        assert_eq!(missing.id, "demo/missing");
        assert_eq!(missing.state, ReadinessState::Missing);
        assert_eq!(missing.actions, [SetupAction::InstallPluginRequirement]);
        assert_eq!(missing.link, None);
        assert!(missing.detail.contains("no ~/nope"), "{}", missing.detail);
        assert!(
            missing.detail.contains("no nope-either"),
            "{}",
            missing.detail
        );

        // A relative path is in the plugin's folder.
        std::fs::create_dir_all(p.dir.join("nope-either")).unwrap();
        assert_eq!(items_for(&p, &home, "linux")[1].state, ReadinessState::Ok);
    }

    #[test]
    fn plugin_requirement_without_an_installer_for_this_os_links_home() {
        let tmp = tempfile::tempdir().unwrap();
        let p = demo_plugin(
            tmp.path(),
            r#"
[[requires]]
id = "hub"
label = "Hub"
path = "not-installed"
install.windows = "winget install -e --id Some.Hub"
"#,
        );
        let on_windows = &items_for(&p, tmp.path(), "windows")[0];
        assert_eq!(on_windows.actions, [SetupAction::InstallPluginRequirement]);
        assert_eq!(on_windows.link, None);

        let on_mac = &items_for(&p, tmp.path(), "macos")[0];
        assert_eq!(on_mac.state, ReadinessState::Missing);
        assert!(on_mac.actions.is_empty());
        assert_eq!(on_mac.link.as_deref(), Some("https://example.com/demo"));
        assert!(
            on_mac
                .detail
                .contains("no installer for macOS: see https://example.com/demo"),
            "{}",
            on_mac.detail
        );
    }

    #[test]
    fn plugin_requirement_waits_for_its_after() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let p = demo_plugin(
            tmp.path(),
            r#"
[[requires]]
id = "a"
label = "Tool A"
path = "~/a"
install.linux = "mkdir -p ~/a"

[[requires]]
id = "b"
label = "Sign-in"
path = "~/b"
install.linux = "mkdir -p ~/b"
action = "Sign in"
after = ["a"]

[[requires]]
id = "c"
label = "C"
path = "~/c"
install.linux = "mkdir -p ~/c"
after = ["a", "b"]
"#,
        );
        // A unmet: B and C wait for it, with no button.
        let items = items_for(&p, &home, "linux");
        assert_eq!(items[0].actions, [SetupAction::InstallPluginRequirement]);
        assert_eq!(items[0].action_label, None);
        let b = &items[1];
        assert_eq!(b.state, ReadinessState::Missing);
        assert!(b.actions.is_empty());
        assert_eq!(b.detail, "Do Tool A first.");
        assert_eq!(b.action_label.as_deref(), Some("Sign in"));
        assert_eq!(items[2].detail, "Do Tool A first.");
        assert!(items[2].actions.is_empty());

        // A met: B gets its button, C now waits for B.
        std::fs::create_dir_all(home.join("a")).unwrap();
        let items = items_for(&p, &home, "linux");
        let b = &items[1];
        assert_eq!(b.actions, [SetupAction::InstallPluginRequirement]);
        assert!(b.detail.starts_with("Not found"), "{}", b.detail);
        assert_eq!(b.action_label.as_deref(), Some("Sign in"));
        assert_eq!(items[2].detail, "Do Sign-in first.");
        assert!(items[2].actions.is_empty());

        // A met item is just met, whatever its `after` says.
        std::fs::create_dir_all(home.join("c")).unwrap();
        let items = items_for(&p, &home, "linux");
        assert_eq!(items[2].state, ReadinessState::Ok);
    }

    // Runs `sh`.
    #[cfg(unix)]
    #[test]
    fn plugin_requirement_commands_show_the_version() {
        let tmp = tempfile::tempdir().unwrap();
        let p = demo_plugin(
            tmp.path(),
            r#"
[[requires]]
id = "tool"
label = "Tool"
check = ["sh", "-c", "echo; echo 'tool 1.2.3'; echo more"]

[[requires]]
id = "stderr"
label = "Prints on stderr"
check = ["sh", "-c", "echo 'v 9' >&2"]

[[requires]]
id = "fails"
label = "Fails"
check = ["sh", "-c", "exit 3"]
install.linux = "true"
install.macos = "true"

[[requires]]
id = "absent"
label = "Absent"
check = ["vibe-no-such-tool", "--version"]

[[requires]]
id = "script"
label = "Plugin script"
check = ["./check.sh"]
"#,
        );
        let script = p.dir.join("check.sh");
        crate::platform::write_script(&script, "#!/bin/sh\necho \"in $(basename \"$PWD\")\"\n");

        let items = items_for(&p, tmp.path(), std::env::consts::OS);
        let by = |id: &str| items.iter().find(|i| i.id == format!("demo/{id}")).unwrap();
        assert_eq!(by("tool").state, ReadinessState::Ok);
        assert_eq!(by("tool").detail, "tool 1.2.3");
        assert_eq!(by("stderr").detail, "v 9");
        assert_eq!(by("fails").state, ReadinessState::Missing);
        assert!(
            by("fails").detail.contains("failed"),
            "{}",
            by("fails").detail
        );
        assert_eq!(by("fails").actions, [SetupAction::InstallPluginRequirement]);
        assert_eq!(by("absent").state, ReadinessState::Missing);
        assert!(
            by("absent")
                .detail
                .contains("`vibe-no-such-tool` is not on the PATH"),
            "{}",
            by("absent").detail
        );
        // No installer at all: the homepage instead.
        assert!(by("absent").actions.is_empty());
        assert_eq!(
            by("absent").link.as_deref(),
            Some("https://example.com/demo")
        );
        // A relative program is the plugin's, and runs in its folder.
        assert_eq!(by("script").state, ReadinessState::Ok);
        assert_eq!(by("script").detail, "in demo");
    }

    // Checks know the projects that enable the plugin.
    #[cfg(unix)]
    #[test]
    fn plugin_checks_get_the_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let p = demo_plugin(
            tmp.path(),
            r#"
[[requires]]
id = "projects"
label = "Projects"
check = ["sh", "-c", "echo \"$VIBE_PROJECTS\""]
"#,
        );
        let path = std::env::var_os("PATH").unwrap_or_default();
        let find = |cmd: &str| agent_env::find_in_path(cmd, &path);
        let projects = vec![PathBuf::from("/p/one"), PathBuf::from("/p/two")];
        let items = plugin_items(&[(&p, projects)], &find, &path, tmp.path(), "linux");
        assert_eq!(items[0].state, ReadinessState::Ok);
        assert_eq!(items[0].detail, "/p/one:/p/two");
    }

    // A check that leaves a process holding its stdout must not hang the
    // probe (and with it every later re-check).
    #[cfg(unix)]
    #[test]
    fn plugin_checks_dont_wait_for_background_processes() {
        let tmp = tempfile::tempdir().unwrap();
        let p = demo_plugin(
            tmp.path(),
            r#"
[[requires]]
id = "bg"
label = "Background"
check = ["sh", "-c", "echo v1; sleep 300 &"]

[[requires]]
id = "env"
label = "Env"
check = ["sh", "-c", "basename \"$VIBE_PLUGIN_DIR\""]
"#,
        );
        let start = Instant::now();
        let items = items_for(&p, tmp.path(), std::env::consts::OS);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(items[0].state, ReadinessState::Ok);
        assert_eq!(items[0].detail, "v1");
        assert_eq!(items[1].detail, "demo");
    }

    #[cfg(unix)]
    #[test]
    fn run_with_tells_spawn_failures_from_timeouts() {
        let r = run_with(
            Path::new("/nonexistent/vibe-tool"),
            &[],
            None,
            None,
            &[],
            QUICK_TIMEOUT,
        );
        assert!(matches!(r, Err(RunError::Spawn(_))));
        let r = run_with(
            Path::new("/bin/sh"),
            &["-c", "sleep 5"],
            None,
            None,
            &[],
            Duration::from_millis(100),
        );
        assert!(matches!(r, Err(RunError::Timeout)));
    }

    #[test]
    fn requirements_come_from_plugins_some_project_enables() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        for name in ["alpha", "beta", "gamma"] {
            let dir = plugins.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("plugin.toml"),
                format!("schema = 1\nname = \"{name}\"\nversion = \"1\"\n"),
            )
            .unwrap();
        }
        let set = PluginSet::scan(&plugins);
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let none = tmp.path().join("none");
        for (wt, enabled) in [(&a, "\"gamma\", \"alpha\""), (&b, "\"alpha\", \"gone\"")] {
            std::fs::create_dir_all(wt.join(".vibe")).unwrap();
            std::fs::write(
                wt.join(".vibe/plugins.toml"),
                format!("enabled = [{enabled}]\n"),
            )
            .unwrap();
        }
        let enabled = enabled_anywhere(&set, &[a.clone(), b.clone(), none]);
        let names: Vec<&str> = enabled.iter().map(|(p, _)| p.name()).collect();
        assert_eq!(names, ["alpha", "gamma"]);
        // Each with the projects enabling it.
        assert_eq!(enabled[0].1, [a.clone(), b.clone()]);
        assert_eq!(enabled[1].1, std::slice::from_ref(&a));
        let joined = projects_env(&enabled[0].1);
        assert_eq!(std::env::split_paths(&joined).collect::<Vec<_>>(), [a, b]);
    }

    #[test]
    fn github_items_follow_the_account() {
        let mut s = ConnectorStatus {
            provider: "github".into(),
            provider_name: "GitHub".into(),
            host: "github.com".into(),
            available: true,
            reason: None,
            state: ConnectorState::LoggedOut,
            account: None,
            shared_with_git: false,
            error: None,
        };
        let v = github_items(&s);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].state, ReadinessState::NeedsLogin);
        assert_eq!(v[0].actions, [SetupAction::ConnectGitHub]);

        s.state = ConnectorState::LoggedIn;
        s.account = Some(vibe_proto::ConnectorAccount {
            login: "octo".into(),
            name: None,
            scopes: vec![],
        });
        let v = github_items(&s);
        assert_eq!(v[0].state, ReadinessState::Ok);
        assert_eq!(v[1].state, ReadinessState::Warning);
        s.shared_with_git = true;
        assert_eq!(github_items(&s)[1].state, ReadinessState::Ok);
    }
}
