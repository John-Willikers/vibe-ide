//! Runner modules: each kind of project knows how to build and run itself.
//!
//! A [`Module`] turns a [`Target`] into a [`RunPlan`]: plain data the
//! [`docker`](crate::docker) sandbox (or, for `run_on = "host"`, the
//! [`host`](crate::host) launch) executes. The built-in modules are in
//! [`MODULES`]; plugins add [`DeclarativeModule`]s, and [`Modules`] is the
//! lookup over both for one worktree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::profile::{PortSpec, RunOn, TARGET_KEYS, Target};
use crate::shell::Shell;
use crate::template::{self, Var};
use crate::{CACHE_DIR, PLUGIN_DIR, WORK_DIR};

/// Image for targets that name none (`command` module).
pub const DEFAULT_IMAGE: &str = "debian:bookworm";
/// Image for `cargo` targets that name none.
pub const RUST_IMAGE: &str = "rust:bookworm";

/// What to execute for one target: plain data, sandbox-agnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPlan {
    pub target: String,
    pub module: String,
    pub run_on: RunOn,
    /// The container image (empty for host targets).
    pub image: String,
    /// Build the image from this worktree-relative Dockerfile instead.
    pub dockerfile: Option<String>,
    /// Baked (as root) into a cached image on top of `image`.
    pub setup: Vec<String>,
    /// Shell commands, run in the worktree (at its session path, see
    /// [`crate::session_work_dir`]): the build, then the program.
    pub build: Option<String>,
    pub run: Option<String>,
    pub ports: Vec<PortSpec>,
    pub env: BTreeMap<String, String>,
    /// Container paths (under [`WORK_DIR`] or [`CACHE_DIR`]) of the files
    /// shipped to the client; the first is the program.
    pub artifacts: Vec<String>,
    /// Arguments for the client program.
    pub args: Vec<String>,
    /// A plugin module's folder on the daemon's machine: mounted
    /// read-only at [`PLUGIN_DIR`] in the container (`{plugin_dir}`).
    pub plugin_dir: Option<PathBuf>,
}

