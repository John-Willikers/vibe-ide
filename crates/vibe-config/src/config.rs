//! Daemon configuration: where projects live and where vibed keeps its state.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::agents::{self, AgentOverride, AgentSpec};
use crate::error::{ConfigError, Result};

/// Name of the folder under the projects root holding session worktrees.
pub const WORKTREES_DIR: &str = ".worktrees";

/// Name of the folder next to an external project (in the folder holding
/// it) with its session worktrees, when the project is on another volume
/// than the projects root and that volume can clone files: the worktrees
/// then share blocks with the project. `<parent>/.vibe-worktrees/<project
/// id>/<session id>`.
pub const EXTERNAL_WORKTREES_DIR: &str = ".vibe-worktrees";

// Not `Eq`: [`UsageConfig`] holds `f64` prices.
#[derive(Debug, Clone, PartialEq)]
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
    /// Have the agent CLI write a one-line summary of each finished tool
    /// call for the chat view's tool cards (`claude -p --model haiku ...`,
    /// in batches, in the background). Default `true`.
    pub tool_summaries: bool,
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
    /// `[usage]`: the usage meter's price overrides and alerts.
    pub usage: UsageConfig,
    /// `[run]`: the Run button's Docker sandboxes.
    pub run: RunConfig,
    /// `[claude]`: how sessions run Claude Code (permissions, model).
    pub claude: ClaudeConfig,
    /// `[notifications]`: the notification hub's mute rules.
    pub notifications: NotificationsConfig,
}

/// `[notifications]` in `config.toml`: what the daemon's notification hub
/// delivers, and where. Rules apply host first (`enabled`), then project
/// (`muted_projects`), then kind (`[notifications.channels]`).
///
/// ```toml
/// [notifications]
/// enabled = true
/// muted_projects = ["noisy-app"]
/// quiet = "22:00-07:00"   # phone only; high priority still goes through
///
/// [notifications.channels]
/// session_done = ["gui"]
/// session_input = ["gui", "phone"]
///
/// [notifications.ntfy]    # the phone channel
/// topic = "vibe-…"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// The host's master switch. Default `true`.
    pub enabled: bool,
    /// Project ids whose notifications are dropped.
    pub muted_projects: Vec<String>,
    /// Kind (`session_done`, `session_input`, `actions_run_finished`,
    /// `schedule_run`) to the channels it goes to (`gui`, `phone`). A kind
    /// left out goes to every channel; unknown names are ignored.
    pub channels: BTreeMap<String, Vec<String>>,
    /// Phone quiet hours, `HH:MM-HH:MM` in the host's local time (see
    /// [`parse_quiet`]).
    pub quiet: Option<String>,
    /// `[notifications.ntfy]`: the phone channel.
    pub ntfy: NtfyConfig,
    /// `[notifications.phone]`: when the phone gets pushes.
    pub phone: PhonePolicy,
}

/// `[notifications.phone]`: hold phone pushes while the user is at a
/// computer running the app.
///
/// ```toml
/// [notifications.phone]
/// away_only = true      # push only while away
/// idle_secs = 120       # input idle this long = away
/// unanswered_secs = 60  # an unseen prompt goes to the phone after this
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PhonePolicy {
    pub away_only: bool,
    pub idle_secs: u32,
    pub unanswered_secs: u32,
}

impl Default for PhonePolicy {
    fn default() -> Self {
        Self {
            away_only: true,
            idle_secs: 120,
            unanswered_secs: 60,
        }
    }
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            muted_projects: Vec::new(),
            channels: BTreeMap::new(),
            quiet: None,
            ntfy: NtfyConfig::default(),
            phone: PhonePolicy::default(),
        }
    }
}

/// Public ntfy, the default `[notifications.ntfy] server`.
pub const NTFY_SERVER: &str = "https://ntfy.sh";

/// `[notifications.ntfy]`: phone push through an ntfy server. On while
/// `enabled` (default `true`) and a `topic` is set.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NtfyConfig {
    /// Off keeps the topic (the phone's subscription) for later.
    pub enabled: bool,
    /// Default [`NTFY_SERVER`]; a self-hosted one works the same.
    pub server: String,
    /// Anyone who knows it can read it: vibed generates a long random one.
    pub topic: Option<String>,
    /// An access token, for a reserved topic on an ntfy.sh account.
    pub token: Option<String>,
}

