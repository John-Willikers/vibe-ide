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
}