impl RunPlan {
    /// The POSIX shell command: the build, then (server and host targets)
    /// the program. Not `exec`ed: `run` may be a compound command
    /// (`a && b`); the container's `--init` forwards signals either way.
    /// `None` when there is nothing to do.
    pub fn command(&self) -> Option<String> {
        let mut parts = vec!["set -e".to_string()];
        if let Some(b) = &self.build {
            parts.push(b.clone());
        }
        if self.run_on != RunOn::Client
            && let Some(r) = &self.run
        {
            parts.push(r.clone());
        }
        (parts.len() > 1).then(|| parts.join("\n"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("target {target:?}: {message}")]
pub struct PlanError {
    pub target: String,
    pub message: String,
}

fn err(t: &Target, message: impl Into<String>) -> PlanError {
    PlanError {
        target: t.name.clone(),
        message: message.into(),
    }
}

/// What a module may need to know beyond the target.
#[derive(Debug, Clone, Copy)]
pub struct PlanContext<'a> {
    /// The session's worktree on the daemon's machine: `{worktree}` of
    /// host targets.
    pub worktree: &'a Path,
    /// The shell host targets' commands run in ([`Shell::host`]).
    pub host_shell: Shell,
}

impl<'a> PlanContext<'a> {
    /// For a worktree on this machine.
    pub fn new(worktree: &'a Path) -> Self {
        Self {
            worktree,
            host_shell: Shell::host(),
        }
    }
}

pub trait Module: Sync {
    fn name(&self) -> &str;
    /// One line for the UI.
    fn describe(&self) -> &str;
    /// Where its targets run when they don't say (`run_on`).
    fn run_on(&self) -> RunOn {
        RunOn::Server
    }
    fn plan(&self, t: &Target, cx: &PlanContext<'_>) -> Result<RunPlan, PlanError>;
}

/// The built-in modules, by name.
pub static MODULES: &[&dyn Module] = &[&Command, &Cargo];

/// A built-in module.
pub fn module(name: &str) -> Option<&'static dyn Module> {
    MODULES.iter().copied().find(|m| m.name() == name)
}

/// Plan `t` with the built-in modules (host paths relative to the current
/// directory). See [`Modules::plan`] for plugin modules.
pub fn plan(t: &Target) -> Result<RunPlan, PlanError> {
    Modules::builtin().plan(t, &PlanContext::new(Path::new(".")))
}

/// The modules a worktree can use: the built-in [`MODULES`], then those of
/// the plugins it enables, in the order it enables them.
#[derive(Debug, Clone, Default)]
pub struct Modules {
    plugins: Vec<DeclarativeModule>,
    /// Plugins the worktree enables that aren't installed (or are broken):
    /// named when a target asks for a module nobody has.
    pub missing: Vec<String>,
    /// Plugin modules left out because an earlier module has their name.
    pub shadowed: Vec<String>,
}

impl Modules {
    /// Only the built-in modules.
    pub fn builtin() -> Self {
        Self::default()
    }

    /// The built-in modules plus the run modules of `plugins` (in order).
    /// A module whose name is taken (by a built-in or an earlier plugin)
    /// is left out and noted in [`Modules::shadowed`].
    pub fn with_plugins<'a>(plugins: impl IntoIterator<Item = &'a vibe_plugin::Plugin>) -> Self {
        let mut out = Self::builtin();
        for p in plugins {
            for spec in &p.manifest.run_modules {
                if let Some(owner) = out.owner(&spec.name) {
                    out.shadowed.push(format!(
                        "plugin {:?}: run module {:?} is already defined by {owner}",
                        p.name(),
                        spec.name
                    ));
                    continue;
                }
                out.plugins.push(DeclarativeModule::new(p, spec));
            }
        }
        out
    }

    /// The modules of the plugins the project at `worktree` enables (its
    /// `.vibe/plugins.toml`) among `set`. An unreadable plugin list is an
    /// error; enabled plugins that aren't installed are [`Modules::missing`].
    pub fn for_worktree(
        set: &vibe_plugin::PluginSet,
        worktree: &Path,
    ) -> Result<Self, vibe_plugin::PluginError> {
        let enabled = set.enabled_for(worktree)?;
        let mut out = Self::with_plugins(enabled.plugins.iter().copied());
        out.missing = enabled.missing;
        Ok(out)
    }

    /// Who defines module `name` already, if anyone.
    fn owner(&self, name: &str) -> Option<String> {
        if module(name).is_some() {
            return Some("a built-in module".into());
        }
        self.plugins
            .iter()
            .find(|m| m.spec.name == name)
            .map(|m| format!("plugin {:?}", m.plugin))
    }

    /// The module called `name`.
    pub fn get(&self, name: &str) -> Option<&dyn Module> {
        module(name).or_else(|| {
            self.plugins
                .iter()
                .find(|m| m.spec.name == name)
                .map(|m| m as &dyn Module)
        })
    }

    /// Every module: the built-in ones, then the plugins'.
    pub fn all(&self) -> Vec<&dyn Module> {
        MODULES
            .iter()
            .copied()
            .chain(self.plugins.iter().map(|m| m as &dyn Module))
            .collect()
    }

    /// The plugin modules.
    pub fn plugin_modules(&self) -> &[DeclarativeModule] {
        &self.plugins
    }

    /// Where `t` runs: its `run_on`, else its module's.
    pub fn run_on(&self, t: &Target) -> RunOn {
        t.run_on.unwrap_or_else(|| {
            self.get(t.module_name())
                .map(|m| m.run_on())
                .unwrap_or_default()
        })
    }

    /// The targets plugin modules suggest (`suggest` in `plugin.toml`), for
    /// a repo without a run profile.
    pub fn suggested(&self) -> Vec<Target> {
        self.plugins
            .iter()
            .filter_map(DeclarativeModule::suggested_target)
            .collect()
    }

    /// Plan `t` with its module, and check the result makes sense.
    pub fn plan(&self, t: &Target, cx: &PlanContext<'_>) -> Result<RunPlan, PlanError> {
        let name = t.module_name();
        let m = self.get(name).ok_or_else(|| {
            let known: Vec<_> = self.all().iter().map(|m| m.name().to_string()).collect();
            // The missing plugin is the likely cause, and long messages get
            // cut off in the target menu: say it first.
            let msg = if self.missing.is_empty() {
                format!("unknown module {name:?} (known: {})", known.join(", "))
            } else {
                format!(
                    "plugin {} not installed here or failed to load (see Settings → Plugins); \
                     unknown module {name:?} (known: {})",
                    self.missing.join(", "),
                    known.join(", ")
                )
            };
            err(t, msg)
        })?;
        let run_on = t.run_on.unwrap_or_else(|| m.run_on());
        if run_on == RunOn::Host {
            for (key, set) in [
                ("image", t.image.is_some()),
                ("dockerfile", t.dockerfile.is_some()),
                ("setup", !t.setup.is_empty()),
            ] {
                if set {
                    return Err(err(
                        t,
                        format!("runs on the host, without a container, so `{key}` can't be used"),
                    ));
                }
            }
        }
        if let Some(df) = &t.dockerfile {
            if t.image.is_some() || !t.setup.is_empty() {
                return Err(err(
                    t,
                    "`dockerfile` replaces `image` and `setup`: use one or the other",
                ));
            }
            let bad = df.is_empty()
                || df.starts_with('/')
                || df.contains('\\')
                || df.split('/').any(|c| c == "..");
            if bad {
                return Err(err(
                    t,
                    format!("dockerfile {df:?} must be a path inside the repo"),
                ));
            }
        }
        let mut p = m.plan(t, cx)?;
        if p.run_on != RunOn::Host {
            p.artifacts = p
                .artifacts
                .iter()
                .map(|a| {
                    container_path(a).ok_or_else(|| {
                        err(
                            t,
                            format!("artifact {a:?} must be inside the worktree or {CACHE_DIR}"),
                        )
                    })
                })
                .collect::<Result<_, _>>()?;
        }
        match p.run_on {
            RunOn::Server => {
                if p.command().is_none() {
                    return Err(err(t, "has nothing to do: set `build` and/or `run`"));
                }
            }
            RunOn::Client => {
                if p.artifacts.is_empty() {
                    return Err(err(
                        t,
                        "runs on the client, so it needs `artifacts` (the first is launched)",
                    ));
                }
                if !p.ports.is_empty() {
                    return Err(err(t, "runs on the client, so it can't publish ports"));
                }
            }
            RunOn::Host => {
                if p.command().is_none() {
                    return Err(err(t, "has nothing to do: set `build` and/or `run`"));
                }
                if !p.ports.is_empty() {
                    return Err(err(
                        t,
                        "runs on the host, so it has no ports to publish (it listens on the host already)",
                    ));
                }
                if !p.artifacts.is_empty() {
                    return Err(err(t, "runs on the host, so it has no `artifacts` to ship"));
                }
            }
        }
        Ok(p)
    }
}

/// `a` as an absolute container path: relative paths are in the worktree;
/// absolute ones must be under [`WORK_DIR`] or [`CACHE_DIR`]. No `..`.
pub fn container_path(a: &str) -> Option<String> {
    if a.is_empty() || a.split('/').any(|c| c == "..") || a.contains('\\') {
        return None;
    }
    let p = if a.starts_with('/') {
        a.to_string()
    } else {
        format!("{WORK_DIR}/{a}")
    };
    let inside = |root: &str| {
        p.strip_prefix(root)
            .is_some_and(|r| r.starts_with('/') && r.len() > 1)
    };
    (inside(WORK_DIR) || inside(CACHE_DIR)).then_some(p)
}

fn base_plan(t: &Target, default_image: &str, run_on: RunOn) -> RunPlan {
    RunPlan {
        target: t.name.clone(),
        module: t.module_name().to_string(),
        run_on,
        image: if run_on == RunOn::Host {
            String::new()
        } else {
            t.image.clone().unwrap_or_else(|| default_image.to_string())
        },
        dockerfile: t.dockerfile.clone(),
        setup: t.setup.clone(),
        build: t.build.clone(),
        run: t.run.clone(),
        ports: t.ports.clone(),
        env: t.env.clone(),
        artifacts: t.artifacts.clone(),
        args: t.args.clone(),
        plugin_dir: None,
    }
}

/// Refuse the `cargo` module's keys.
fn no_cargo_keys(t: &Target) -> Result<(), PlanError> {
    for (key, set) in [
        ("package", t.package.is_some()),
        ("bin", t.bin.is_some()),
        ("triple", t.triple.is_some()),
        ("profile", t.profile.is_some()),
        ("features", !t.features.is_empty()),
    ] {
        if set {
            return Err(err(t, format!("`{key}` is for module = \"cargo\"")));
        }
    }
    Ok(())
}

/// Refuse keys the target's module doesn't take (`taken`: those it does).
fn no_other_keys(t: &Target, taken: &BTreeSet<String>) -> Result<(), PlanError> {
    let unknown: Vec<&str> = t
        .extra
        .keys()
        .filter(|k| !taken.contains(*k))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let list = unknown
        .iter()
        .map(|k| format!("`{k}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let takes = if taken.is_empty() {
        String::new()
    } else {
        format!(
            "; module {:?} also takes {}",
            t.module_name(),
            taken
                .iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Err(err(t, format!("unknown key {list}{takes}")))
}

/// Any shell commands: the escape hatch.
pub struct Command;

impl Module for Command {
    fn name(&self) -> &str {
        "command"
    }
    fn describe(&self) -> &str {
        "Shell commands in a container, or on the host"
    }
    fn plan(&self, t: &Target, _cx: &PlanContext<'_>) -> Result<RunPlan, PlanError> {
        no_cargo_keys(t)?;
        no_other_keys(t, &BTreeSet::new())?;
        Ok(base_plan(t, DEFAULT_IMAGE, t.run_on.unwrap_or_default()))
    }
}

/// A plugin's `[[run_module]]`: `build`/`run` command templates expanded
/// for each target (see [`crate::template`]):
///
/// - `{worktree}`: the session's worktree (`/work` in a container, its
///   real path on the host);
/// - `{plugin_dir}`: the plugin's folder ([`PLUGIN_DIR`], mounted
///   read-only, in a container; its real path on the host);
/// - `{target.name}`, `{target.<key>}`: the target's name, and its own
///   keys (the module's parameters), else the module's `defaults`.
///
/// Values are inserted quoted for the shell the command runs in. A target
/// using the module can't set `build`/`run` (the module brings them) nor a
/// different `run_on`; keys no template uses are errors. The module's
/// `ports` are published for targets that list none (a target's own
/// `ports` replace them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarativeModule {
    /// The plugin that declares it.
    pub plugin: String,
    /// That plugin's folder.
    pub plugin_dir: PathBuf,
    pub spec: vibe_plugin::RunModule,
}

impl DeclarativeModule {
    pub fn new(plugin: &vibe_plugin::Plugin, spec: &vibe_plugin::RunModule) -> Self {
        Self {
            plugin: plugin.name().to_string(),
            plugin_dir: plugin.dir.clone(),
            spec: spec.clone(),
        }
    }

    /// The target it suggests (`suggest`), if any: just a name and the
    /// module, so the module's `ports` (and defaults) apply when planned.
    pub fn suggested_target(&self) -> Option<Target> {
        self.spec.suggest.as_ref().map(|name| Target {
            name: name.clone(),
            module: Some(self.spec.name.clone()),
            ..Target::default()
        })
    }

    /// The templates' `{target.<key>}` keys (`name` excluded).
    pub fn params(&self) -> Result<BTreeSet<String>, String> {
        let mut keys = BTreeSet::new();
        for tpl in [&self.spec.build, &self.spec.run]
            .into_iter()
            .flatten()
            .flat_map(vibe_plugin::Template::all)
        {
            template::expand(tpl, Shell::Posix, |v| {
                if let Var::Target(k) = v
                    && k != "name"
                {
                    keys.insert(k.to_string());
                }
                Ok(String::new())
            })?;
        }
        Ok(keys)
    }

    /// [`DeclarativeModule::params`] with their defaults (`defaults`): a
    /// key without one must be set by the target.
    pub fn params_with_defaults(&self) -> Result<Vec<(String, Option<String>)>, String> {
        Ok(self
            .params()?
            .into_iter()
            .map(|k| {
                let d = self.spec.defaults.get(&k).cloned();
                (k, d)
            })
            .collect())
    }
}

impl Module for DeclarativeModule {
    fn name(&self) -> &str {
        &self.spec.name
    }
    fn describe(&self) -> &str {
        &self.spec.describe
    }
    fn run_on(&self) -> RunOn {
        self.spec.run_on.into()
    }
    fn plan(&self, t: &Target, cx: &PlanContext<'_>) -> Result<RunPlan, PlanError> {
        let run_on = self.run_on();
        if let Some(r) = t.run_on
            && r != run_on
        {
            return Err(err(
                t,
                format!(
                    "module {:?} runs on the {place}: remove `run_on` or set it to \"{place}\"",
                    self.spec.name,
                    place = place_name(run_on)
                ),
            ));
        }
        if t.build.is_some() || t.run.is_some() {
            return Err(err(
                t,
                format!(
                    "module {:?} (plugin {:?}) brings its own `build` and `run`",
                    self.spec.name, self.plugin
                ),
            ));
        }
        no_cargo_keys(t)?;
        let plugin_err = |m: String| {
            err(
                t,
                format!(
                    "module {:?} (plugin {:?}): {m}",
                    self.spec.name, self.plugin
                ),
            )
        };
        let params = self.params().map_err(plugin_err)?;
        no_other_keys(t, &params)?;

        let (shell, worktree, plugin_dir) = match run_on {
            RunOn::Host => (
                cx.host_shell,
                cx.worktree.to_string_lossy().into_owned(),
                self.plugin_dir.to_string_lossy().into_owned(),
            ),
            RunOn::Server | RunOn::Client => {
                (Shell::Posix, WORK_DIR.to_string(), PLUGIN_DIR.to_string())
            }
        };
        let value = |v: Var<'_>| -> Result<String, String> {
            match v {
                Var::Worktree => Ok(worktree.clone()),
                Var::PluginDir => Ok(plugin_dir.clone()),
                Var::Target("name") => Ok(t.name.clone()),
                Var::Target(k) if TARGET_KEYS.contains(&k) => Err(format!(
                    "{{target.{k}}}: only `name` and the module's own keys can be used"
                )),
                Var::Target(k) => match t.extra.get(k) {
                    Some(v) => scalar(k, v),
                    None => self.spec.defaults.get(k).cloned().ok_or_else(|| {
                        format!("needs `{k}` (set it on the target; the module has no default)")
                    }),
                },
            }
        };
        let windows = shell == Shell::Cmd;
        let has_one = |tpl: &Option<vibe_plugin::Template>| {
            tpl.as_ref()
                .and_then(|t| t.for_shell(windows))
                .is_some_and(|s| !s.trim().is_empty())
        };
        if !has_one(&self.spec.build) && !has_one(&self.spec.run) {
            return Err(plugin_err(format!(
                "has no command for {} (its `build` and `run` only set `{}`)",
                if windows {
                    "Windows (cmd.exe)"
                } else {
                    "sh (Linux, macOS, containers)"
                },
                if windows { "unix" } else { "windows" },
            )));
        }
        let expand = |tpl: &Option<vibe_plugin::Template>| -> Result<Option<String>, PlanError> {
            tpl.as_ref()
                .and_then(|t| t.for_shell(windows))
                .filter(|s| !s.trim().is_empty())
                .map(|s| template::expand(s, shell, &value))
                .transpose()
                .map_err(plugin_err)
        };
        let mut p = base_plan(
            t,
            self.spec.image.as_deref().unwrap_or(DEFAULT_IMAGE),
            run_on,
        );
        p.build = expand(&self.spec.build)?;
        p.run = expand(&self.spec.run)?;
        // The module's ports, unless the target lists its own.
        if t.ports.is_empty() {
            p.ports = self
                .spec
                .ports
                .iter()
                .cloned()
                .map(PortSpec::from)
                .collect();
        }
        if run_on != RunOn::Host {
            p.plugin_dir = Some(self.plugin_dir.clone());
        }
        Ok(p)
    }
}

fn place_name(r: RunOn) -> &'static str {
    match r {
        RunOn::Server => "server",
        RunOn::Client => "client",
        RunOn::Host => "host",
    }
}

/// A target key's value as template text: strings, numbers and booleans.
fn scalar(key: &str, v: &toml::Value) -> Result<String, String> {
    match v {
        toml::Value::String(s) => Ok(s.clone()),
        toml::Value::Integer(i) => Ok(i.to_string()),
        toml::Value::Float(f) => Ok(f.to_string()),
        toml::Value::Boolean(b) => Ok(b.to_string()),
        other => Err(format!(
            "`{key}` must be a string, number or boolean, not {}",
            other.type_str()
        )),
    }
}

/// Runs before a cargo target's build (POSIX `sh`, under `set -e`).
///
/// Every session of a project builds into the same target dir, and cargo
/// (1.8x on) names a workspace crate's artifacts by its path *relative to
/// the workspace*, so sessions' own paths ([`crate::session_work_dir`]) no
/// longer keep them apart: one `vibe-core` slot serves every session, and
/// cargo calls it fresh by file mtimes. A session whose files are older
/// than another session's last build then links that session's crates
/// (stale code, errors about fields that don't exist on this branch).
///
/// So when another session's tree built here last, this one's files are
/// touched first: cargo rebuilds the workspace crates, while registry
/// dependencies stay shared. The tree that built last is kept in
/// `.vibe-run-tree`, and a lock on the target dir keeps two sessions'
/// builds from interleaving (where `flock` exists). Files listed by git
/// when it works in the container (a worktree's `.git` points outside it),
/// else everything but `target` and `.git`.
pub const CARGO_TREE_GUARD: &str = r#"mkdir -p "$CARGO_TARGET_DIR"
exec 9>>"$CARGO_TARGET_DIR/.vibe-run.lock"
if command -v flock >/dev/null 2>&1; then flock 9; fi
if [ "$(cat "$CARGO_TARGET_DIR/.vibe-run-tree" 2>/dev/null)" != "$PWD" ]; then
  echo "vibe-run: another session built in $CARGO_TARGET_DIR last; refreshing this tree's mtimes"
  { git ls-files -z -co --exclude-standard 2>/dev/null || find . -name target -prune -o -name .git -prune -o -type f -print0; } | xargs -0 -r touch -c || true
  printf '%s
' "$PWD" > "$CARGO_TARGET_DIR/.vibe-run-tree"
fi"#;

/// A Rust binary: `cargo build`, then run it on the server or ship it to
/// the client (cross-compiled with `triple`).
pub struct Cargo;

impl Cargo {
    /// Target directory, shared by the project's sessions (cached).
    pub const TARGET_DIR: &str = "/cache/target";
}

impl Module for Cargo {
    fn name(&self) -> &str {
        "cargo"
    }
    fn describe(&self) -> &str {
        "Rust: cargo build, run on the server or ship to your machine"
    }
    fn plan(&self, t: &Target, _cx: &PlanContext<'_>) -> Result<RunPlan, PlanError> {
        let run_on = t.run_on.unwrap_or_default();
        if run_on == RunOn::Host {
            return Err(err(
                t,
                "module = \"cargo\" builds in a container; for the host, use module = \"command\" with run_on = \"host\"",
            ));
        }
        no_other_keys(t, &BTreeSet::new())?;
        let mut p = base_plan(t, RUST_IMAGE, run_on);
        let profile = t.profile.as_deref().unwrap_or("dev");
        let bin = t
            .bin
            .clone()
            .or_else(|| t.package.clone())
            .ok_or_else(|| err(t, "module = \"cargo\" needs `package` or `bin`"))?;
        let mut cmd = format!("cargo build --profile {}", crate::quote(profile));
        if let Some(pkg) = &t.package {
            cmd += &format!(" -p {}", crate::quote(pkg));
        }
        cmd += &format!(" --bin {}", crate::quote(&bin));
        if let Some(tr) = &t.triple {
            cmd += &format!(" --target {}", crate::quote(tr));
        }
        if !t.features.is_empty() {
            cmd += &format!(" --features {}", crate::quote(&t.features.join(",")));
        }
        p.build = Some(match &t.build {
            // A `build` given too runs first (codegen, assets...).
            Some(pre) => format!("{CARGO_TREE_GUARD}\n{pre}\n{cmd}"),
            None => format!("{CARGO_TREE_GUARD}\n{cmd}"),
        });
        let mut setup = Vec::new();
        // A Dockerfile brings its own toolchain.
        if let Some(tr) = t.triple.as_ref().filter(|_| t.dockerfile.is_none()) {
            if tr.ends_with("-windows-gnu") {
                setup.push(
                    "apt-get update && apt-get install -y --no-install-recommends mingw-w64 && rm -rf /var/lib/apt/lists/*"
                        .to_string(),
                );
            }
            setup.push(format!("rustup target add {}", crate::quote(tr)));
        }
        setup.extend(t.setup.iter().cloned());
        p.setup = setup;
        p.env
            .entry("CARGO_TARGET_DIR".into())
            .or_insert_with(|| Self::TARGET_DIR.into());

        let dir = match profile {
            "dev" | "test" => "debug",
            "release" | "bench" => "release",
            other => other,
        };
        let exe = if t.triple.as_deref().is_some_and(|tr| tr.contains("windows")) {
            ".exe"
        } else {
            ""
        };
        let triple_dir = t
            .triple
            .as_deref()
            .map(|tr| format!("{tr}/"))
            .unwrap_or_default();
        let program = format!("{}/{triple_dir}{dir}/{bin}{exe}", Self::TARGET_DIR);
        match run_on {
            RunOn::Server | RunOn::Host => {
                if t.run.is_none() {
                    let args: Vec<_> = t.args.iter().map(|a| crate::quote(a)).collect();
                    p.run = Some(
                        std::iter::once(program)
                            .chain(args)
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                }
            }
            RunOn::Client => {
                p.artifacts.insert(0, program);
            }
        }
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    fn one(text: &str) -> Result<RunPlan, PlanError> {
        plan(&parse(text).unwrap().targets[0])
    }

    #[test]
    fn command_runs_build_then_execs_run() {
        let p = one("[[target]]\nname = \"w\"\nbuild = \"npm ci\"\nrun = \"npm start\"\n").unwrap();
        assert_eq!(p.image, DEFAULT_IMAGE);
        assert_eq!(p.command().unwrap(), "set -e\nnpm ci\nnpm start");
    }

    #[test]
    fn server_target_needs_something_to_do() {
        assert!(one("[[target]]\nname = \"w\"\n").is_err());
    }

    #[test]
    fn unknown_module_lists_the_known_ones() {
        let e = one("[[target]]\nname = \"w\"\nmodule = \"nope\"\nrun = \"x\"\n").unwrap_err();
        assert!(e.message.contains("command, cargo"), "{e}");
    }

    #[test]
    fn cargo_keys_need_the_cargo_module() {
        assert!(one("[[target]]\nname = \"w\"\nrun = \"x\"\npackage = \"p\"\n").is_err());
    }

    #[test]
    fn cargo_server_runs_the_built_binary() {
        let p = one("[[target]]\nname = \"api\"\nmodule = \"cargo\"\npackage = \"api\"\nargs = [\"--port\", \"8080\"]\n")
            .unwrap();
        assert_eq!(p.image, RUST_IMAGE);
        assert!(p.setup.is_empty());
        assert_eq!(
            p.build.as_deref(),
            Some(
                format!("{CARGO_TREE_GUARD}\ncargo build --profile dev -p api --bin api").as_str()
            )
        );
        assert_eq!(
            p.run.as_deref(),
            Some("/cache/target/debug/api --port 8080")
        );
        assert_eq!(p.env["CARGO_TARGET_DIR"], "/cache/target");
    }

    #[test]
    fn cargo_client_cross_compiles_and_ships_the_exe() {
        let p = one(
            "[[target]]\nname = \"gui\"\nmodule = \"cargo\"\nrun_on = \"client\"\npackage = \"vibe-gui\"\n\
             triple = \"x86_64-pc-windows-gnu\"\nprofile = \"release\"\nartifacts = [\"assets/x.dll\"]\n",
        )
        .unwrap();
        assert_eq!(
            p.build.as_deref().unwrap().lines().last(),
            Some(
                "cargo build --profile release -p vibe-gui --bin vibe-gui --target x86_64-pc-windows-gnu"
            )
        );
        assert!(p.build.as_deref().unwrap().starts_with(CARGO_TREE_GUARD));
        assert!(p.setup[0].contains("mingw-w64"));
        assert_eq!(p.setup[1], "rustup target add x86_64-pc-windows-gnu");
        assert_eq!(
            p.artifacts,
            vec![
                "/cache/target/x86_64-pc-windows-gnu/release/vibe-gui.exe",
                "/work/assets/x.dll"
            ]
        );
        // Client targets build only.
        assert_eq!(
            p.command().unwrap().lines().last().unwrap(),
            p.build.as_deref().unwrap().lines().last().unwrap()
        );
    }

    #[test]
    fn dockerfile_replaces_image_and_setup() {
        let p = one(
            "[[target]]\nname = \"gui\"\nmodule = \"cargo\"\nrun_on = \"client\"\npackage = \"g\"\n\
             triple = \"x86_64-pc-windows-gnu\"\ndockerfile = \".vibe/win/Dockerfile\"\n",
        )
        .unwrap();
        assert_eq!(p.dockerfile.as_deref(), Some(".vibe/win/Dockerfile"));
        assert!(p.setup.is_empty(), "the Dockerfile brings the toolchain");
        assert!(
            one("[[target]]\nname = \"x\"\nrun = \"t\"\ndockerfile = \"D\"\nimage = \"i\"\n")
                .is_err()
        );
        assert!(one("[[target]]\nname = \"x\"\nrun = \"t\"\ndockerfile = \"../D\"\n").is_err());
        assert!(one("[[target]]\nname = \"x\"\nrun = \"t\"\ndockerfile = \"/D\"\n").is_err());
    }

    #[test]
    fn client_targets_need_artifacts_and_no_ports() {
        assert!(one("[[target]]\nname = \"c\"\nrun_on = \"client\"\nbuild = \"make\"\n").is_err());
        assert!(
            one("[[target]]\nname = \"c\"\nrun_on = \"client\"\nbuild = \"make\"\nartifacts = [\"a\"]\nports = [{port = 1}]\n")
                .is_err()
        );
    }

    #[test]
    fn artifacts_stay_inside_the_mounts() {
        assert_eq!(
            container_path("dist/app.exe").as_deref(),
            Some("/work/dist/app.exe")
        );
        assert_eq!(
            container_path("/cache/target/x").as_deref(),
            Some("/cache/target/x")
        );
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "/work/../etc",
            "/work",
            "/workx/a",
            "a\\b",
        ] {
            assert_eq!(container_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn unknown_keys_are_errors() {
        let e = one("[[target]]\nname = \"w\"\nbuidl = \"x\"\nrun = \"y\"\n").unwrap_err();
        assert!(e.message.contains("unknown key `buidl`"), "{e}");
        let e = one("[[target]]\nname = \"w\"\nmodule = \"cargo\"\npackage = \"p\"\nscene = 1\n")
            .unwrap_err();
        assert!(e.message.contains("unknown key `scene`"), "{e}");
    }

    #[test]
    fn host_targets_run_without_a_container() {
        let p =
            one("[[target]]\nname = \"h\"\nrun_on = \"host\"\nbuild = \"make\"\nrun = \"./app\"\n")
                .unwrap();
        assert_eq!(p.run_on, RunOn::Host);
        assert_eq!(p.image, "");
        assert_eq!(p.command().unwrap(), "set -e\nmake\n./app");
        for (key, text) in [
            ("image", "image = \"x\""),
            ("dockerfile", "dockerfile = \"D\""),
            ("setup", "setup = [\"x\"]"),
        ] {
            let e = one(&format!(
                "[[target]]\nname = \"h\"\nrun_on = \"host\"\nrun = \"x\"\n{text}\n"
            ))
            .unwrap_err();
            assert!(e.message.contains(&format!("`{key}` can't be used")), "{e}");
        }
        assert!(one("[[target]]\nname = \"h\"\nrun_on = \"host\"\n").is_err());
        assert!(
            one("[[target]]\nname = \"h\"\nrun_on = \"host\"\nrun = \"x\"\nports = [{port = 1}]\n")
                .is_err()
        );
        assert!(
            one("[[target]]\nname = \"h\"\nrun_on = \"host\"\nrun = \"x\"\nartifacts = [\"a\"]\n")
                .is_err()
        );
        let e = one(
            "[[target]]\nname = \"h\"\nmodule = \"cargo\"\nrun_on = \"host\"\npackage = \"p\"\n",
        )
        .unwrap_err();
        assert!(e.message.contains("builds in a container"), "{e}");
    }

    /// A plugin folder named `name` with `modules` as its `[[run_module]]`s.
    fn plugin(parent: &Path, name: &str, modules: &str) -> vibe_plugin::Plugin {
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            format!("schema = 1\nname = \"{name}\"\nversion = \"1\"\n{modules}"),
        )
        .unwrap();
        vibe_plugin::Plugin::load(&dir).unwrap()
    }

    const UNITY: &str = r#"
[[run_module]]
name = "unity-play"
describe = "Play in the Editor"
run_on = "host"
run = "unity -projectPath {worktree} -scene {target.scene} -log {plugin_dir}/log -t {target.name}"
defaults = { scene = "Main" }
suggest = "Play"

[[run_module]]
name = "unity-build"
describe = "Build the player"
image = "unityci/editor"
build = "build {target.platform} in {worktree} with {plugin_dir}/b.sh"
suggest = "Build"
"#;

    fn plan_in(m: &Modules, text: &str, shell: Shell) -> Result<RunPlan, PlanError> {
        let cx = PlanContext {
            worktree: Path::new("/home/me/my game"),
            host_shell: shell,
        };
        m.plan(&parse(text).unwrap().targets[0], &cx)
    }

    #[test]
    fn plugin_modules_expand_their_templates() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plugin(tmp.path(), "unity", UNITY);
        let m = Modules::with_plugins([&p]);
        assert_eq!(
            m.all().iter().map(|m| m.name()).collect::<Vec<_>>(),
            ["command", "cargo", "unity-play", "unity-build"]
        );
        let pd = p.dir.to_string_lossy().into_owned();

        // Host: real paths, quoted for the host shell; defaults fill in.
        let play = "[[target]]\nname = \"play\"\nmodule = \"unity-play\"\n";
        let plan = plan_in(&m, play, Shell::Posix).unwrap();
        assert_eq!(plan.run_on, RunOn::Host);
        assert_eq!(plan.image, "");
        assert_eq!(plan.plugin_dir, None);
        assert_eq!(
            plan.run.as_deref().unwrap(),
            format!(
                "unity -projectPath '/home/me/my game' -scene Main -log {}/log -t play",
                crate::quote(&pd)
            )
        );
        let plan = plan_in(
            &m,
            &format!("{play}scene = \"Levels/One Two\"\n"),
            Shell::Cmd,
        )
        .unwrap();
        assert!(
            plan.run
                .as_deref()
                .unwrap()
                .starts_with("unity -projectPath \"/home/me/my game\" -scene \"Levels/One Two\""),
            "{plan:?}"
        );

        // Container: the mounts' paths; the plugin folder is mounted.
        let build = "[[target]]\nname = \"b\"\nmodule = \"unity-build\"\nplatform = \"win64\"\n";
        let plan = plan_in(&m, build, Shell::Posix).unwrap();
        assert_eq!(plan.run_on, RunOn::Server);
        assert_eq!(plan.image, "unityci/editor");
        assert_eq!(
            plan.build.as_deref(),
            Some("build win64 in /work with /plugin/b.sh")
        );
        assert_eq!(plan.plugin_dir.as_deref(), Some(p.dir.as_path()));
    }

    const WEB: &str = r#"
[[run_module]]
name = "web"
describe = "Serve the web build"
run = "serve {worktree}"
ports = [{ port = 4000, label = "Game" }]
suggest = "web"
"#;

    #[test]
    fn plugin_module_ports_are_used_unless_the_target_lists_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plugin(tmp.path(), "bevy", WEB);
        let m = Modules::with_plugins([&p]);
        let web = "[[target]]\nname = \"w\"\nmodule = \"web\"\n";
        let game = PortSpec {
            port: 4000,
            path: "/".into(),
            label: Some("Game".into()),
        };
        assert_eq!(plan_in(&m, web, Shell::Posix).unwrap().ports, [game]);
        // The target's own replace them.
        let own = plan_in(
            &m,
            &format!("{web}ports = [{{ port = 8080, path = \"/admin\" }}]\n"),
            Shell::Posix,
        )
        .unwrap();
        assert_eq!(
            own.ports,
            [PortSpec {
                port: 8080,
                path: "/admin".into(),
                label: None,
            }]
        );
    }

    /// A suggested target leaves `ports` out, so `.vibe/run.toml` stays
    /// minimal, and still plans with the module's.
    #[test]
    fn a_suggested_target_plans_with_the_module_ports() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plugin(tmp.path(), "bevy", WEB);
        let m = Modules::with_plugins([&p]);
        let suggested = m.suggested();
        assert_eq!(suggested.len(), 1);
        assert!(suggested[0].ports.is_empty());
        let cx = PlanContext {
            worktree: Path::new("/home/me/game"),
            host_shell: Shell::Posix,
        };
        let want = [PortSpec {
            port: 4000,
            path: "/".into(),
            label: Some("Game".into()),
        }];
        assert_eq!(m.plan(&suggested[0], &cx).unwrap().ports, want);

        // Written to `.vibe/run.toml` and read back: no `ports` there.
        let text = crate::render(&suggested);
        assert!(!text.contains("ports ="), "{text}");
        let back = parse(&text).unwrap();
        assert_eq!(m.plan(&back.targets[0], &cx).unwrap().ports, want);
    }

