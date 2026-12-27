//! `.vibe/run.toml`: the targets a repo can run.
//!
//! ```toml
//! [[target]]
//! name = "web"
//! image = "node:22"
//! build = "npm ci"
//! run = "npm run dev -- --host 0.0.0.0"
//! ports = [{ port = 5173, label = "App" }]
//!
//! [[target]]
//! name = "gui-windows"
//! module = "cargo"
//! run_on = "client"
//! package = "vibe-gui"
//! triple = "x86_64-pc-windows-gnu"
//! ```
//!
//! Unknown keys are errors, so a typo doesn't silently do nothing. Keys
//! the built-in fields don't know are kept in [`Target::extra`]: a plugin
//! module takes them as its parameters (`{target.<key>}`), and every
//! module refuses the ones it doesn't use when the target is planned.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;

use crate::PROFILE_PATH;

/// Where a target's program runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunOn {
    /// In the session's container on the server; ports come back to the
    /// user's machine.
    #[default]
    Server,
    /// Built on the server, shipped to the user's machine and run there.
    Client,
    /// Straight on the daemon's machine, in the session's worktree, with
    /// no container: GUI tools (the Unity Editor...) that must run where
    /// the user sees them. Only offered when the daemon runs locally.
    Host,
}

impl From<vibe_plugin::RunOn> for RunOn {
    fn from(r: vibe_plugin::RunOn) -> Self {
        match r {
            vibe_plugin::RunOn::Server => RunOn::Server,
            vibe_plugin::RunOn::Client => RunOn::Client,
            vibe_plugin::RunOn::Host => RunOn::Host,
        }
    }
}

/// A port the program listens on inside the container.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortSpec {
    pub port: u16,
    /// What **Open** shows, e.g. `/admin`.
    #[serde(default = "root_path")]
    pub path: String,
    pub label: Option<String>,
}

impl From<vibe_plugin::PortSpec> for PortSpec {
    fn from(p: vibe_plugin::PortSpec) -> Self {
        Self {
            port: p.port,
            path: p.path,
            label: p.label,
        }
    }
}

fn root_path() -> String {
    "/".into()
}

/// One `[[target]]`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Target {
    pub name: String,
    /// The runner module (`command` when unset).
    pub module: Option<String>,
    /// Where it runs; unset means the module's choice (`server` for the
    /// built-in modules).
    pub run_on: Option<RunOn>,
    /// The container image (the module's default when unset).
    pub image: Option<String>,
    /// A Dockerfile in the repo (worktree-relative) to build the image from
    /// instead of `image` + `setup`; its directory is the build context.
    /// Rebuilt on every run (Docker's layer cache makes that quick).
    pub dockerfile: Option<String>,
    /// Commands baked (as root) into a cached image on top of `image`.
    #[serde(default)]
    pub setup: Vec<String>,
    /// Shell command run first, in the worktree.
    pub build: Option<String>,
    /// Shell command that runs the program (server targets).
    pub run: Option<String>,
    #[serde(default)]
    pub ports: Vec<PortSpec>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Files shipped to the client (`run_on = "client"`): paths relative to
    /// the worktree, or under `/work` or `/cache`. The first is launched.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Arguments for the launched program (client targets).
    #[serde(default)]
    pub args: Vec<String>,

    // `cargo` module.
    pub package: Option<String>,
    pub bin: Option<String>,
    /// Target triple, e.g. `x86_64-pc-windows-gnu`.
    pub triple: Option<String>,
    /// Cargo profile (`dev` when unset).
    pub profile: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,

    /// Every other key: parameters of a plugin module (`{target.<key>}`
    /// in its templates). Planning refuses the ones the module doesn't
    /// use, so typos still fail.
    #[serde(flatten)]
    pub extra: BTreeMap<String, toml::Value>,
}

/// The keys [`Target`] has fields for (so not plugin parameters).
pub const TARGET_KEYS: &[&str] = &[
    "name",
    "module",
    "run_on",
    "image",
    "dockerfile",
    "setup",
    "build",
    "run",
    "ports",
    "env",
    "artifacts",
    "args",
    "package",
    "bin",
    "triple",
    "profile",
    "features",
];

impl Target {
    pub fn module_name(&self) -> &str {
        self.module.as_deref().unwrap_or("command")
    }
}

/// A parsed `.vibe/run.toml`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profile {
    pub targets: Vec<Target>,
}

