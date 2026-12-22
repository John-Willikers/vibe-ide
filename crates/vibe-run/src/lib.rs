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
//!
//! When a repo has no profile, [`detect`] suggests targets from the files
//! it has.
//!
//! This crate is pure (no processes, no daemon state), so plans and
//! scripts are unit-tested here and the daemon only executes them.

pub mod detect;
pub mod docker;
pub mod modules;
pub mod profile;
mod shell;

pub use modules::{PlanError, RunPlan, plan};
pub use profile::{PortSpec, Profile, ProfileError, RunOn, Target, load, parse};
pub use shell::quote;

/// Where a repo keeps its run profile, relative to the worktree root.
pub const PROFILE_PATH: &str = ".vibe/run.toml";

/// Where the session's worktree is mounted in the container.
pub const WORK_DIR: &str = "/work";
/// The worktree is mounted a second time at `<SESSION_WORK_ROOT>/<session
/// id>`, and commands run from there (see [`session_work_dir`]).
pub const SESSION_WORK_ROOT: &str = "/s";

/// Where a session's commands run: its worktree under a path of its own.
///
/// Every session of a project shares the cache's cargo target dir, and
/// cargo decides a local crate is fresh by its *path* and file mtimes. Had
/// every session built from `/work`, a session whose files are older than
/// another session's last build would reuse that session's artifacts
/// (stale code, baffling compile errors). A per-session path gives each
/// session's workspace crates their own artifacts, while registry
/// dependencies stay shared.
pub fn session_work_dir(session_id: &str) -> String {
    format!("{SESSION_WORK_ROOT}/{session_id}")
}
/// Where the project's run cache (cargo home, target dir...) is mounted.
pub const CACHE_DIR: &str = "/cache";