    #[test]
    fn plugin_module_targets_are_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plugin(tmp.path(), "unity", UNITY);
        let m = Modules::with_plugins([&p]);
        let play = "[[target]]\nname = \"play\"\nmodule = \"unity-play\"\n";
        let msg = |extra: &str| {
            plan_in(&m, &format!("{play}{extra}\n"), Shell::Posix)
                .unwrap_err()
                .message
        };
        let e = msg("sceen = \"x\"");
        assert!(
            e.contains("unknown key `sceen`") && e.contains("`scene`"),
            "{e}"
        );
        assert!(msg("run = \"x\"").contains("brings its own"));
        assert!(msg("run_on = \"server\"").contains("runs on the host"));
        assert!(msg("image = \"x\"").contains("`image` can't be used"));
        assert!(msg("scene = [1]").contains("must be a string"));
        assert!(msg("package = \"x\"").contains("module = \"cargo\""));
        // A parameter without a value or default.
        let e = plan_in(
            &m,
            "[[target]]\nname = \"b\"\nmodule = \"unity-build\"\n",
            Shell::Posix,
        )
        .unwrap_err();
        assert!(e.message.contains("needs `platform`"), "{e}");
        // A value cmd.exe can't take.
        let e = plan_in(&m, &format!("{play}scene = 'say \"hi\"'\n"), Shell::Cmd).unwrap_err();
        assert!(e.message.contains("cmd.exe"), "{e}");
    }

