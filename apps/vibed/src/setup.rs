//! Server setup: what this server still needs before sessions can run
//! ([`Setup::probe`]: git, Claude Code and its login, the GitHub CLI and
//! account, Node.js; on Windows also Git Bash and Docker Desktop), the
//! fixes the daemon can run ([`Setup::run_action`], most of them as setup
//! terminals, see [`vibe_core::tools`]; on Windows the installs are
//! `winget install ...`), and the connectors (accounts on GitHub & co., see
//! [`vibe_connect`]).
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

/// The official Claude Code installer for Windows (PowerShell).
const CLAUDE_INSTALL_PS: &str = "Write-Host 'Installing Claude Code with the official installer (https://claude.ai/install.ps1)...'; \
irm https://claude.ai/install.ps1 | iex; \
Write-Host ''; Write-Host 'Done. Next: log in to Claude Code.'";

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
                vec![
                    "-NoProfile".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-Command".into(),
                    CLAUDE_INSTALL_PS.into(),
                ],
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
            })
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?;
        Ok(ActionResult::Tool(info))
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

    /// `cmd` on the setup `PATH`. On Windows the registry's `Path` is read
    /// again first, so a tool just installed (winget adds its dir there)
    /// is found without restarting anything.
    fn find(&self, cmd: &str) -> Option<PathBuf> {
        #[cfg(windows)]
        if let Some(fresh) = agent_env::registry_path() {
            let path = agent_env::merge_paths(Some(&self.path), Some(&fresh), &[]);
            return agent_env::find_in_path(cmd, &path);
        }
        agent_env::find_in_path(cmd, &self.path)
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
    let mut cmd = Command::new(program);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    for k in agent_env::PARENT_SESSION_ENV {
        cmd.env_remove(k);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(Output {
        ok: status.success(),
        out: out_t.join().unwrap_or_default(),
        err: err_t.join().unwrap_or_default(),
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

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
