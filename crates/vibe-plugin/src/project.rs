//! A project's `.vibe/plugins.toml`: the plugins it enables.
//!
//! ```toml
//! enabled = ["unity"]
//!
//! [plugin.unity]
//! version = "0.1.0"
//! commit = "3f2a9c1"
//! source = "https://github.com/John-Willikers/vibe-unity"
//! enabled_at = "2026-12-22T14:03:11-06:00"
//! ```
//!
//! `enabled` is the source of truth; a `[plugin.<name>]` table ([`Pin`])
//! records what was installed when the plugin was turned on, so a session
//! can warn when the installed version has moved on. Committed with the
//! repo, so everyone working on it gets the same set. Settings → Plugins
//! writes it in the project's main checkout (and commits it there when that
//! is on the default branch), so a session worktree without its own file
//! uses that one ([`plugins_root`]) until it is committed.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::manifest::is_valid_name;
use crate::{PROJECT_PLUGINS_PATH, PluginError};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    enabled: Vec<String>,
    #[serde(default)]
    plugin: BTreeMap<String, Pin>,
}

/// What was installed when a project turned a plugin on: its
/// `[plugin.<name>]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    /// The manifest's `version`.
    pub version: String,
    /// The commit installed, for a plugin installed from git.
    #[serde(default)]
    pub commit: Option<String>,
    /// Where it was installed from.
    #[serde(default)]
    pub source: Option<String>,
    /// When it was enabled (RFC 3339).
    #[serde(default)]
    pub enabled_at: Option<String>,
}

impl Pin {
    /// The warning when `name` is installed at `installed` but pinned at
    /// another version: "godot: project pins 0.1.0, installed 0.2.0".
    pub fn drift(&self, name: &str, installed: &str) -> Option<String> {
        (self.version != installed).then(|| {
            format!(
                "{name}: project pins {}, installed {installed}",
                self.version
            )
        })
    }
}

/// A project's `.vibe/plugins.toml`, parsed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFile {
    /// The enabled plugin names, in file order, without repeats.
    pub enabled: Vec<String>,
    /// The pins, by plugin name; only enabled plugins have one, and older
    /// files have none.
    pub pins: BTreeMap<String, Pin>,
}

/// Parse a `.vibe/plugins.toml`: the enabled plugin names and their pins.
/// A pin for a plugin that isn't enabled is an error. `path` is only used
/// in errors.
pub fn parse_project(text: &str, path: &Path) -> Result<ProjectFile, PluginError> {
    let file: RawFile = toml::from_str(text).map_err(|e| PluginError::Syntax {
        path: path.to_path_buf(),
        msg: e.to_string().trim_end().to_string(),
    })?;
    let invalid = |msg: String| PluginError::Invalid {
        path: path.to_path_buf(),
        msg,
    };
    let mut names: Vec<String> = Vec::new();
    for name in file.enabled {
        if !is_valid_name(&name) {
            return Err(invalid(format!("{name:?} is not a valid plugin name")));
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if let Some(name) = file.plugin.keys().find(|n| !names.contains(n)) {
        return Err(invalid(format!(
            "[plugin.{name}] is for a plugin that isn't in `enabled`"
        )));
    }
    Ok(ProjectFile {
        enabled: names,
        pins: file.plugin,
    })
}

/// Parse a `.vibe/plugins.toml`: the enabled plugin names, in file order,
/// without repeats. `path` is only used in errors.
pub fn parse_enabled(text: &str, path: &Path) -> Result<Vec<String>, PluginError> {
    parse_project(text, path).map(|p| p.enabled)
}

/// The project at `worktree`'s [`PROJECT_PLUGINS_PATH`], parsed; empty
/// when it has no such file.
pub fn project_for(worktree: &Path) -> Result<ProjectFile, PluginError> {
    let path = worktree.join(PROJECT_PLUGINS_PATH);
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_project(&text, &path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProjectFile::default()),
        Err(e) => Err(PluginError::Io {
            path,
            msg: e.to_string(),
        }),
    }
}

/// The plugins the project at `worktree` enables (its
/// [`PROJECT_PLUGINS_PATH`]); empty when it has no such file.
pub fn enabled_for(worktree: &Path) -> Result<Vec<String>, PluginError> {
    project_for(worktree).map(|p| p.enabled)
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

    fn parse(text: &str) -> Result<ProjectFile, PluginError> {
        parse_project(text, Path::new("plugins.toml"))
    }

    #[test]
    fn old_files_without_pins_still_load() {
        let p = parse("enabled = [\"godot\", \"unity\", \"godot\"]\n").unwrap();
        assert_eq!(p.enabled, ["godot", "unity"]);
        assert!(p.pins.is_empty());
        assert_eq!(parse("").unwrap(), ProjectFile::default());
    }

    #[test]
    fn pins_are_read() {
        let p = parse(
            "enabled = [\"godot\", \"unity\"]\n\
             [plugin.godot]\n\
             version = \"0.1.0\"\n\
             commit = \"3f2a9c1\"\n\
             source = \"https://github.com/John-Willikers/vibe-godot\"\n\
             enabled_at = \"2026-12-22T14:03:11-06:00\"\n\
             [plugin.unity]\n\
             version = \"1.2.0\"\n",
        )
        .unwrap();
        assert_eq!(p.enabled, ["godot", "unity"]);
        assert_eq!(
            p.pins["godot"],
            Pin {
                version: "0.1.0".into(),
                commit: Some("3f2a9c1".into()),
                source: Some("https://github.com/John-Willikers/vibe-godot".into()),
                enabled_at: Some("2026-12-22T14:03:11-06:00".into()),
            }
        );
        assert_eq!(p.pins["unity"].version, "1.2.0");
        assert_eq!(p.pins["unity"].commit, None);
    }

    #[test]
    fn drift_is_a_version_change() {
        let pin = Pin {
            version: "0.1.0".into(),
            ..Pin::default()
        };
        assert_eq!(pin.drift("godot", "0.1.0"), None);
        assert_eq!(
            pin.drift("godot", "0.2.0").as_deref(),
            Some("godot: project pins 0.1.0, installed 0.2.0")
        );
    }

    #[test]
    fn a_pin_for_a_plugin_that_isnt_enabled_is_an_error() {
        let err =
            parse("enabled = [\"unity\"]\n[plugin.godot]\nversion = \"0.1.0\"\n").unwrap_err();
        assert!(matches!(err, PluginError::Invalid { .. }), "{err}");
        assert!(err.to_string().contains("plugin.godot"), "{err}");
    }

    #[test]
    fn unknown_keys_are_errors() {
        let err = parse("enabled = []\nmine = 1\n").unwrap_err();
        assert!(matches!(err, PluginError::Syntax { .. }), "{err}");
        let err =
            parse("enabled = [\"godot\"]\n[plugin.godot]\nversion = \"0.1.0\"\nwhen = \"now\"\n")
                .unwrap_err();
        assert!(matches!(err, PluginError::Syntax { .. }), "{err}");
        // A pin needs its version.
        let err = parse("enabled = [\"godot\"]\n[plugin.godot]\ncommit = \"abc\"\n").unwrap_err();
        assert!(matches!(err, PluginError::Syntax { .. }), "{err}");
    }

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
