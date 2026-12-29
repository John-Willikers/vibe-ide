//! `plugin.toml`: the manifest types, [`Plugin::load`] and its checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use vibe_config::agents::{AgentSpec, is_builtin};
use vibe_config::{AgentProtocol, HookFlavor};

use crate::{MANIFEST_FILE, PluginError, SCHEMA_VERSION};

/// A parsed `plugin.toml`. Unknown keys anywhere are errors.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Format version; must be [`SCHEMA_VERSION`].
    pub schema: u32,
    /// `[a-z0-9-]`, also the plugin's folder name (see [`is_valid_name`]).
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub homepage: Option<String>,
    /// Which projects the plugin suits.
    #[serde(default)]
    pub detect: Detect,
    /// `[[requires]]`: tools it needs on the host.
    #[serde(default)]
    pub requires: Vec<Requirement>,
    /// A Claude Code plugin folder (skills, commands, agents, hooks,
    /// `.mcp.json`), relative to the plugin folder.
    pub claude_plugin: Option<String>,
    /// Git-ignored cache folders (Unity `Library`, Godot `.godot`),
    /// relative to the project root, that a new session worktree gets as
    /// block clones of the main checkout's, when its volume can clone.
    #[serde(default)]
    pub worktree_clone: Vec<String>,
    /// `[[run_module]]`: Run modules it adds.
    #[serde(default, rename = "run_module")]
    pub run_modules: Vec<RunModule>,
    /// `[agents.<name>]`: agent presets, shaped like `[agents.*]` in
    /// `config.toml`.
    #[serde(default)]
    pub agents: BTreeMap<String, AgentPreset>,
}

/// `[detect]`: which projects a plugin suits (drives the "enable for this
/// project?" hint).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detect {
    /// Paths relative to a project's worktree; the plugin matches when any
    /// of them exists. Empty: never suggested.
    #[serde(default)]
    pub files: Vec<String>,
}

impl Detect {
    /// True when `worktree` has one of [`Detect::files`].
    pub fn matches(&self, worktree: &Path) -> bool {
        self.files.iter().any(|f| worktree.join(f).exists())
    }
}

/// One way to check a requirement, as written in `any_of`: an argv array
/// (a command that must run and exit 0) or a string (a path that must
/// exist).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum CheckSpec {
    Command(Vec<String>),
    Path(String),
}

/// A normalised requirement check (see [`Requirement::checks`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Run this argv; success (exit 0) means installed. The first element
    /// is the program, looked up on the agent `PATH`.
    Command(Vec<String>),
    /// This file or folder exists on the host.
    Path(String),
}

/// `[[requires]]`: a tool the plugin needs on the host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    /// `[a-z0-9-]`, unique within the plugin.
    pub id: String,
    /// What the Setup view shows.
    pub label: String,
    /// Exactly one of `check`, `path` and `any_of` is set.
    pub check: Option<Vec<String>>,
    pub path: Option<String>,
    /// Satisfied when any of these passes.
    pub any_of: Option<Vec<CheckSpec>>,
    /// Per-OS install commands, run in a setup terminal.
    #[serde(default)]
    pub install: Install,
    /// The text of the Setup view's button for this requirement ("Sign in
    /// to Unity"); `None` means "Install". Short, plain text.
    pub action: Option<String>,
    /// Ids of requirements in the same plugin that must pass before this
    /// one can be acted on. Unknown ids and cycles are manifest errors.
    #[serde(default)]
    pub after: Vec<String>,
}

impl Requirement {
    /// The requirement's checks; it is met when any of them passes.
    pub fn checks(&self) -> Vec<Check> {
        if let Some(argv) = &self.check {
            return vec![Check::Command(argv.clone())];
        }
        if let Some(p) = &self.path {
            return vec![Check::Path(p.clone())];
        }
        self.any_of
            .iter()
            .flatten()
            .map(|c| match c {
                CheckSpec::Command(argv) => Check::Command(argv.clone()),
                CheckSpec::Path(p) => Check::Path(p.clone()),
            })
            .collect()
    }
}

