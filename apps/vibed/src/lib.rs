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

pub mod bridge;
mod conn;
mod diff;
pub mod files;
pub mod lock;
pub mod server;

pub use conn::PRE_AUTH_MAX_FRAME;
pub use lock::{DaemonLock, LOCK_FILE, LockError};
pub use server::Server;
pub use vibe_core::socket::{MAX_SOCKET_PATH, SOCKET_FILE, prepare_socket_path, socket_path};
