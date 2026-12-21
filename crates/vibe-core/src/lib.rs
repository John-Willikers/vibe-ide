//! Core daemon logic for `vibed`: configuration, projects and sessions.
//!
//! All operations are synchronous and may block on the filesystem or git;
//! async callers should go through `spawn_blocking`.

pub mod agents;
pub mod config;
pub mod error;
pub mod fsutil;
pub mod projects;
pub mod pty;
pub mod ring;
pub mod sessions;
pub mod snapshot;
pub mod socket;

pub use config::Config;
pub use error::{CoreError, Result};
pub use projects::ProjectManager;
pub use sessions::{Attachment, CreateOpts, SessionManager};
pub use socket::{prepare_socket_path, socket_path};
