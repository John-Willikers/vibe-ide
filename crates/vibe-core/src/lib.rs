//! Core daemon logic for `vibed`: configuration, projects and sessions.
//!
//! All operations are synchronous and may block on the filesystem or git;
//! async callers should go through `spawn_blocking`.
//!
//! Platforms: Linux, macOS and Windows (ConPTY; see [`pty`]).

// Config, agent specs and socket paths live in the portable `vibe-config`
// crate (the GUI needs them too); re-exported so `vibe_core::config::...`
// etc. keep working.
pub use vibe_config::{agents, config, socket};

pub mod acp;
pub mod agent_env;
pub mod chat;
pub mod claude_trust;
pub mod error;
pub mod fsutil;
pub mod plugins;
mod proctree;
pub mod project_move;
pub mod projects;
pub mod pty;
pub mod ring;
pub mod sessions;
pub mod snapshot;
pub mod tools;

pub use chat::{AcpNotice, ChatNotice};
pub use config::Config;
pub use error::{CoreError, Result};
pub use projects::ProjectManager;
pub use sessions::{
    Attachment, CreateOpts, FilesSummary, HookSetup, MergeState, SessionManager, git_exclude,
    new_session_id,
};
pub use socket::{prepare_socket_path, socket_path};
