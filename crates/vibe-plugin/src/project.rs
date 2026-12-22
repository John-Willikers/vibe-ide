//! A project's `.vibe/plugins.toml`: the plugins it enables.
//!
//! ```toml
//! enabled = ["unity"]
//! ```
//!
//! Committed with the repo, so everyone working on it gets the same set.

use std::path::Path;

use serde::Deserialize;

use crate::manifest::is_valid_name;
use crate::{PROJECT_PLUGINS_PATH, PluginError};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    #[serde(default)]
    enabled: Vec<String>,
}

/// Parse a `.vibe/plugins.toml`: the enabled plugin names, in file order,
/// without repeats. `path` is only used in errors.
pub fn parse_enabled(text: &str, path: &Path) -> Result<Vec<String>, PluginError> {
    let file: ProjectFile = toml::from_str(text).map_err(|e| PluginError::Syntax {
        path: path.to_path_buf(),
        msg: e.to_string().trim_end().to_string(),
    })?;
    let mut names: Vec<String> = Vec::new();
    for name in file.enabled {
        if !is_valid_name(&name) {
            return Err(PluginError::Invalid {
                path: path.to_path_buf(),
                msg: format!("{name:?} is not a valid plugin name"),
            });
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// The plugins the project at `worktree` enables (its
/// [`PROJECT_PLUGINS_PATH`]); empty when it has no such file.
pub fn enabled_for(worktree: &Path) -> Result<Vec<String>, PluginError> {
    let path = worktree.join(PROJECT_PLUGINS_PATH);
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_enabled(&text, &path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(PluginError::Io {
            path,
            msg: e.to_string(),
        }),
    }
}