impl Profile {
    pub fn target(&self, name: &str) -> Option<&Target> {
        self.targets.iter().find(|t| t.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProfileError {
    #[error("{PROFILE_PATH}: {0}")]
    Syntax(String),
    #[error("{PROFILE_PATH}: {0}")]
    Invalid(String),
    #[error("{PROFILE_PATH}: {0}")]
    Io(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    target: Vec<Target>,
}

/// Parse and check a profile's text.
pub fn parse(text: &str) -> Result<Profile, ProfileError> {
    let file: File = toml::from_str(text).map_err(|e| ProfileError::Syntax(e.to_string()))?;
    let mut seen = BTreeSet::new();
    for t in &file.target {
        let name = t.name.trim();
        if name.is_empty() {
            return Err(ProfileError::Invalid("a target has an empty name".into()));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(ProfileError::Invalid(format!(
                "target name {name:?} may only use letters, digits, '-', '_' and '.'"
            )));
        }
        if !seen.insert(name) {
            return Err(ProfileError::Invalid(format!(
                "two targets are named {name:?}"
            )));
        }
        let mut ports = BTreeSet::new();
        for p in &t.ports {
            if p.port == 0 || !ports.insert(p.port) {
                return Err(ProfileError::Invalid(format!(
                    "target {name:?}: port {} is zero or listed twice",
                    p.port
                )));
            }
            if !p.path.starts_with('/') {
                return Err(ProfileError::Invalid(format!(
                    "target {name:?}: port path {:?} must start with '/'",
                    p.path
                )));
            }
        }
        for k in t.env.keys() {
            let ok = !k.is_empty()
                && !k.starts_with(|c: char| c.is_ascii_digit())
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !ok {
                return Err(ProfileError::Invalid(format!(
                    "target {name:?}: bad env name {k:?}"
                )));
            }
        }
    }
    Ok(Profile {
        targets: file.target,
    })
}

/// Read `worktree/.vibe/run.toml`; `Ok(None)` when there is none.
pub fn load(worktree: &Path) -> Result<Option<Profile>, ProfileError> {
    match std::fs::read_to_string(worktree.join(PROFILE_PATH)) {
        Ok(text) => parse(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ProfileError::Io(e.to_string())),
    }
}

/// The header [`render`] puts above the targets.
pub const RENDER_HEADER: &str = "\
# What Vibe IDE's Run button can build and run in this repo: one
# [[target]] table per target. Keys: name, module (\"command\", \"cargo\", or a
# plugin's module), run_on (\"server\", \"client\" or \"host\"), image, setup,
# build, run, ports, env, artifacts, args; the cargo module takes package,
# bin, triple, profile and features; a plugin module takes its own
# parameters (see docs/plugins.md, \"[[run_module]]\").
#
# Add a target by copying a table and giving it a new name, e.g. one per
# scene for a Unity project:
#
#   [[target]]
#   name = \"play-menu\"
#   module = \"unity-play\"
#   scene = \"Assets/Scenes/Menu.unity\"
#
# Commit this file with the project.
";

/// `.vibe/run.toml` text for `targets`: [`RENDER_HEADER`], then one
/// `[[target]]` table each, with only the keys that are set (plugin
/// parameters from [`Target::extra`] last). [`parse`] gives the targets
/// back.
pub fn render(targets: &[Target]) -> String {
    let mut out = String::from(RENDER_HEADER);
    for t in targets {
        out.push_str("\n[[target]]\n");
        let mut lines: Vec<(String, String)> = Vec::new();
        let mut kv = |key: &str, v: String| lines.push((render_key(key), v));
        let value = |v: &str| toml::Value::String(v.to_string());
        let s = |v: &str| inline(&value(v));
        let strings =
            |v: &[String]| inline(&toml::Value::Array(v.iter().map(|x| value(x)).collect()));
        kv("name", s(&t.name));
        if let Some(m) = &t.module {
            kv("module", s(m));
        }
        if let Some(r) = t.run_on {
            kv(
                "run_on",
                s(match r {
                    RunOn::Server => "server",
                    RunOn::Client => "client",
                    RunOn::Host => "host",
                }),
            );
        }
        for (key, v) in [("image", &t.image), ("dockerfile", &t.dockerfile)] {
            if let Some(v) = v {
                kv(key, s(v));
            }
        }
        if !t.setup.is_empty() {
            kv("setup", strings(&t.setup));
        }
        for (key, v) in [("build", &t.build), ("run", &t.run)] {
            if let Some(v) = v {
                kv(key, s(v));
            }
        }
        if !t.ports.is_empty() {
            // By hand, to keep `port` first.
            let ports: Vec<String> = t
                .ports
                .iter()
                .map(|p| {
                    let mut kvs = vec![format!("port = {}", p.port)];
                    if p.path != "/" {
                        kvs.push(format!("path = {}", s(&p.path)));
                    }
                    if let Some(l) = &p.label {
                        kvs.push(format!("label = {}", s(l)));
                    }
                    format!("{{ {} }}", kvs.join(", "))
                })
                .collect();
            kv("ports", format!("[{}]", ports.join(", ")));
        }
        if !t.env.is_empty() {
            let env = t.env.iter().map(|(k, v)| (k.clone(), value(v))).collect();
            kv("env", inline(&toml::Value::Table(env)));
        }
        if !t.artifacts.is_empty() {
            kv("artifacts", strings(&t.artifacts));
        }
        if !t.args.is_empty() {
            kv("args", strings(&t.args));
        }
        for (key, v) in [
            ("package", &t.package),
            ("bin", &t.bin),
            ("triple", &t.triple),
            ("profile", &t.profile),
        ] {
            if let Some(v) = v {
                kv(key, s(v));
            }
        }
        if !t.features.is_empty() {
            kv("features", strings(&t.features));
        }
        for (key, v) in &t.extra {
            kv(key, inline(v));
        }
        for (k, v) in lines {
            out.push_str(&format!("{k} = {v}\n"));
        }
    }
    out
}

/// Write `worktree/.vibe/run.toml` with [`render`]`(targets)`, only when
/// there is none: an existing file is never touched (the error is then
/// `AlreadyExists`).
pub fn create(worktree: &Path, targets: &[Target]) -> std::io::Result<()> {
    use std::io::Write;
    let path = worktree.join(PROFILE_PATH);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    f.write_all(render(targets).as_bytes())
}

/// A bare key when it can be one, else a quoted one.
fn render_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if bare {
        key.to_string()
    } else {
        toml::Value::String(key.to_string()).to_string()
    }
}

/// A value on one line: inline tables, keys quoted when they must be.
fn inline(v: &toml::Value) -> String {
    match v {
        toml::Value::Array(items) => {
            let items: Vec<String> = items.iter().map(inline).collect();
            format!("[{}]", items.join(", "))
        }
        toml::Value::Table(t) if t.is_empty() => "{}".into(),
        toml::Value::Table(t) => {
            let items: Vec<String> = t
                .iter()
                .map(|(k, v)| format!("{} = {}", render_key(k), inline(v)))
                .collect();
            format!("{{ {} }}", items.join(", "))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_example() {
        let p = parse(
            r#"
            [[target]]
            name = "web"
            image = "node:22"
            build = "npm ci"
            run = "npm run dev -- --host 0.0.0.0"
            ports = [{ port = 5173, label = "App" }]
            env = { NODE_ENV = "development" }

            [[target]]
            name = "gui-windows"
            module = "cargo"
            run_on = "client"
            package = "vibe-gui"
            triple = "x86_64-pc-windows-gnu"
            "#,
        )
        .unwrap();
        assert_eq!(p.targets.len(), 2);
        let web = p.target("web").unwrap();
        assert_eq!(web.module_name(), "command");
        assert_eq!(web.run_on, None);
        assert_eq!(web.ports[0].path, "/");
        assert_eq!(web.env["NODE_ENV"], "development");
        assert!(web.extra.is_empty());
        let gui = p.target("gui-windows").unwrap();
        assert_eq!(gui.run_on, Some(RunOn::Client));
        assert_eq!(gui.triple.as_deref(), Some("x86_64-pc-windows-gnu"));
    }

    #[test]
    fn empty_file_has_no_targets() {
        assert_eq!(parse("").unwrap(), Profile::default());
    }

    /// Keys without a field are kept for the module, which refuses the
    /// ones it doesn't use (see `modules::tests::unknown_keys_are_errors`).
    #[test]
    fn other_keys_are_kept_for_the_module() {
        let p = parse("[[target]]\nname = \"a\"\nbuidl = \"x\"\nscene = 3\n").unwrap();
        let t = &p.targets[0];
        assert_eq!(t.extra["buidl"].as_str(), Some("x"));
        assert_eq!(t.extra["scene"].as_integer(), Some(3));
        // Known keys with the wrong type are still syntax errors.
        let e = parse("[[target]]\nname = \"a\"\nports = 3\n").unwrap_err();
        assert!(matches!(e, ProfileError::Syntax(_)), "{e:?}");
    }

    #[test]
    fn host_is_a_place() {
        let p = parse("[[target]]\nname = \"a\"\nrun_on = \"host\"\nrun = \"x\"\n").unwrap();
        assert_eq!(p.targets[0].run_on, Some(RunOn::Host));
    }

    #[test]
    fn rejects_bad_targets() {
        for (text, why) in [
            ("[[target]]\nname = \"\"\n", "empty name"),
            ("[[target]]\nname = \"a b\"\n", "space in name"),
            (
                "[[target]]\nname = \"a\"\n[[target]]\nname = \"a\"\n",
                "duplicate",
            ),
            (
                "[[target]]\nname = \"a\"\nports = [{port = 1}, {port = 1}]\n",
                "dup port",
            ),
            (
                "[[target]]\nname = \"a\"\nports = [{port = 1, path = \"x\"}]\n",
                "relative path",
            ),
            (
                "[[target]]\nname = \"a\"\nenv = { \"1X\" = \"y\" }\n",
                "env name",
            ),
            ("[[target]]\nname = \"a\"\nrun_on = \"moon\"\n", "run_on"),
        ] {
            assert!(parse(text).is_err(), "{why}");
        }
    }

    #[test]
    fn create_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let t = vec![Target {
            name: "x".into(),
            run: Some("true".into()),
            ..Target::default()
        }];
        create(dir.path(), &t).unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap().targets, t);
        std::fs::write(dir.path().join(PROFILE_PATH), "# mine\n").unwrap();
        let e = create(dir.path(), &t).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(PROFILE_PATH)).unwrap(),
            "# mine\n"
        );
    }

    #[test]
    fn load_reads_the_worktree_profile() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
        std::fs::create_dir_all(dir.path().join(".vibe")).unwrap();
        std::fs::write(
            dir.path().join(PROFILE_PATH),
            "[[target]]\nname = \"x\"\nrun = \"true\"\n",
        )
        .unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap().targets[0].name, "x");
    }

    fn round_trips(targets: Vec<Target>) -> String {
        let text = render(&targets);
        assert_eq!(parse(&text).unwrap().targets, targets, "{text}");
        text
    }

    #[test]
    fn render_round_trips_plain_targets() {
        let text = round_trips(vec![Target {
            name: "web".into(),
            image: Some("node:22".into()),
            setup: vec!["apt-get install -y \"jq\"".into()],
            build: Some("npm ci".into()),
            run: Some("npm run dev -- --host 0.0.0.0".into()),
            ports: vec![
                PortSpec {
                    port: 5173,
                    path: "/".into(),
                    label: Some("App".into()),
                },
                PortSpec {
                    port: 8080,
                    path: "/admin".into(),
                    label: None,
                },
            ],
            env: [("NODE_ENV".to_string(), "development".to_string())].into(),
            ..Target::default()
        }]);
        assert!(text.starts_with(RENDER_HEADER));
        assert!(text.contains("docs/plugins.md"));
        assert!(
            text.contains("\n[[target]]\nname = \"web\"\nimage = \"node:22\"\n"),
            "{text}"
        );
        // Only what is set.
        let body = &text[RENDER_HEADER.len()..];
        assert!(!body.contains("module"), "{body}");
        assert!(!body.contains("artifacts"), "{body}");
        assert!(!body.contains("path = \"/\""), "{body}");
        assert!(
            body.contains(
                "ports = [{ port = 5173, label = \"App\" }, { port = 8080, path = \"/admin\" }]"
            ),
            "{body}"
        );
        // Nothing at all is still a file that parses.
        round_trips(Vec::new());
    }

    #[test]
    fn render_round_trips_cargo_and_client_targets() {
        round_trips(vec![
            Target {
                name: "api".into(),
                module: Some("cargo".into()),
                package: Some("api".into()),
                ..Target::default()
            },
            Target {
                name: "gui-windows".into(),
                module: Some("cargo".into()),
                run_on: Some(RunOn::Client),
                package: Some("vibe-gui".into()),
                bin: Some("vibe".into()),
                triple: Some("x86_64-pc-windows-gnu".into()),
                profile: Some("release".into()),
                features: vec!["a".into(), "b".into()],
                artifacts: vec!["target/x/vibe.exe".into()],
                args: vec!["--flag".into(), "two words".into()],
                dockerfile: Some("docker/Dockerfile".into()),
                ..Target::default()
            },
        ]);
    }

    #[test]
    fn render_round_trips_plugin_module_parameters() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "scene".to_string(),
            toml::Value::String("Assets/Scenes/Main.unity".into()),
        );
        extra.insert("count".to_string(), toml::Value::Integer(3));
        extra.insert("fast".to_string(), toml::Value::Boolean(true));
        extra.insert(
            "levels".to_string(),
            toml::Value::Array(vec![toml::Value::String("a".into())]),
        );
        let mut opts = toml::Table::new();
        opts.insert("odd key".into(), toml::Value::String("x".into()));
        extra.insert("opts".to_string(), toml::Value::Table(opts));
        let text = round_trips(vec![
            Target {
                name: "editor".into(),
                module: Some("unity-editor".into()),
                ..Target::default()
            },
            Target {
                name: "play-main".into(),
                module: Some("unity-play".into()),
                run_on: Some(RunOn::Host),
                extra,
                ..Target::default()
            },
        ]);
        assert!(
            text.contains("scene = \"Assets/Scenes/Main.unity\"\n"),
            "{text}"
        );
    }
}
