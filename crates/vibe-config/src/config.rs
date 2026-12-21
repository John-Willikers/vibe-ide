//! Daemon configuration: where projects live and where vibed keeps its state.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::agents::{self, AgentOverride, AgentSpec};
use crate::error::{ConfigError, Result};

/// Name of the folder under the projects root holding session worktrees.
pub const WORKTREES_DIR: &str = ".worktrees";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Every non-hidden folder directly in here is a project. Default `~/vibed`.
    pub projects_root: PathBuf,
    /// vibed's own state (`config.toml`, `projects.json`). Default `~/.vibe`.
    pub state_dir: PathBuf,
    /// Agent for new sessions that don't name one. Default `"claude"`.
    pub default_agent: String,
    /// Built-in agents merged with `[agents.<name>]` tables.
    pub agents: BTreeMap<String, AgentSpec>,
    /// When a hook-enabled session has no title after its first turn, ask
    /// the agent CLI for a short one (`claude -p --model haiku ...`, in the
    /// background). Default `true`.
    pub auto_title: bool,
    /// Mark projects as trusted for Claude Code (`~/.claude.json`) when the
    /// user consents in the IDE: creating a project there, or adding an
    /// existing one with "Trust this folder" ticked. Sessions of a trusted
    /// project then start without Claude's "trust this folder?" prompt.
    /// Default `true`.
    pub trust_projects: bool,
    /// ACP agents' permission requests (`session/request_permission`) are
    /// answered "allow" automatically, like Claude Code's
    /// `--dangerously-skip-permissions`. When off they are forwarded to
    /// the clients as `AgentEvent::PermissionAsk` and wait for a
    /// `PermissionReply`. Default `true`.
    ///
    /// Security: with this on, nothing stands between an agent and any
    /// action it asks permission for: shell commands, edits, network
    /// access, all as the daemon's user and not limited to the worktree
    /// (only the client's own `fs/*` calls are confined to it). A prompt
    /// injection in a file or web page the agent reads can therefore run
    /// commands on the server. Turn it off for agents or repositories you
    /// don't trust.
    pub acp_auto_approve: bool,
    /// `[updates]`: fetching new app builds from GitHub for the clients.
    pub updates: UpdatesConfig,
}

/// `[updates]` in `config.toml`: the daemon polls a GitHub Actions
/// workflow with the `gh` CLI for new successful runs on a branch and
/// downloads their Windows installer for the GUIs it serves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    /// Poll at all. Default `true`.
    pub enabled: bool,
    /// `owner/name`. Default `John-Willikers/vibe-ide`.
    pub repo: String,
    /// Only runs on this branch. Default `master`.
    pub branch: String,
    /// Workflow file. Default `ci.yml`.
    pub workflow: String,
    /// Minutes between polls (at least 1). Default 10.
    pub interval_mins: u64,
    /// The `gh` to run; default: `gh` on the agent `PATH`.
    pub gh: Option<String>,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: "John-Willikers/vibe-ide".into(),
            branch: "master".into(),
            workflow: "ci.yml".into(),
            interval_mins: 10,
            gh: None,
        }
    }
}

/// On-disk shape of `<state_dir>/config.toml`. Every field is optional;
/// unknown keys are ignored so newer config files still load.
#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    projects_root: Option<String>,
    default_agent: Option<String>,
    auto_title: Option<bool>,
    trust_projects: Option<bool>,
    acp_auto_approve: Option<bool>,
    #[serde(default)]
    agents: BTreeMap<String, AgentOverride>,
    updates: Option<UpdatesConfig>,
}

