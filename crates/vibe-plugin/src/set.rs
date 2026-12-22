//! [`PluginSet`]: every installed plugin, broken ones included.

use std::path::{Path, PathBuf};

use crate::{Plugin, PluginError, project};

/// A plugin folder that failed to load, with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenPlugin {
    pub dir: PathBuf,
    pub error: PluginError,
}

impl BrokenPlugin {
    /// The folder name: the plugin's name when it's installed properly.
    pub fn folder_name(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// The plugins installed in a plugins folder (`<state_dir>/plugins/`),
/// each in `<name>/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginSet {
    /// Loaded plugins, by folder name.
    pub plugins: Vec<Plugin>,
    /// Folders that failed to load. Never dropped silently: callers show
    /// these to the user.
    pub broken: Vec<BrokenPlugin>,
}

/// The plugins a project enables (see [`PluginSet::enabled_for`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enabled<'a> {
    /// Enabled and installed, in the project's order.
    pub plugins: Vec<&'a Plugin>,
    /// Enabled but not installed, or broken.
    pub missing: Vec<String>,
}

impl PluginSet {
    /// Load every plugin folder in `plugins_dir`. A missing `plugins_dir`
    /// is an empty set. Files and dot-folders (e.g. an install in progress)
    /// are skipped; any other folder either loads or lands in
    /// [`PluginSet::broken`]. A folder must be named after its plugin.
    pub fn scan(plugins_dir: &Path) -> PluginSet {
        let mut set = PluginSet::default();
        let entries = match std::fs::read_dir(plugins_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return set,
            Err(e) => {
                set.broken.push(BrokenPlugin {
                    dir: plugins_dir.to_path_buf(),
                    error: PluginError::Io {
                        path: plugins_dir.to_path_buf(),
                        msg: e.to_string(),
                    },
                });
                return set;
            }
        };
        let mut dirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    set.broken.push(BrokenPlugin {
                        dir: plugins_dir.to_path_buf(),
                        error: PluginError::Io {
                            path: plugins_dir.to_path_buf(),
                            msg: e.to_string(),
                        },
                    });
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            // `fs::metadata` follows symlinks, so a linked plugin folder
            // (handy while writing one) counts.
            if name.starts_with('.') || !std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            dirs.push((name, path));
        }
        dirs.sort();
        for (folder, dir) in dirs {
            match Plugin::load(&dir) {
                Ok(p) if p.name() != folder => set.broken.push(BrokenPlugin {
                    error: PluginError::Invalid {
                        path: dir.join(crate::MANIFEST_FILE),
                        msg: format!(
                            "plugin {:?} is installed in a folder named {folder:?}; \
                             the folder must be named after the plugin",
                            p.name()
                        ),
                    },
                    dir,
                }),
                Ok(p) => set.plugins.push(p),
                Err(error) => set.broken.push(BrokenPlugin { dir, error }),
            }
        }
        set
    }

    /// The loaded plugin called `name`.
    pub fn get(&self, name: &str) -> Option<&Plugin> {
        self.plugins.iter().find(|p| p.name() == name)
    }

    /// The plugins the project at `worktree` enables in its
    /// `.vibe/plugins.toml`.
    pub fn enabled_for(&self, worktree: &Path) -> Result<Enabled<'_>, PluginError> {
        let mut enabled = Enabled {
            plugins: Vec::new(),
            missing: Vec::new(),
        };
        for name in project::enabled_for(worktree)? {
            match self.get(&name) {
                Some(p) => enabled.plugins.push(p),
                None => enabled.missing.push(name),
            }
        }
        Ok(enabled)
    }

    /// Loaded plugins whose `[detect]` matches the project at `worktree`.
    pub fn detected_for(&self, worktree: &Path) -> Vec<&Plugin> {
        self.plugins
            .iter()
            .filter(|p| p.detects(worktree))
            .collect()
    }
}
