//! `vibed`: the headless Vibe IDE daemon.
//!
//! The daemon owns projects (folders under the projects root, `~/vibed` by
//! default) and sessions (a git worktree plus an agent CLI in a PTY), and
//! serves them to clients over a unix socket ([`socket_path`]: normally
//! `<state_dir>/vibed.sock`; a per-user named pipe on Windows) using the
//! [`vibe_proto`] framing. Remote clients reach the same socket through
//! `ssh host vibed attach` ([`bridge`]).
//!
//! The binary is a thin CLI over [`Server`] and [`bridge::run`]; tests run
//! the server in-process.
//!
//! Platforms: Linux, macOS and Windows (named pipes, ConPTY, Job Objects;
//! see `vibe-ipc`, `vibe_core::pty` and [`lock`]).

mod actions;
mod agents;
pub mod bridge;
mod claude_marketplaces;
mod claude_plugins;
mod claude_profile;
mod conn;
mod dictation;
mod diff;
mod epic;
mod feedback;
pub mod feedback_mcp;
pub mod feedback_store;
pub mod files;
mod hooks;
mod import_github;
mod issues;
mod limits;
pub mod lock;
mod mcp;
mod memory;
pub mod merge;
mod notify;
pub mod permission_mcp;
mod permissions;
pub mod plan_mcp;
mod plan_prompts;
mod plans;
mod platform;
mod plugins;
mod pull_requests;
pub mod run_launch;
mod runs;
mod schedule_draft;
pub mod schedule_issues_mcp;
mod schedule_jobs;
pub mod schedules;
pub mod server;
pub mod session_mcp;
mod session_plan;
mod setup;
// Wired into the project list in the protocol step.
#[allow(dead_code)]
mod storage;
#[cfg(not(windows))]
mod shells;
mod sysstats;
mod tool_summaries;
pub mod transcripts;
pub mod updates;
mod usage;

pub use conn::PRE_AUTH_MAX_FRAME;
pub use hooks::{MAX_RECORD as MAX_HOOK_RECORD, TITLE_TIMEOUT, WAKE_WAIT};
pub use lock::{DaemonLock, LOCK_FILE, LockError, Stopped};
pub use server::{HOOK_SUBCOMMAND, Server};
/// The password-off setup script, for its tests.
#[doc(hidden)]
pub use setup::DISABLE_PASSWORD_LOGIN;
/// `vibed --version` prints `vibed <VERSION> (protocol <N>)`; the GUI's
/// remote bootstrap parses it to decide whether to upgrade the server.
/// A CI build carries its build number and commit as SemVer build
/// metadata (`0.1.0+build.57.a1b2c3d (protocol 13)`): GUIs from before
/// build numbers still read the version and protocol from that line.
pub fn version_line() -> String {
    format!(
        "{} (protocol {})",
        vibe_build_info().semver(),
        vibe_proto::PROTOCOL_VERSION
    )
}

/// This daemon's build: version, CI build number, commit.
pub fn vibe_build_info() -> vibe_proto::BuildInfo {
    vibe_proto::build_info!()
}

/// How long `vibed stop` waits for the daemon to exit.
pub const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub use vibe_core::socket::{MAX_SOCKET_PATH, SOCKET_FILE, prepare_socket_path, socket_path};
