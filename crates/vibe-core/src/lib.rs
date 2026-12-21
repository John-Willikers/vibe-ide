//! Core daemon logic for `vibed`: configuration and project management.
//!
//! All operations are synchronous and may block on the filesystem or git;
//! async callers should go through `spawn_blocking`.

pub mod config;
pub mod error;
pub mod projects;

pub use config::Config;
pub use error::{CoreError, Result};
pub use projects::ProjectManager;