/// `install.<os>`: a shell command line that installs a requirement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Install {
    pub windows: Option<String>,
    pub macos: Option<String>,
    pub linux: Option<String>,
}

impl Install {
    /// The command for `os` (as in [`std::env::consts::OS`]).
    pub fn for_os(&self, os: &str) -> Option<&str> {
        match os {
            "windows" => self.windows.as_deref(),
            "macos" => self.macos.as_deref(),
            "linux" => self.linux.as_deref(),
            _ => None,
        }
    }

    /// The command for the OS this is running on.
    pub fn for_this_os(&self) -> Option<&str> {
        self.for_os(std::env::consts::OS)
    }
}

/// Where a plugin Run module's program runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunOn {
    /// In the session's container on the server.
    #[default]
    Server,
    /// Built on the server, shipped to the user's machine and run there.
    Client,
    /// Straight on the daemon host, no container (GUI tools like the Unity
    /// Editor).
    Host,
}

/// A `build`/`run` command template of a run module: one command line for
/// every shell (`run = "..."`), or one per shell
/// (`run = { unix = "...", windows = "..." }`). `unix` is for `sh`
/// (containers, Linux and macOS hosts), `windows` for `cmd.exe` (Windows
/// hosts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Template {
    /// The same command line in every shell.
    Any(String),
    /// A command line per shell; a missing one means the module has
    /// nothing to run there.
    PerShell {
        unix: Option<String>,
        windows: Option<String>,
    },
}

impl Template {
    /// The command line for `sh` (`windows == false`) or for `cmd.exe`
    /// (`windows == true`), if it has one.
    pub fn for_shell(&self, windows: bool) -> Option<&str> {
        match self {
            Template::Any(s) => Some(s),
            Template::PerShell { unix, windows: w } => {
                if windows {
                    w.as_deref()
                } else {
                    unix.as_deref()
                }
            }
        }
    }

    /// Every command line it holds.
    pub fn all(&self) -> Vec<&str> {
        match self {
            Template::Any(s) => vec![s],
            Template::PerShell { unix, windows } => [unix, windows]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect(),
        }
    }
}

impl From<&str> for Template {
    fn from(s: &str) -> Self {
        Template::Any(s.to_string())
    }
}

impl<'de> Deserialize<'de> for Template {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Template;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a command line, or a table { unix = \"...\", windows = \"...\" }")
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Template, E> {
                Ok(Template::Any(s.to_string()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Template, A::Error> {
                let (mut unix, mut windows) = (None, None);
                while let Some(key) = map.next_key::<String>()? {
                    let slot = match key.as_str() {
                        "unix" => &mut unix,
                        "windows" => &mut windows,
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["unix", "windows"],
                            ));
                        }
                    };
                    if slot.is_some() {
                        return Err(serde::de::Error::custom(format!("`{key}` is set twice")));
                    }
                    *slot = Some(map.next_value::<String>()?);
                }
                Ok(Template::PerShell { unix, windows })
            }
        }
        d.deserialize_any(V)
    }
}

/// `[[run_module]]`: a Run module the plugin adds. `build`/`run` are
/// command templates (`{worktree}`, `{plugin_dir}`, `{target.<key>}`),
/// expanded by the Run side (`vibe_run::modules::DeclarativeModule`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunModule {
    /// `[a-z0-9-]`, unique within the plugin.
    pub name: String,
    /// One line for the Run view.
    pub describe: String,
    #[serde(default)]
    pub run_on: RunOn,
    /// Container image (not with `run_on = "host"`).
    pub image: Option<String>,
    pub build: Option<Template>,
    pub run: Option<Template>,
    /// Values for `{target.<key>}` placeholders a target doesn't set.
    #[serde(default)]
    pub defaults: BTreeMap<String, String>,
    /// Suggest a target with this name, using this module, to projects
    /// that enable the plugin and have no `.vibe/run.toml` yet.
    pub suggest: Option<String>,
    /// Ports the program listens on in its container (`run_on =
    /// "server"` only), used by targets that set no `ports` of their own.
    #[serde(default)]
    pub ports: Vec<PortSpec>,
}

