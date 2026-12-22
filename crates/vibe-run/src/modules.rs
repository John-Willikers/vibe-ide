//! Runner modules: each kind of project knows how to build and run itself.
//!
//! A [`Module`] turns a [`Target`] into a [`RunPlan`]: plain data the
//! [`docker`](crate::docker) sandbox executes. New kinds of projects
//! (compose stacks, node, headless GUIs, emulators...) are new modules
//! registered in [`MODULES`]; nothing else changes.

use std::collections::BTreeMap;

use crate::profile::{PortSpec, RunOn, Target};
use crate::{CACHE_DIR, WORK_DIR};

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
}

impl RunPlan {
    /// The container's shell command: the build, then (server targets)
    /// the program. Not `exec`ed: `run` may be a compound command
    /// (`a && b`); the container's `--init` forwards signals either way.
    /// `None` when there is nothing to do.
    pub fn command(&self) -> Option<String> {
        let mut parts = vec!["set -e".to_string()];
        if let Some(b) = &self.build {
            parts.push(b.clone());
        }
        if self.run_on == RunOn::Server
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

pub trait Module: Sync {
    fn name(&self) -> &'static str;
    /// One line for the UI.
    fn describe(&self) -> &'static str;
    fn plan(&self, t: &Target) -> Result<RunPlan, PlanError>;
}

/// Every module, by name.
pub static MODULES: &[&dyn Module] = &[&Command, &Cargo];

pub fn module(name: &str) -> Option<&'static dyn Module> {
    MODULES.iter().copied().find(|m| m.name() == name)
}

/// Plan `t` with its module, and check the result makes sense.
pub fn plan(t: &Target) -> Result<RunPlan, PlanError> {
    let name = t.module_name();
    let m = module(name).ok_or_else(|| {
        let known: Vec<_> = MODULES.iter().map(|m| m.name()).collect();
        err(
            t,
            format!("unknown module {name:?} (known: {})", known.join(", ")),
        )
    })?;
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
    let mut p = m.plan(t)?;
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
    }
    Ok(p)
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

fn base_plan(t: &Target, default_image: &str) -> RunPlan {
    RunPlan {
        target: t.name.clone(),
        module: t.module_name().to_string(),
        run_on: t.run_on,
        image: t.image.clone().unwrap_or_else(|| default_image.to_string()),
        dockerfile: t.dockerfile.clone(),
        setup: t.setup.clone(),
        build: t.build.clone(),
        run: t.run.clone(),
        ports: t.ports.clone(),
        env: t.env.clone(),
        artifacts: t.artifacts.clone(),
        args: t.args.clone(),
    }
}

/// Any shell commands: the escape hatch.
pub struct Command;

impl Module for Command {
    fn name(&self) -> &'static str {
        "command"
    }
    fn describe(&self) -> &'static str {
        "Shell commands in a container"
    }
    fn plan(&self, t: &Target) -> Result<RunPlan, PlanError> {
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
        Ok(base_plan(t, DEFAULT_IMAGE))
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
    fn name(&self) -> &'static str {
        "cargo"
    }
    fn describe(&self) -> &'static str {
        "Rust: cargo build, run on the server or ship to your machine"
    }
    fn plan(&self, t: &Target) -> Result<RunPlan, PlanError> {
        let mut p = base_plan(t, RUST_IMAGE);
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
        match t.run_on {
            RunOn::Server => {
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
}