impl Default for NtfyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            server: NTFY_SERVER.to_string(),
            topic: None,
            token: None,
        }
    }
}

/// `topic` is one ntfy accepts: 1 to 64 of `A-Z a-z 0-9 _ -`.
pub fn valid_ntfy_topic(topic: &str) -> bool {
    (1..=64).contains(&topic.len())
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `server` is an `http(s)://` URL.
pub fn valid_ntfy_server(server: &str) -> bool {
    let s = server.trim();
    ["https://", "http://"].iter().any(|p| {
        s.strip_prefix(p)
            .is_some_and(|rest| !rest.trim_matches('/').is_empty())
    })
}

/// What's wrong with `[notifications.ntfy]`, if anything.
pub fn check_ntfy(n: &NtfyConfig) -> std::result::Result<(), String> {
    if !valid_ntfy_server(&n.server) {
        return Err(format!(
            "ntfy server {:?} is not an http(s):// URL",
            n.server
        ));
    }
    if let Some(t) = &n.topic
        && !valid_ntfy_topic(t.trim())
    {
        return Err(format!(
            "ntfy topic {t:?}: use 1 to 64 letters, digits, _ or -"
        ));
    }
    Ok(())
}

/// A quiet range `HH:MM-HH:MM` (24 h, spaces allowed around the dash) as
/// `(start, end)` minutes after midnight. `end` before `start` wraps
/// midnight (`22:00-07:00`); equal ends are refused (an empty range).
pub fn parse_quiet(s: &str) -> Option<(u16, u16)> {
    fn hm(s: &str) -> Option<u16> {
        let (h, m) = s.trim().split_once(':')?;
        if h.is_empty() || h.len() > 2 || m.len() != 2 {
            return None;
        }
        let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    }
    let (a, b) = s.split_once('-')?;
    let (a, b) = (hm(a)?, hm(b)?);
    (a != b).then_some((a, b))
}

/// Claude Code flag that skips every permission prompt. Never written in
/// an agent's `args`: [`ClaudeConfig::skip_permissions`] decides it.
pub const SKIP_PERMISSIONS_FLAG: &str = "--dangerously-skip-permissions";

/// `[claude]` in `config.toml`: how Vibe's Claude Code sessions run. These
/// become flags of every start of an agent with the `claude` protocol in a
/// code session (console, resume and chat view); Plan threads, spikes,
/// titles and dictation keep their own fixed flags. Nothing is written to
/// Claude's own `~/.claude/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ClaudeConfig {
    /// Pass `--dangerously-skip-permissions`: Claude runs every tool
    /// without asking. Default `true` (what Vibe always did).
    ///
    /// Security: with this on, nothing stands between the agent and any
    /// action: shell commands, edits, network access, all as the daemon's
    /// user and not limited to the worktree. A prompt injection in a file
    /// or web page the agent reads can therefore run commands on the
    /// server. Turn it off for repositories you don't trust.
    pub skip_permissions: bool,
    /// `--model <model>` for new sessions (an alias like `opus` or a full
    /// id like `claude-opus-5-5`); none: Claude's own default.
    pub model: Option<String>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            skip_permissions: true,
            model: None,
        }
    }
}

impl ClaudeConfig {
    /// Claude Code flags for a code session: the permission flag and the
    /// model.
    pub fn session_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.skip_permissions {
            args.push(SKIP_PERMISSIONS_FLAG.to_string());
        }
        if let Some(m) = &self.model {
            args.push("--model".to_string());
            args.push(m.clone());
        }
        args
    }
}

/// A model name for `--model`: 1-100 ASCII letters, digits and `-._[]:/@`
/// (aliases, full ids like `claude-opus-5-5[1m]`, provider ids).
pub fn valid_model(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 100
        && !m.starts_with('-')
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._[]:/@".contains(&b))
}

