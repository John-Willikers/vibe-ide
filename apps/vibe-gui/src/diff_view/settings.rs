//! Per-user GUI settings kept as JSON in the platform config dir
//! (`~/.config/vibe-ide/gui.json` on Linux). For now only the diff layout.
//! A missing or unreadable file means defaults; unknown keys are ignored
//! so older and newer GUIs can share the file.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiffLayout {
    #[default]
    Split,
    Unified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GuiSettings {
    pub diff_layout: DiffLayout,
}

/// `<config dir>/vibe-ide/gui.json`; `None` when there is no config dir.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibe-ide").join("gui.json"))
}

impl GuiSettings {
    /// Settings from `path`; defaults when the file is missing or invalid.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("ignoring invalid settings {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Write to `path` (creating its directory) through a uniquely named
    /// temp file that is fsynced and renamed over it, so a crash or two
    /// GUIs saving at once never leave half a file.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        use std::io::Write as _;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
        let write = || -> io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)?;
            // Persist the rename itself (best effort: not every platform
            // can open a directory).
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
            Ok(())
        };
        write().inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    /// [`GuiSettings::load_from`] the default path.
    pub fn load() -> Self {
        default_path().map_or_else(Self::default, |p| Self::load_from(&p))
    }

    /// [`GuiSettings::save_to`] the default path (logs failures).
    pub fn save(&self) {
        if let Some(p) = default_path()
            && let Err(e) = self.save_to(&p)
        {
            log::warn!("could not save settings to {}: {e}", p.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_invalid_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        assert_eq!(GuiSettings::load_from(&p), GuiSettings::default());
        assert_eq!(GuiSettings::default().diff_layout, DiffLayout::Split);
        std::fs::write(&p, b"{ not json").unwrap();
        assert_eq!(GuiSettings::load_from(&p), GuiSettings::default());
    }

    #[test]
    fn round_trips_and_creates_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nested/vibe-ide/gui.json");
        let s = GuiSettings {
            diff_layout: DiffLayout::Unified,
        };
        s.save_to(&p).unwrap();
        assert_eq!(GuiSettings::load_from(&p), s);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"diff_layout\": \"unified\""), "{text}");
        // No temp files left behind; saving again replaces the file.
        GuiSettings::default().save_to(&p).unwrap();
        assert_eq!(GuiSettings::load_from(&p), GuiSettings::default());
        let entries: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
    }

    #[test]
    fn unknown_and_missing_keys_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        std::fs::write(&p, br#"{"future": 1, "diff_layout": "unified"}"#).unwrap();
        assert_eq!(GuiSettings::load_from(&p).diff_layout, DiffLayout::Unified);
        std::fs::write(&p, b"{}").unwrap();
        assert_eq!(GuiSettings::load_from(&p), GuiSettings::default());
    }
}
