//! A project's `.vibe/plugins.toml`: the plugins it enables.
//!
//! ```toml
//! enabled = ["unity"]
//! ```
//!
//! Committed with the repo, so everyone working on it gets the same set.
//! Settings → Plugins writes it in the project's main checkout, so a
//! session worktree without its own file uses that one
//! ([`plugins_root`]) until it is committed.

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

/// Where the plugins a session enables are read from: `worktree` when it
/// has its own [`PROJECT_PLUGINS_PATH`] (it wins), else `main` (the
/// project's main checkout, where Settings → Plugins writes the file) when
/// that has one, else `worktree`.
pub fn plugins_root<'a>(worktree: &'a Path, main: Option<&'a Path>) -> &'a Path {
    let has = |dir: &Path| std::fs::symlink_metadata(dir.join(PROJECT_PLUGINS_PATH)).is_ok();
    match main {
        Some(main) if !has(worktree) && has(main) => main,
        _ => worktree,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worktree_file_wins_over_the_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        let main = tmp.path().join("main");
        std::fs::create_dir_all(wt.join(".vibe")).unwrap();
        std::fs::create_dir_all(main.join(".vibe")).unwrap();
        // Neither has the file: the worktree.
        assert_eq!(plugins_root(&wt, Some(&main)), wt);
        assert_eq!(plugins_root(&wt, None), wt);
        // Only the main checkout: it.
        std::fs::write(main.join(PROJECT_PLUGINS_PATH), "enabled = [\"a\"]\n").unwrap();
        assert_eq!(plugins_root(&wt, Some(&main)), main);
        assert_eq!(plugins_root(&wt, None), wt);
        // The worktree's own file, even an empty one, wins.
        std::fs::write(wt.join(PROJECT_PLUGINS_PATH), "").unwrap();
        assert_eq!(plugins_root(&wt, Some(&main)), wt);
    }
}