/// `[run]` in `config.toml`: sessions' **Run** button builds and runs the
/// worktree in a Docker container.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RunConfig {
    /// Allow runs at all. Default `true`.
    pub enabled: bool,
    /// The `docker` to run; default: `docker` on the agent `PATH`.
    pub docker: Option<String>,
    /// CPUs per run container (`--cpus`); none: no limit. Default `"8"`.
    pub cpus: Option<String>,
    /// Memory per run container (`--memory`); none: no limit. Default `"16g"`.
    pub memory: Option<String>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            docker: None,
            cpus: Some("8".into()),
            memory: Some("16g".into()),
        }
    }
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
    /// Minutes between polls (at least 1). Default 2.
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
            interval_mins: 2,
            gh: None,
        }
    }
}

/// `[usage]` in `config.toml`: the usage meter.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct UsageConfig {
    /// `[usage.prices.<model>]`: $/MTok overrides, keyed by model id
    /// (`claude-opus-5-5`) or a prefix of one. They win over the built-in
    /// table.
    pub prices: BTreeMap<String, ModelPrice>,
    /// ntfy.sh topic for 90%/overage alerts; none: no ntfy.
    pub ntfy_topic: Option<String>,
}

/// One model's API prices in $ per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    /// Default `input × 0.1`.
    pub cache_read: Option<f64>,
    /// Default `input × 1.25`.
    pub cache_write_5m: Option<f64>,
    /// Default `input × 2`.
    pub cache_write_1h: Option<f64>,
}

impl ModelPrice {
    /// Input and output prices, with the cache prices derived from input.
    pub fn new(input: f64, output: f64) -> Self {
        Self {
            input,
            output,
            cache_read: None,
            cache_write_5m: None,
            cache_write_1h: None,
        }
    }

    /// Cache-read $/MTok (default `input × 0.1`).
    pub fn cache_read(&self) -> f64 {
        self.cache_read.unwrap_or(self.input * 0.1)
    }

    /// 5-minute cache-write $/MTok (default `input × 1.25`).
    pub fn cache_write_5m(&self) -> f64 {
        self.cache_write_5m.unwrap_or(self.input * 1.25)
    }

    /// 1-hour cache-write $/MTok (default `input × 2`).
    pub fn cache_write_1h(&self) -> f64 {
        self.cache_write_1h.unwrap_or(self.input * 2.0)
    }

    /// Every price, defaults applied.
    fn all(&self) -> [f64; 5] {
        [
            self.input,
            self.output,
            self.cache_read(),
            self.cache_write_5m(),
            self.cache_write_1h(),
        ]
    }
}

/// On-disk shape of `<state_dir>/config.toml`. Every field is optional;
/// unknown keys are ignored so newer config files still load.
#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    projects_root: Option<String>,
    default_agent: Option<String>,
    auto_title: Option<bool>,
    tool_summaries: Option<bool>,
    trust_projects: Option<bool>,
    acp_auto_approve: Option<bool>,
    #[serde(default)]
    agents: BTreeMap<String, AgentOverride>,
    updates: Option<UpdatesConfig>,
    usage: Option<UsageConfig>,
    run: Option<RunConfig>,
    claude: Option<ClaudeFile>,
    notifications: Option<NotificationsConfig>,
}

/// On-disk `[claude]`: unset keys keep their defaults (and
/// `skip_permissions` may be inferred, see [`Config::parse`]).
#[derive(Debug, Default, Deserialize)]
struct ClaudeFile {
    skip_permissions: Option<bool>,
    model: Option<String>,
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
            tool_summaries: true,
            trust_projects: true,
            acp_auto_approve: true,
            updates: UpdatesConfig::default(),
            usage: UsageConfig::default(),
            run: RunConfig::default(),
            claude: ClaudeConfig::default(),
            notifications: NotificationsConfig::default(),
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