/// A port a run module's program listens on inside the container: the
/// shape of a `.vibe/run.toml` target's `ports` entries.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortSpec {
    pub port: u16,
    /// What **Open** shows, e.g. `/admin`.
    #[serde(default = "root_path")]
    pub path: String,
    pub label: Option<String>,
}

fn root_path() -> String {
    "/".into()
}

/// True for a key usable as `{target.<key>}`: 1-64 of `[A-Za-z0-9_-]`.
pub fn is_valid_param(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// True for a Run target name: letters, digits, `-`, `_` and `.` (the
/// rule of `.vibe/run.toml`).
pub fn is_valid_target_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `[agents.<name>]`: an agent preset the plugin adds, with the keys of
/// `[agents.*]` in `config.toml`. A plugin can't redefine a built-in agent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPreset {
    pub command: String,
    pub protocol: Option<AgentProtocol>,
    pub acp_args: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub resume_args: Option<Vec<String>>,
    pub hooks: Option<HookFlavor>,
    pub session_prompt: Option<bool>,
}

impl AgentPreset {
    /// The agent spec, with the defaults of a new agent in `config.toml`.
    pub fn to_spec(&self, name: &str) -> AgentSpec {
        AgentSpec {
            name: name.to_string(),
            command: self.command.clone(),
            protocol: self.protocol.unwrap_or_default(),
            acp_args: self.acp_args.clone().unwrap_or_default(),
            args: self.args.clone().unwrap_or_default(),
            resume_args: self.resume_args.clone().unwrap_or_default(),
            hooks: self.hooks.unwrap_or_default(),
            session_prompt: self.session_prompt.unwrap_or(false),
        }
    }
}

