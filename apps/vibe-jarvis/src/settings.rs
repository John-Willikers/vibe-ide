//! Jarvis's own small settings file, next to the GUI's:
//! `<config dir>/vibe-ide/jarvis.json`. Unknown keys are kept, so later
//! pieces (voice, wake words...) can add theirs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vibe_client::jarvis::{EarsSettings, SafetySettings, VoiceSettings};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JarvisSettings {
    /// The first run turned "Start with Windows" on (only once: after
    /// that it is the user's choice in the tray menu).
    pub autostart_set_up: bool,
    /// How Jarvis talks (engine, voice, speed, output device).
    pub voice: VoiceSettings,
    /// How Jarvis listens (wake word, hotkey, microphone, thresholds).
    pub ears: EarsSettings,
    /// Computer use: the panic stop's hotkey, the step budget.
    pub computer: ComputerSettings,
    /// Skip permissions (off unless the user turns it on).
    pub safety: SafetySettings,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Computer use's settings ([`crate::computer`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComputerSettings {
    /// The panic stop's global hotkey ("" none): a computer-use run
    /// stops at once, its input not yet sent dropped.
    pub panic_hotkey: String,
    /// Input actions per request before he stops and reports.
    pub step_budget: u32,
}

impl Default for ComputerSettings {
    fn default() -> Self {
        Self {
            panic_hotkey: crate::computer::DEFAULT_PANIC_HOTKEY.into(),
            step_budget: crate::computer::DEFAULT_BUDGET,
        }
    }
}

impl ComputerSettings {
    /// The step budget, kept sane (1 to 200).
    pub fn budget(&self) -> u32 {
        self.step_budget.clamp(1, 200)
    }
}

/// `<config dir>/vibe-ide/jarvis.json` (`jarvis-dev.json` for a
/// development build).
pub fn default_path() -> Option<PathBuf> {
    let name = format!("jarvis{}.json", vibe_client::target::dev_suffix());
    dirs::config_dir().map(|d| d.join("vibe-ide").join(name))
}

impl JarvisSettings {
    /// Read them (the defaults when missing or unreadable), brought up to
    /// the current defaults ([`VoiceSettings::upgraded`]).
    pub fn load_from(path: &Path) -> Self {
        let mut s: Self = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        s.voice = s.voice.upgraded();
        s
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Saved now: under the current defaults (a 1.0 speed from here on
        // is the user's choice).
        let mut me = self.clone();
        me.voice.defaults = VoiceSettings::DEFAULTS;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(&me).map_err(std::io::Error::other)?,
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
        std::fs::write(&p, r#"{"voice":{"speed":1.5},"wake":{"phrase":"jarvis"}}"#).unwrap();
        let mut s = JarvisSettings::load_from(&p);
        s.autostart_set_up = true;
        s.save_to(&p).unwrap();
        let back = JarvisSettings::load_from(&p);
        assert!(back.autostart_set_up);
        assert!(back.extra.contains_key("wake"));
        // Voice settings missing a key get its default.
        assert_eq!(back.voice.speed, 1.5);
        assert_eq!(back.voice.engine, vibe_client::jarvis::LOCAL_TTS_ENGINE);
        assert!(back.voice.enabled);
        // Computer use's defaults: the panic hotkey and a 40-step budget.
        assert_eq!(back.computer.panic_hotkey, "Ctrl+Alt+Esc");
        assert_eq!(back.computer.budget(), 40);
        // Skip permissions is off on a fresh install.
        assert!(!back.safety.skip_permissions);
        assert!(!JarvisSettings::default().safety.skip_permissions);
    }

    #[test]
    fn the_old_default_speed_moves_to_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("jarvis.json");
        // Saved before the speed default changed: 1.0 was never picked.
        std::fs::write(&p, r#"{"voice":{"speed":1.0,"voice":"am_puck"}}"#).unwrap();
        let s = JarvisSettings::load_from(&p);
        assert_eq!(s.voice.speed, VoiceSettings::DEFAULT_SPEED);
        assert_eq!(s.voice.voice, "am_puck");
        // A speed the user picked stays.
        std::fs::write(&p, r#"{"voice":{"speed":1.4}}"#).unwrap();
        assert_eq!(JarvisSettings::load_from(&p).voice.speed, 1.4);
        // No speed saved: the new default.
        std::fs::write(&p, r#"{"voice":{}}"#).unwrap();
        assert_eq!(
            JarvisSettings::load_from(&p).voice.speed,
            VoiceSettings::DEFAULT_SPEED
        );
        // 1.0 chosen and saved from now on is kept.
        let mut s = JarvisSettings::default();
        s.voice.speed = 1.0;
        s.voice.defaults = 0;
        s.save_to(&p).unwrap();
        assert_eq!(JarvisSettings::load_from(&p).voice.speed, 1.0);
    }
}