    /// Read `<state_dir>/config.toml` if present (defaults otherwise),
    /// resolve a projects root that is a link (see [`resolve_links`]) and
    /// make sure the state dir, projects root and worktrees root exist.
    pub fn load(state_dir: &Path) -> Result<Self> {
        let file = state_dir.join("config.toml");
        let mut config = match fs::read_to_string(&file) {
            Ok(text) => Self::parse(state_dir, &text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::parse(state_dir, "")?,
            Err(e) => return Err(e.into()),
        };
        config.projects_root = resolve_links(&config.projects_root);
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
        // Before `[claude] skip_permissions` existed, the flag was one of
        // `[agents.claude] args`. Those args written without it meant
        // "ask"; unless the table says otherwise, keep that.
        let claude_args_without_skip = file
            .agents
            .get(agents::DEFAULT_AGENT)
            .and_then(|o| o.args.as_ref())
            .is_some_and(|a| !a.iter().any(|x| x == SKIP_PERMISSIONS_FLAG));
        config.agents = agents::merge_agents(file.agents).map_err(ConfigError::Invalid)?;
        // The flag is rendered from `[claude]`: never twice.
        for spec in config.agents.values_mut() {
            if spec.protocol == agents::AgentProtocol::Claude {
                spec.args.retain(|a| a != SKIP_PERMISSIONS_FLAG);
                spec.resume_args.retain(|a| a != SKIP_PERMISSIONS_FLAG);
            }
        }
        let claude = file.claude.unwrap_or_default();
        config.claude.skip_permissions =
            claude.skip_permissions.unwrap_or(!claude_args_without_skip);
        if let Some(m) = claude.model {
            let m = m.trim().to_string();
            if !m.is_empty() {
                if !valid_model(&m) {
                    return Err(ConfigError::Invalid(format!(
                        "[claude] model {m:?} is not a model name"
                    )));
                }
                config.claude.model = Some(m);
            }
        }
        if let Some(name) = file.default_agent {
            config.default_agent = name;
        }
        if let Some(auto) = file.auto_title {
            config.auto_title = auto;
        }
        if let Some(on) = file.tool_summaries {
            config.tool_summaries = on;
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
        if let Some(usage) = file.usage {
            for (model, price) in &usage.prices {
                if !price.all().iter().all(|p| p.is_finite() && *p >= 0.0) {
                    return Err(ConfigError::Invalid(format!(
                        "[usage.prices.{model}] has a negative or non-finite price"
                    )));
                }
            }
            config.usage = usage;
        }
        if let Some(run) = file.run {
            let bad = |v: &Option<String>| {
                v.as_deref().is_some_and(|v| {
                    v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
                })
            };
            if bad(&run.cpus) || bad(&run.memory) {
                return Err(ConfigError::Invalid(
                    "[run] cpus and memory must look like \"4\", \"1.5\" or \"8g\"".into(),
                ));
            }
            config.run = run;
        }
        if let Some(n) = file.notifications {
            if let Some(q) = &n.quiet
                && parse_quiet(q).is_none()
            {
                return Err(ConfigError::Invalid(format!(
                    "[notifications] quiet {q:?} is not HH:MM-HH:MM"
                )));
            }
            check_ntfy(&n.ntfy)
                .map_err(|e| ConfigError::Invalid(format!("[notifications.ntfy] {e}")))?;
            config.notifications = n;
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
        create_dir_all(&self.projects_root)?;
        create_dir_all(&self.worktrees_root())?;
        Ok(())
    }
}

/// `fs::create_dir_all`, naming the folder in the error. "Already exists"
/// means something is there that isn't a folder we can open (a file, a
/// link to a missing target, a folder being deleted); say what.
fn create_dir_all(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir).map_err(|e| {
        let what = if e.kind() == std::io::ErrorKind::AlreadyExists {
            in_the_way(dir)
        } else {
            String::new()
        };
        std::io::Error::new(e.kind(), format!("creating {}: {e}{what}", dir.display()))
    })
}

/// `path` with a link (symlink or Windows junction) at its end replaced by
/// what it points to, hop by hop; anything else is returned unchanged.
///
/// Windows can refuse to go through a junction a non-admin made ("The path
/// cannot be traversed because it contains an untrusted mount point", os
/// error 448) while still letting us read where it points, so a projects
/// root like `C:\Users\me\vibed` -> `E:\vibed` is used as `E:\vibed`.
fn resolve_links(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    for _ in 0..16 {
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) {
            break;
        }
        let Ok(target) = fs::read_link(&path) else {
            break;
        };
        path = match path.parent() {
            Some(parent) if target.is_relative() => parent.join(target),
            _ => target,
        };
    }
    path
}

/// What sits at `path` instead of an openable folder, as "; ..." text.
fn in_the_way(path: &Path) -> String {
    let opened = match fs::metadata(path) {
        Ok(m) if m.is_dir() => return String::new(),
        Ok(_) => "it is not a folder".to_string(),
        Err(e) => format!("it can't be opened: {e}"),
    };
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_symlink() => match fs::read_link(path) {
            Ok(target) => format!("; it is a link to {} and {opened}", target.display()),
            Err(_) => format!("; it is a link and {opened}"),
        },
        Ok(m) if m.is_file() => "; a file is in the way".to_string(),
        _ => format!("; {opened}"),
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
    create_dir_all(dir)?;
    Ok(())
}

fn home() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| ConfigError::Invalid("cannot determine home directory".into()))
}

