//! Vibe IDE plugins: one agreed, declarative shape for "a plugin".
//!
//! A plugin is a folder with a [`MANIFEST_FILE`] (`plugin.toml`) at its
//! root. The manifest only *declares* things (which projects it suits, the
//! host tools it needs, a Claude Code plugin folder, Run modules, agent
//! presets); no plugin code ever runs inside `vibed`. See `docs/plugins.md`
//! for the format and `examples/plugins/hello/` for a minimal plugin.
//!
//! - [`Plugin::load`] reads and checks one plugin folder.
//! - [`PluginSet::scan`] loads every plugin under `<state_dir>/plugins/`,
//!   keeping broken ones next to their error.
//! - [`enabled_for`] reads a project's committed [`PROJECT_PLUGINS_PATH`]
//!   (`.vibe/plugins.toml`): the plugins that project turns on
//!   ([`project_for`] adds the versions they were pinned at);
//!   [`plugins_root`] picks a session worktree's own file or else the main
//!   checkout's.
//!
//! Everything here is plain file reading, so the crate builds and behaves
//! the same on Linux, macOS and Windows.

mod manifest;
mod project;
mod set;

use std::path::PathBuf;

pub use manifest::{
    AgentPreset, Check, CheckSpec, Detect, Install, Manifest, Plugin, PortSpec, Requirement,
    RunModule, RunOn, Template, is_valid_name, is_valid_param, is_valid_target_name,
};
pub use project::{
    Pin, ProjectFile, enabled_for, parse_enabled, parse_project, plugins_root, project_for,
};
pub use set::{BrokenPlugin, Enabled, PluginSet};

/// The manifest at the root of a plugin folder.
pub const MANIFEST_FILE: &str = "plugin.toml";

/// The manifest `schema` this build understands.
pub const SCHEMA_VERSION: u32 = 1;

/// A project's enabled plugins, relative to its worktree (committed, next to
/// `.vibe/run.toml`).
pub const PROJECT_PLUGINS_PATH: &str = ".vibe/plugins.toml";

/// Why a plugin (or a project's plugin list) couldn't be used. `path` is the
/// file or folder at fault, so the message stands on its own in a log or UI.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginError {
    /// Reading a file or folder failed (a missing `plugin.toml` included).
    #[error("{}: {msg}", path.display())]
    Io { path: PathBuf, msg: String },
    /// Not valid TOML, or keys/types that don't match the format (unknown
    /// keys included: a typo fails loudly instead of doing nothing).
    #[error("{}: {msg}", path.display())]
    Syntax { path: PathBuf, msg: String },
    /// Well-formed, but breaks a rule (schema version, names, paths...).
    #[error("{}: {msg}", path.display())]
    Invalid { path: PathBuf, msg: String },
}

impl PluginError {
    /// The file or folder the error is about.
    pub fn path(&self) -> &std::path::Path {
        match self {
            PluginError::Io { path, .. }
            | PluginError::Syntax { path, .. }
            | PluginError::Invalid { path, .. } => path,
        }
    }

    /// The message without the path.
    pub fn message(&self) -> &str {
        match self {
            PluginError::Io { msg, .. }
            | PluginError::Syntax { msg, .. }
            | PluginError::Invalid { msg, .. } => msg,
        }
    }
}