    #[test]
    fn plugin_modules_pick_the_template_of_the_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plugin(
            tmp.path(),
            "editor",
            "[[run_module]]\nname = \"open\"\ndescribe = \"d\"\nrun_on = \"host\"\n\
             build = \"prepare {worktree}\"\n\
             run = { unix = \"sh {plugin_dir}/open.sh {target.scene}\", windows = \"open.cmd {target.scene}\" }\n\
             defaults = { scene = \"Main\" }\n\
             [[run_module]]\nname = \"win-only\"\ndescribe = \"d\"\nrun_on = \"host\"\n\
             run = { windows = \"x {target.only_win}\" }\n",
        );
        let m = Modules::with_plugins([&p]);
        let open = "[[target]]\nname = \"o\"\nmodule = \"open\"\n";
        let pd = crate::quote(&p.dir.to_string_lossy());
        let plan = plan_in(&m, open, Shell::Posix).unwrap();
        assert_eq!(plan.build.as_deref(), Some("prepare '/home/me/my game'"));
        assert_eq!(
            plan.run.as_deref(),
            Some(format!("sh {pd}/open.sh Main").as_str())
        );
        let plan = plan_in(&m, open, Shell::Cmd).unwrap();
        assert_eq!(plan.build.as_deref(), Some("prepare \"/home/me/my game\""));
        assert_eq!(plan.run.as_deref(), Some("open.cmd Main"));