/// Expand a leading `~` or `~/` (also `~\\` on Windows); other paths are
/// returned unchanged.
fn expand_tilde(p: &str) -> Result<PathBuf> {
    let rest = p
        .strip_prefix("~/")
        .or_else(|| p.strip_prefix("~\\").filter(|_| cfg!(windows)));
    if p == "~" {
        home()
    } else if let Some(rest) = rest {
        Ok(home()?.join(rest))
    } else {
        Ok(PathBuf::from(p))
    }
}

/// The same defaults on every platform: `~/.vibe` and `~/vibed`, `~` being
/// `%USERPROFILE%` on Windows.
#[cfg(test)]
mod default_dirs_tests {
    use super::*;

    #[test]
    fn defaults_live_in_the_home_dir() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(Config::default_state_dir().unwrap(), home.join(".vibe"));
        let tmp = tempfile::tempdir().unwrap();
        let config = Config::parse(tmp.path(), "").unwrap();
        assert_eq!(config.projects_root, home.join("vibed"));
        assert_eq!(expand_tilde("~/x").unwrap(), home.join("x"));
        if cfg!(windows) {
            assert_eq!(expand_tilde(r"~\x").unwrap(), home.join("x"));
        }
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
    fn a_broken_link_for_a_folder_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("projects");
        std::os::unix::fs::symlink(tmp.path().join("gone"), &projects).unwrap();
        let e = Config::for_dirs(projects.clone(), tmp.path().join("state"))
            .ensure_dirs()
            .unwrap_err()
            .to_string();
        assert!(
            e.contains(&format!("creating {}", projects.display())),
            "{e}"
        );
        assert!(
            e.contains(&format!(
                "it is a link to {}",
                tmp.path().join("gone").display()
            )),
            "{e}"
        );
        assert!(e.contains("can't be opened"), "{e}");

        fs::remove_file(&projects).unwrap();
        fs::write(&projects, "").unwrap();
        let e = Config::for_dirs(projects, tmp.path().join("state"))
            .ensure_dirs()
            .unwrap_err()
            .to_string();
        assert!(e.ends_with("; a file is in the way"), "{e}");
    }

    #[test]
    fn a_linked_projects_root_is_used_by_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        // A link to a relative link to the folder.
        std::os::unix::fs::symlink("real", tmp.path().join("hop")).unwrap();
        let projects = tmp.path().join("projects");
        std::os::unix::fs::symlink(tmp.path().join("hop"), &projects).unwrap();
        assert_eq!(resolve_links(&projects), real);
        assert_eq!(resolve_links(&real), real);
        let missing = tmp.path().join("missing");
        assert_eq!(resolve_links(&missing), missing);

        let state = tmp.path().join("state");
        fs::create_dir(&state).unwrap();
        let toml = format!("projects_root = {:?}\n", projects.display().to_string());
        fs::write(state.join("config.toml"), toml).unwrap();
        let config = Config::load(&state).unwrap();
        assert_eq!(config.projects_root, real);
        assert!(real.join(WORKTREES_DIR).is_dir());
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
