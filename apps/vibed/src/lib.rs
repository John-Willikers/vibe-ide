//! `vibed`: the headless Vibe IDE daemon.
//!
//! The daemon owns projects (folders under the projects root, `~/vibed` by
//! default) and sessions (a git worktree plus an agent CLI in a PTY), and
//! serves them to clients over a unix socket ([`socket_path`]: normally
//! `<state_dir>/vibed.sock`) using the
//! [`vibe_proto`] framing. Remote clients reach the same socket through
//! `ssh host vibed attach` ([`bridge`]).
//!
//! The binary is a thin CLI over [`Server`] and [`bridge::run`]; tests run
//! the server in-process.
//!
//! Platforms: Linux and macOS. The library is empty elsewhere and the
//! binary only prints that the platform is unsupported.
#![cfg(unix)]

mod agents;
pub mod bridge;
mod conn;
mod diff;
pub mod files;
mod hooks;
pub mod lock;
pub mod merge;
pub mod server;

pub use conn::PRE_AUTH_MAX_FRAME;
pub use hooks::{MAX_RECORD as MAX_HOOK_RECORD, TITLE_TIMEOUT};
pub use lock::{DaemonLock, LOCK_FILE, LockError, Stopped};
pub use server::{HOOK_SUBCOMMAND, Server};
/// `vibed --version` prints `vibed <VERSION> (protocol <N>)`; the GUI's
/// remote bootstrap parses it to decide whether to upgrade the server.
pub fn version_line() -> String {
    format!(
        "{} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        vibe_proto::PROTOCOL_VERSION
    )
}

/// How long `vibed stop` waits for the daemon to exit.
pub const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub use vibe_core::socket::{MAX_SOCKET_PATH, SOCKET_FILE, prepare_socket_path, socket_path};
