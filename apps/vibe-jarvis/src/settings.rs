//! Jarvis's own small settings file, next to the GUI's:
//! `<config dir>/vibe-ide/jarvis.json`. Unknown keys are kept, so later
//! pieces (voice, wake words...) can add theirs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JarvisSettings {
    /// The first run turned "Start with Windows" on (only once: after
    /// that it is the user's choice in the tray menu).
    pub autostart_set_up: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// `<config dir>/vibe-ide/jarvis.json`.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibe-ide").join("jarvis.json"))
}

impl JarvisSettings {
    pub fn load_from(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jarvis.json");
        assert_eq!(JarvisSettings::load_from(&p), JarvisSettings::default());
        std::fs::write(&p, r#"{"voice":{"engine":"kokoro"}}"#).unwrap();
        let mut s = JarvisSettings::load_from(&p);
        s.autostart_set_up = true;
        s.save_to(&p).unwrap();
        let back = JarvisSettings::load_from(&p);
        assert!(back.autostart_set_up);
        assert!(back.extra.contains_key("voice"));
    }
}
