//! Run code: what the ▶ Run button of a session builds and runs.
//!
//! A repo describes its runnable things in [`PROFILE_PATH`]
//! (`.vibe/run.toml`), a list of [`Target`]s. Each target names a
//! [`module`](modules) that turns it into a [`RunPlan`]: the image, the
//! build and run commands, the ports to publish and, for targets that run
//! on the user's machine, the artifacts to ship there. [`docker`] then
//! turns a plan into the shell script the daemon runs in a PTY: build a
//! cached image when the plan has setup steps, and `docker run` the
//! commands in a throwaway container with the session's worktree mounted.
//! Host targets (`run_on = "host"`) skip the container: [`host`] runs their
//! commands straight on the daemon's machine.
//!
//! Plugins enabled for a worktree add modules ([`modules::Modules`],
//! [`modules::DeclarativeModule`]): `build`/`run` command [`template`]s.
//!
//! When a repo has no profile, [`detect`] suggests targets from the files
//! it has (and from its plugins' modules).
//!
//! This crate is pure (no processes, no daemon state), so plans and
//! launches are unit-tested here and the daemon only executes them.

pub mod detect;
pub mod docker;
pub mod host;
pub mod modules;
pub mod profile;
mod shell;
pub mod template;

pub use modules::{Modules, PlanContext, PlanError, RunPlan, plan};
pub use profile::{PortSpec, Profile, ProfileError, RunOn, Target, load, parse, render};
pub use shell::{Shell, quote};

/// Where a repo keeps its run profile, relative to the worktree root.
pub const PROFILE_PATH: &str = ".vibe/run.toml";
/// Where a plugin module's folder is mounted (read-only) in the container.
pub const PLUGIN_DIR: &str = "/plugin";

/// Where the session's worktree is mounted in the container.
pub const WORK_DIR: &str = "/work";
/// The worktree is mounted a second time at `<SESSION_WORK_ROOT>/<session
/// id>`, and commands run from there (see [`session_work_dir`]).
pub const SESSION_WORK_ROOT: &str = "/s";

/// Where a session's commands run: its worktree under a path of its own.
///
/// Every session of a project shares the cache's cargo target dir. Newer
/// cargo names workspace crates' artifacts by their path relative to the
/// workspace, so this path alone no longer keeps sessions' crates apart;
/// it identifies the tree that built last for
/// [`crate::modules::CARGO_TREE_GUARD`], which makes cargo rebuild them
/// when another session built in between.
pub fn session_work_dir(session_id: &str) -> String {
    format!("{SESSION_WORK_ROOT}/{session_id}")
}
/// Where the project's run cache (cargo home, target dir...) is mounted.
pub const CACHE_DIR: &str = "/cache";