/// A loaded, checked plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    /// The plugin folder, as given to [`Plugin::load`].
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl Plugin {
    /// Read and check `dir/plugin.toml`.
    pub fn load(dir: &Path) -> Result<Plugin, PluginError> {
        let path = dir.join(MANIFEST_FILE);
        let text = std::fs::read_to_string(&path).map_err(|e| PluginError::Io {
            path: path.clone(),
            msg: if e.kind() == std::io::ErrorKind::NotFound {
                format!("no {MANIFEST_FILE} in this plugin folder")
            } else {
                e.to_string()
            },
        })?;
        let manifest = parse(&text, &path)?;
        check_paths(&manifest, dir).map_err(|msg| PluginError::Invalid {
            path: path.clone(),
            msg,
        })?;
        Ok(Plugin {
            dir: dir.to_path_buf(),
            manifest,
        })
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    /// The Claude Code plugin folder to pass with `--plugin-dir`, if any.
    pub fn claude_plugin_dir(&self) -> Option<PathBuf> {
        self.manifest
            .claude_plugin
            .as_ref()
            .map(|p| self.dir.join(p))
    }

    /// True when the plugin suits the project at `worktree` ([`Detect`]).
    pub fn detects(&self, worktree: &Path) -> bool {
        self.manifest.detect.matches(worktree)
    }
}

/// Parse a manifest's text and check everything that doesn't need the
/// plugin folder. `path` is only used in errors.
pub(crate) fn parse(text: &str, path: &Path) -> Result<Manifest, PluginError> {
    // The schema first, so a manifest written for a newer format says so
    // rather than failing on the keys that format added.
    #[derive(Deserialize)]
    struct SchemaOnly {
        schema: Option<toml::Value>,
    }
    let invalid = |msg: String| PluginError::Invalid {
        path: path.to_path_buf(),
        msg,
    };
    let syntax = |msg: String| PluginError::Syntax {
        path: path.to_path_buf(),
        msg: msg.trim_end().to_string(),
    };
    let head: SchemaOnly = toml::from_str(text).map_err(|e| syntax(e.to_string()))?;
    match head.schema {
        None => return Err(invalid("missing `schema` (use `schema = 1`)".into())),
        Some(toml::Value::Integer(n)) if n == SCHEMA_VERSION as i64 => {}
        Some(toml::Value::Integer(n)) => {
            return Err(invalid(format!(
                "unsupported schema {n}: this Vibe IDE reads schema {SCHEMA_VERSION}"
            )));
        }
        Some(v) => {
            return Err(invalid(format!(
                "`schema` must be an integer, not {}",
                v.type_str()
            )));
        }
    }
    let m: Manifest = toml::from_str(text).map_err(|e| syntax(e.to_string()))?;
    check(&m).map_err(invalid)?;
    Ok(m)
}

/// True for a name that is safe as a folder on every OS: 1–64 of
/// `[a-z0-9-]`, not starting or ending with `-`, and not a reserved Windows
/// device name (`con`, `nul`, `com1`...).
pub fn is_valid_name(name: &str) -> bool {
    const RESERVED: &[&str] = &["con", "prn", "aux", "nul"];
    let reserved = RESERVED.contains(&name)
        || ((name.starts_with("com") || name.starts_with("lpt"))
            && name.len() == 4
            && name.as_bytes()[3].is_ascii_digit());
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !reserved
}

fn check_name(what: &str, name: &str) -> Result<(), String> {
    if is_valid_name(name) {
        Ok(())
    } else {
        Err(format!(
            "{what} {name:?} must be 1-64 of a-z, 0-9 and '-', not start or end with '-', \
             and not be a reserved name"
        ))
    }
}

/// A path written in a manifest must be relative and stay below where it's
/// resolved: no root, drive or `..`. Checked by hand (not with
/// `Path::is_absolute`) so `C:\x` is refused on Linux too.
fn check_relative(what: &str, p: &str) -> Result<(), String> {
    let bad = if p.trim().is_empty() {
        Some("is empty")
    } else if p.starts_with('/') || p.starts_with('\\') || p.contains(':') {
        Some("must be relative")
    } else if p.split(['/', '\\']).any(|c| c == "..") {
        Some("must not use '..'")
    } else {
        None
    };
    match bad {
        Some(why) => Err(format!("{what} {p:?} {why}")),
        None => Ok(()),
    }
}

fn check(m: &Manifest) -> Result<(), String> {
    check_name("plugin name", &m.name)?;
    if m.version.trim().is_empty() {
        return Err("`version` is empty".into());
    }
    for f in &m.detect.files {
        check_relative("detect file", f)?;
    }

    let mut ids = BTreeSet::new();
    for r in &m.requires {
        check_name("requirement id", &r.id)?;
        if !ids.insert(r.id.as_str()) {
            return Err(format!("two requirements have the id {:?}", r.id));
        }
        if r.label.trim().is_empty() {
            return Err(format!("requirement {:?}: `label` is empty", r.id));
        }
        let ways = [r.check.is_some(), r.path.is_some(), r.any_of.is_some()]
            .iter()
            .filter(|b| **b)
            .count();
        if ways != 1 {
            return Err(format!(
                "requirement {:?}: set exactly one of `check`, `path` and `any_of`",
                r.id
            ));
        }
        if r.any_of.as_ref().is_some_and(|a| a.is_empty()) {
            return Err(format!("requirement {:?}: `any_of` is empty", r.id));
        }
        for c in r.checks() {
            match c {
                Check::Command(argv) if argv.first().is_none_or(|p| p.trim().is_empty()) => {
                    return Err(format!(
                        "requirement {:?}: a check command has no program",
                        r.id
                    ));
                }
                Check::Path(p) if p.trim().is_empty() => {
                    return Err(format!("requirement {:?}: a check path is empty", r.id));
                }
                _ => {}
            }
        }
        if let Some(a) = &r.action {
            if a.trim().is_empty() {
                return Err(format!("requirement {:?}: `action` is empty", r.id));
            }
            if a.chars().count() > MAX_ACTION_LEN || a.chars().any(char::is_control) {
                return Err(format!(
                    "requirement {:?}: `action` must be one line of at most {MAX_ACTION_LEN} characters",
                    r.id
                ));
            }
        }
        for cmd in [&r.install.windows, &r.install.macos, &r.install.linux]
            .into_iter()
            .flatten()
        {
            if cmd.trim().is_empty() {
                return Err(format!(
                    "requirement {:?}: an install command is empty",
                    r.id
                ));
            }
        }
    }

    check_order(&m.requires)?;

    if let Some(p) = &m.claude_plugin {
        check_relative("claude_plugin", p)?;
    }

    let mut clones = BTreeSet::new();
    for p in &m.worktree_clone {
        check_relative("worktree_clone path", p)?;
        let parts: Vec<&str> = p
            .split(['/', '\\'])
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        if parts.is_empty() {
            return Err(format!(
                "worktree_clone path {p:?} names the project root; list cache folders inside it"
            ));
        }
        if parts[0].eq_ignore_ascii_case(".git") {
            return Err(format!(
                "worktree_clone path {p:?} is inside .git, which git manages"
            ));
        }
        if !clones.insert(parts.join("/")) {
            return Err(format!("worktree_clone lists {p:?} twice"));
        }
    }

    let mut modules = BTreeSet::new();
    for rm in &m.run_modules {
        check_name("run module name", &rm.name)?;
        if !modules.insert(rm.name.as_str()) {
            return Err(format!("two run modules are named {:?}", rm.name));
        }
        if rm.describe.trim().is_empty() {
            return Err(format!("run module {:?}: `describe` is empty", rm.name));
        }
        if rm.run_on == RunOn::Host && rm.image.is_some() {
            return Err(format!(
                "run module {:?}: `image` can't be used with run_on = \"host\"",
                rm.name
            ));
        }
        match rm.run_on {
            RunOn::Client if !rm.ports.is_empty() => {
                return Err(format!(
                    "run module {:?}: runs on the client, so it can't publish ports",
                    rm.name
                ));
            }
            RunOn::Host if !rm.ports.is_empty() => {
                return Err(format!(
                    "run module {:?}: runs on the host, so it has no ports to publish (it listens on the host already)",
                    rm.name
                ));
            }
            _ => {}
        }
        let mut ports = BTreeSet::new();
        for p in &rm.ports {
            if p.port == 0 || !ports.insert(p.port) {
                return Err(format!(
                    "run module {:?}: port {} is zero or listed twice",
                    rm.name, p.port
                ));
            }
            if !p.path.starts_with('/') {
                return Err(format!(
                    "run module {:?}: port path {:?} must start with '/'",
                    rm.name, p.path
                ));
            }
        }
        for (key, t) in [("build", &rm.build), ("run", &rm.run)] {
            let Some(Template::PerShell { unix, windows }) = t else {
                continue;
            };
            if unix.is_none() && windows.is_none() {
                return Err(format!(
                    "run module {:?}: `{key}` per shell needs `unix`, `windows` or both",
                    rm.name
                ));
            }
            if [unix, windows]
                .into_iter()
                .flatten()
                .any(|s| s.trim().is_empty())
            {
                return Err(format!(
                    "run module {:?}: `{key}` has an empty command line",
                    rm.name
                ));
            }
            if rm.run_on != RunOn::Host && unix.is_none() {
                return Err(format!(
                    "run module {:?}: `{key}` runs in a container (sh), so it needs `unix`",
                    rm.name
                ));
            }
        }
        let has = |t: &Option<Template>| {
            t.as_ref()
                .is_some_and(|t| t.all().iter().any(|s| !s.trim().is_empty()))
        };
        if !has(&rm.build) && !has(&rm.run) {
            return Err(format!(
                "run module {:?}: set `build`, `run` or both",
                rm.name
            ));
        }
        for key in rm.defaults.keys() {
            if !is_valid_param(key) {
                return Err(format!(
                    "run module {:?}: default {key:?} must be 1-64 of A-Z, a-z, 0-9, '_' and '-'",
                    rm.name
                ));
            }
        }
        if let Some(t) = &rm.suggest
            && !is_valid_target_name(t)
        {
            return Err(format!(
                "run module {:?}: suggested target name {t:?} may only use letters, digits, '-', '_' and '.'",
                rm.name
            ));
        }
    }

    for (name, a) in &m.agents {
        check_name("agent name", name)?;
        if is_builtin(name) {
            return Err(format!(
                "agent {name:?} is a built-in agent; a plugin can only add new ones"
            ));
        }
        if a.command.trim().is_empty() {
            return Err(format!("agent {name:?}: `command` is empty"));
        }
    }
    Ok(())
}

/// The longest button text a requirement's `action` may have.
pub const MAX_ACTION_LEN: usize = 40;

/// `after` lists name other requirements of the plugin (ids already
/// checked unique), never the requirement itself, and never form a cycle.
fn check_order(reqs: &[Requirement]) -> Result<(), String> {
    let by_id: BTreeMap<&str, &Requirement> = reqs.iter().map(|r| (r.id.as_str(), r)).collect();
    for r in reqs {
        for a in &r.after {
            if a == &r.id {
                return Err(format!("requirement {:?}: `after` names itself", r.id));
            }
            if !by_id.contains_key(a.as_str()) {
                return Err(format!(
                    "requirement {:?}: `after` names {a:?}, which isn't a requirement of this plugin",
                    r.id
                ));
            }
        }
    }
    // Depth-first search; 1 = on the current path, 2 = done.
    fn visit<'a>(
        id: &'a str,
        by_id: &BTreeMap<&'a str, &'a Requirement>,
        state: &mut BTreeMap<&'a str, u8>,
        path: &mut Vec<&'a str>,
    ) -> Result<(), String> {
        match state.get(id) {
            Some(2) => return Ok(()),
            Some(_) => {
                let start = path.iter().position(|p| *p == id).unwrap_or(0);
                let mut cycle: Vec<&str> = path[start..].to_vec();
                cycle.push(id);
                return Err(format!(
                    "requirements wait on each other in a cycle: {}",
                    cycle.join(" -> ")
                ));
            }
            None => {}
        }
        state.insert(id, 1);
        path.push(id);
        for a in &by_id[id].after {
            visit(a.as_str(), by_id, state, path)?;
        }
        path.pop();
        state.insert(id, 2);
        Ok(())
    }
    let mut state = BTreeMap::new();
    for r in reqs {
        visit(r.id.as_str(), &by_id, &mut state, &mut Vec::new())?;
    }
    Ok(())
}

/// Paths that must exist inside the plugin folder: `claude_plugin` is a
/// folder there, and (after resolving symlinks) doesn't lead out of it.
fn check_paths(m: &Manifest, dir: &Path) -> Result<(), String> {
    let Some(p) = &m.claude_plugin else {
        return Ok(());
    };
    let root = dir
        .canonicalize()
        .map_err(|e| format!("plugin folder: {e}"))?;
    let target = dir
        .join(p)
        .canonicalize()
        .map_err(|_| format!("claude_plugin {p:?} doesn't exist in the plugin folder"))?;
    if !target.starts_with(&root) {
        return Err(format!(
            "claude_plugin {p:?} leads outside the plugin folder"
        ));
    }
    if !target.is_dir() {
        return Err(format!("claude_plugin {p:?} is not a folder"));
    }
    Ok(())
}