        // Parameters of every shell's template are the module's keys.
        let wo = "[[target]]\nname = \"w\"\nmodule = \"win-only\"\nonly_win = \"1\"\n";
        assert_eq!(
            plan_in(&m, wo, Shell::Cmd).unwrap().run.as_deref(),
            Some("x 1")
        );
        let e = plan_in(&m, wo, Shell::Posix).unwrap_err();
        assert!(e.message.contains("has no command for sh"), "{e}");
    }

    #[test]
    fn bad_templates_and_built_in_keys_are_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plugin(
            tmp.path(),
            "bad",
            "[[run_module]]\nname = \"typo\"\ndescribe = \"d\"\nrun = \"x {workdir}\"\n\
             [[run_module]]\nname = \"img\"\ndescribe = \"d\"\nrun = \"x {target.image}\"\n",
        );
        let m = Modules::with_plugins([&p]);
        let e = plan_in(
            &m,
            "[[target]]\nname = \"t\"\nmodule = \"typo\"\n",
            Shell::Posix,
        )
        .unwrap_err();
        assert!(e.message.contains("unknown placeholder {workdir}"), "{e}");
        assert!(e.message.contains("plugin \"bad\""), "{e}");
        let e = plan_in(
            &m,
            "[[target]]\nname = \"t\"\nmodule = \"img\"\n",
            Shell::Posix,
        )
        .unwrap_err();
        assert!(e.message.contains("only `name`"), "{e}");
    }

    /// `examples/plugins/hello`: its modules are suggested and plan.
    #[test]
    fn the_example_plugin_runs() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/hello");
        let p = vibe_plugin::Plugin::load(&dir).unwrap();
        let m = Modules::with_plugins([&p]);
        let suggested = m.suggested();
        let names: Vec<_> = suggested.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["hello", "hello-host"]);
        let cx = PlanContext {
            worktree: Path::new("/home/me/proj"),
            host_shell: Shell::Posix,
        };
        let print = m.plan(&suggested[0], &cx).unwrap();
        assert_eq!(print.run.as_deref(), Some("cat /work/hello.txt"));
        assert_eq!(print.image, "alpine:3");
        let host = m.plan(&suggested[1], &cx).unwrap();
        assert_eq!(host.run_on, RunOn::Host);
        assert_eq!(
            host.run.as_deref(),
            Some("echo Hello from hello-host in /home/me/proj")
        );
    }

    /// `plugins/unity`: the parameters (and defaults) the Run view's
    /// "Ask the agent" prompt lists.
    #[test]
    fn the_unity_modules_list_their_parameters() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/unity");
        let p = vibe_plugin::Plugin::load(&dir).unwrap();
        let m = Modules::with_plugins([&p]);
        let params = |name: &str| {
            m.plugin_modules()
                .iter()
                .find(|d| d.spec.name == name)
                .unwrap()
                .params_with_defaults()
                .unwrap()
        };
        let s = |v: &str| Some(v.to_string());
        assert_eq!(params("unity-play"), [("scene".to_string(), s(""))]);
        assert_eq!(
            params("unity-build"),
            [
                ("build_target".to_string(), s("auto")),
                ("output".to_string(), s("auto"))
            ]
        );
        assert_eq!(params("unity-editor"), []);
    }

    /// `plugins/unity`: its suggested targets plan on both host shells.
    #[test]
    fn the_unity_plugin_runs() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/unity");
        let p = vibe_plugin::Plugin::load(&dir).unwrap();
        let m = Modules::with_plugins([&p]);
        let suggested = m.suggested();
        let names: Vec<_> = suggested.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            ["editor", "play", "build", "tests", "pipeline", "git-setup"]
        );
        let pd = p.dir.to_string_lossy().into_owned();
        let plan = |t: &Target, shell: Shell, wt: &str| {
            let cx = PlanContext {
                worktree: Path::new(wt),
                host_shell: shell,
            };
            let plan = m.plan(t, &cx).unwrap();
            assert_eq!(plan.run_on, RunOn::Host, "{}", t.name);
            plan.run.unwrap()
        };
        let by = |name: &str| suggested.iter().find(|t| t.name == name).unwrap();

        // sh (Linux, macOS): the helper script, quoted paths.
        let wt = "/home/me/My Game";
        assert_eq!(
            plan(by("editor"), Shell::Posix, wt),
            format!(
                "sh {}/scripts/unity.sh open '/home/me/My Game'",
                crate::quote(&pd)
            )
        );
        // The suggested `play` has no scene: the helper gets an empty one
        // (the scene already open).
        assert_eq!(
            plan(by("play"), Shell::Posix, wt),
            format!(
                "sh {}/scripts/unity.sh play '/home/me/My Game' ''",
                crate::quote(&pd)
            )
        );
        let scene = "[[target]]\nname = \"play-ai-sandbox\"\nmodule = \"unity-play\"\n\
                     scene = \"Assets/Scenes/AI Sandbox.unity\"\n";
        let scene = &parse(scene).unwrap().targets[0];
        assert_eq!(
            plan(scene, Shell::Posix, wt),
            format!(
                "sh {}/scripts/unity.sh play '/home/me/My Game' 'Assets/Scenes/AI Sandbox.unity'",
                crate::quote(&pd)
            )
        );
        assert_eq!(
            plan(by("pipeline"), Shell::Posix, wt),
            "unity pipeline install --project-path '/home/me/My Game'"
        );
        assert_eq!(
            plan(by("build"), Shell::Posix, wt),
            format!(
                "sh {}/scripts/unity.sh build '/home/me/My Game' auto auto",
                crate::quote(&pd)
            )
        );
        assert_eq!(
            plan(by("tests"), Shell::Posix, wt),
            "unity test '/home/me/My Game' --mode EditMode --output Logs/test-results.xml"
        );

        // cmd.exe (Windows): PowerShell runs the helper.
        let wt = r"C:\Users\Me\My Game";
        let open = plan(by("editor"), Shell::Cmd, wt);
        assert!(
            open.starts_with("powershell -NoProfile -ExecutionPolicy Bypass -File ")
                && open.ends_with(r#"\scripts\unity.ps1 open "C:\Users\Me\My Game""#),
            "{open}"
        );
        let build = "[[target]]\nname = \"win\"\nmodule = \"unity-build\"\n\
                     build_target = \"StandaloneWindows64\"\noutput = \"Builds/Win/My Game.exe\"\n";
        let t = &parse(build).unwrap().targets[0];
        assert!(
            plan(t, Shell::Cmd, wt).ends_with(
                r#"unity.ps1 build "C:\Users\Me\My Game" StandaloneWindows64 "Builds/Win/My Game.exe""#
            ),
            "{}",
            plan(t, Shell::Cmd, wt)
        );
        let tests = "[[target]]\nname = \"pm\"\nmodule = \"unity-test\"\nmode = \"PlayMode\"\n";
        let t = &parse(tests).unwrap().targets[0];
        assert_eq!(
            plan(t, Shell::Cmd, wt),
            r#"unity test "C:\Users\Me\My Game" --mode PlayMode --output Logs/test-results.xml"#
        );
        let play = plan(by("play"), Shell::Cmd, wt);
        assert!(
            play.starts_with("powershell -NoProfile -ExecutionPolicy Bypass -File ")
                && play.ends_with(r#"\scripts\unity.ps1 play "C:\Users\Me\My Game" """#),
            "{play}"
        );
        let play = plan(scene, Shell::Cmd, wt);
        assert!(
            play.ends_with(
                r#"\scripts\unity.ps1 play "C:\Users\Me\My Game" "Assets/Scenes/AI Sandbox.unity""#
            ),
            "{play}"
        );
        for name in ["pipeline", "git-setup"] {
            plan(by(name), Shell::Cmd, wt);
        }

        // The `unity-project` skill's run.toml example is valid: Claude
        // copies it.
        // (A Windows checkout may have CRLF line endings.)
        let skill = std::fs::read_to_string(dir.join("claude/skills/unity-project/SKILL.md"))
            .unwrap()
            .replace("\r\n", "\n");
        let section = &skill[skill.find("## Run targets").unwrap()..];
        let start = section.find("```toml\n").unwrap() + "```toml\n".len();
        let example = &section[start..start + section[start..].find("```").unwrap()];
        let targets = parse(example).unwrap().targets;
        assert!(targets.len() >= 6, "{example}");
        for t in &targets {
            plan(t, Shell::Posix, "/home/me/My Game");
            plan(t, Shell::Cmd, wt);
        }
    }

    #[test]
    fn the_registry_follows_the_worktree_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        plugin(&plugins, "unity", UNITY);
        // A second plugin re-defining a module (and a built-in): first wins.
        plugin(
            &plugins,
            "other",
            "[[run_module]]\nname = \"unity-play\"\ndescribe = \"d\"\nrun = \"x\"\n\
             [[run_module]]\nname = \"command\"\ndescribe = \"d\"\nrun = \"x\"\n",
        );
        let set = vibe_plugin::PluginSet::scan(&plugins);
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(wt.join(".vibe")).unwrap();

        // Nothing enabled: built-ins only.
        let m = Modules::for_worktree(&set, &wt).unwrap();
        assert!(m.get("unity-play").is_none());
        let e = m
            .plan(
                &parse("[[target]]\nname = \"p\"\nmodule = \"unity-play\"\n")
                    .unwrap()
                    .targets[0],
                &PlanContext::new(&wt),
            )
            .unwrap_err();
        assert!(e.message.contains("unknown module \"unity-play\""), "{e}");

        std::fs::write(
            wt.join(".vibe/plugins.toml"),
            "enabled = [\"unity\", \"other\", \"gone\"]\n",
        )
        .unwrap();
        let m = Modules::for_worktree(&set, &wt).unwrap();
        assert_eq!(
            m.get("unity-play").unwrap().describe(),
            "Play in the Editor"
        );
        assert_eq!(m.get("command").unwrap().describe(), Command.describe());
        assert_eq!(m.shadowed.len(), 2, "{:?}", m.shadowed);
        assert_eq!(m.missing, ["gone"]);
        let e = m
            .plan(
                &parse("[[target]]\nname = \"p\"\nmodule = \"nope\"\nrun = \"x\"\n")
                    .unwrap()
                    .targets[0],
                &PlanContext::new(&wt),
            )
            .unwrap_err();
        assert!(
            e.message.starts_with("plugin gone not installed here")
                && e.message.contains("unity-play"),
            "{e}"
        );

        // Suggestions, planned as they are.
        let suggested = crate::detect::detect_with(&wt, &m);
        let names: Vec<_> = suggested.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Play", "Build"]);
        assert_eq!(m.run_on(&suggested[0]), RunOn::Host);
        assert!(m.plan(&suggested[0], &PlanContext::new(&wt)).is_ok());
        // Build needs `platform`, which it has no default for.
        assert!(m.plan(&suggested[1], &PlanContext::new(&wt)).is_err());
    }
}