impl Config {
    /// Plain constructor; touches nothing on disk.
    pub fn for_dirs(projects_root: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            projects_root,
            state_dir,
            default_agent: agents::DEFAULT_AGENT.to_string(),
            agents: agents::builtin_agents(),
            auto_title: true,
            trust_projects: true,
            acp_auto_approve: true,
            updates: UpdatesConfig::default(),
        }
    }

    /// `~/.vibe`.
    pub fn default_state_dir() -> Result<PathBuf> {
        Ok(home()?.join(".vibe"))
    }

    /// [`Config::load`] from [`Config::default_state_dir`].
    pub fn load_default() -> Result<Self> {
        Self::load(&Self::default_state_dir()?)
    }

    /// Read `<state_dir>/config.toml` if present (defaults otherwise) and
    /// make sure the state dir, projects root and worktrees root exist.
    pub fn load(state_dir: &Path) -> Result<Self> {
        let file = state_dir.join("config.toml");
        let config = match fs::read_to_string(&file) {
            Ok(text) => Self::parse(state_dir, &text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::parse(state_dir, "")?,
            Err(e) => return Err(e.into()),
        };
        config.ensure_dirs()?;
        Ok(config)
    }

    /// Build a config from `config.toml` text without touching the disk.
    pub fn parse(state_dir: &Path, toml_text: &str) -> Result<Self> {
        let file: ConfigFile =
            toml::from_str(toml_text).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        let projects_root = match file.projects_root {
            Some(p) => expand_tilde(&p)?,
            None => home()?.join("vibed"),
        };
        let mut config = Self::for_dirs(projects_root, state_dir.to_path_buf());
        config.agents = agents::merge_agents(file.agents).map_err(ConfigError::Invalid)?;
        if let Some(name) = file.default_agent {
            config.default_agent = name;
        }
        if let Some(auto) = file.auto_title {
            config.auto_title = auto;
        }
        if let Some(trust) = file.trust_projects {
            config.trust_projects = trust;
        }
        if let Some(auto) = file.acp_auto_approve {
            config.acp_auto_approve = auto;
        }
        if let Some(updates) = file.updates {
            if updates.repo.split('/').filter(|p| !p.is_empty()).count() != 2 {
                return Err(ConfigError::Invalid(format!(
                    "[updates] repo {:?} is not owner/name",
                    updates.repo
                )));
            }
            config.updates = updates;
        }
        if !config.agents.contains_key(&config.default_agent) {
            return Err(ConfigError::Invalid(format!(
                "default_agent {:?} is not a configured agent",
                config.default_agent
            )));
        }
        Ok(config)
    }

    /// The daemon socket to bind or connect to for this state dir, via
    /// [`crate::socket::prepare_socket_path`]: if it is the `/tmp` fallback,
    /// its directory is created 0700 if missing and must otherwise be ours
    /// and private, else this errors. Always an error on non-unix platforms
    /// (no local daemon there).
    pub fn socket_path(&self) -> Result<PathBuf> {
        crate::socket::prepare_socket_path(&self.state_dir)
    }

    /// The socket `vibe-hook` reports agent hook events to, prepared like
    /// [`socket_path`](Self::socket_path) (`<state_dir>/hooks.sock`, or a
    /// short fallback).
    pub fn hook_socket_path(&self) -> Result<PathBuf> {
        crate::socket::prepare_hook_socket_path(&self.state_dir)
    }

    /// `projects_root/.worktrees`.
    pub fn worktrees_root(&self) -> PathBuf {
        self.projects_root.join(WORKTREES_DIR)
    }

    /// Create the state dir, projects root and worktrees root if missing.
    ///
    /// The state dir holds the daemon socket and lock, so it is created
    /// owner-only (0700), and an existing one that is group/world-accessible
    /// is tightened to 0700.
    pub fn ensure_dirs(&self) -> Result<()> {
        ensure_private_dir(&self.state_dir)?;
        fs::create_dir_all(&self.projects_root)?;
        fs::create_dir_all(self.worktrees_root())?;
        Ok(())
    }
}

/// `mkdir -p` with mode 0700 for newly created dirs; chmod 0700 the leaf
/// if it already exists with any group/other permission bits.
#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mode = fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Non-unix: no permission bits to manage; just `mkdir -p`.
#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    Ok(())
}

fn home() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| ConfigError::Invalid("cannot determine home directory".into()))
}

/// Expand a leading `~` or `~/`; other paths are returned unchanged.
fn expand_tilde(p: &str) -> Result<PathBuf> {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        Ok(home()?.join(rest))
    } else {
        Ok(PathBuf::from(p))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn state_dir_is_created_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("a/state");
        Config::for_dirs(tmp.path().join("projects"), state.clone())
            .ensure_dirs()
            .unwrap();
        assert_eq!(mode(&state), 0o700);
    }

    #[test]
    fn open_state_dir_is_tightened() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        Config::for_dirs(tmp.path().join("projects"), state.clone())
            .ensure_dirs()
            .unwrap();
        assert_eq!(mode(&state), 0o700);
    }
}
