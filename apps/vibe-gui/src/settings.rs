//! The GUI's per-user settings: one JSON file in the platform config dir
//! (`~/.config/vibe-ide/gui.json` on Linux, `%APPDATA%\vibe-ide\gui.json`
//! on Windows, `~/Library/Application Support/vibe-ide/gui.json` on macOS).
//!
//! Every field has a default and unknown keys are ignored, so older and
//! newer GUIs can share the file; a missing or invalid file means defaults.
//! Writers go through [`Settings::update`] (load, change, save) so one
//! feature never drops another's keys, and saves are atomic: a uniquely
//! named temp file, fsynced and renamed over the old one.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Recent hosts kept.
pub const MAX_RECENT: usize = 8;

/// Diff viewer layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiffLayout {
    #[default]
    Split,
    Unified,
}

/// Where the GUI connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "host", rename_all = "lowercase")]
pub enum HostChoice {
    /// The daemon on this computer (default state dir).
    Local,
    /// The daemon on an ssh host.
    Remote(String),
}

impl HostChoice {
    pub fn label(&self) -> &str {
        match self {
            HostChoice::Local => "This computer",
            HostChoice::Remote(h) => h,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Split or unified diffs.
    pub diff_layout: DiffLayout,
    /// The host chosen last; preselected in the host picker.
    pub last_host: Option<HostChoice>,
    /// Remote hosts connected to, most recent first.
    pub recent_hosts: Vec<String>,
    /// Push-to-talk in the chat composer: where speech becomes text.
    pub voice: vibe_voice::VoiceConfig,
    /// Keys this build doesn't know (written by a newer GUI): kept as they
    /// are, so saving never drops another version's settings.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// `<config dir>/vibe-ide/gui.json`; `None` when there is no config dir.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibe-ide").join("gui.json"))
}

impl Settings {
    /// Settings from `path`; defaults when the file is missing or invalid.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("ignoring invalid settings {}: {e}", path.display());
                Self::default()
            }),
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    log::warn!("cannot read {}: {e}", path.display());
                }
                Self::default()
            }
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
            // Owner-only on Unix: the file may hold a speech-to-text API
            // key. On Windows the per-user AppData folder's default ACL
            // already keeps other users out.
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts.open(&tmp)?;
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

    /// Load `path`, apply `change`, save; returns the saved settings.
    pub fn update_at(path: &Path, change: impl FnOnce(&mut Self)) -> io::Result<Self> {
        let mut s = Self::load_from(path);
        change(&mut s);
        s.save_to(path)?;
        Ok(s)
    }

    /// [`Settings::load_from`] the default path.
    pub fn load() -> Self {
        default_path().map_or_else(Self::default, |p| Self::load_from(&p))
    }

    /// [`Settings::update_at`] the default path (logs failures). Returns
    /// the settings after the change, even if saving failed.
    pub fn update(change: impl FnOnce(&mut Self)) -> Self {
        let Some(p) = default_path() else {
            let mut s = Self::default();
            change(&mut s);
            return s;
        };
        let mut fallback = None;
        let result = Self::update_at(&p, |s| {
            change(s);
            fallback = Some(s.clone());
        });
        result.unwrap_or_else(|e| {
            log::warn!("could not save settings to {}: {e}", p.display());
            fallback.unwrap_or_default()
        })
    }

    /// Record a connection to `choice`: it becomes the last host, and a
    /// remote host moves to the front of the recent list.
    pub fn remember(&mut self, choice: &HostChoice) {
        if let HostChoice::Remote(h) = choice {
            self.recent_hosts.retain(|r| r != h);
            self.recent_hosts.insert(0, h.clone());
            self.recent_hosts.truncate(MAX_RECENT);
        }
        self.last_host = Some(choice.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_invalid_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        assert_eq!(Settings::load_from(&p), Settings::default());
        assert_eq!(Settings::default().diff_layout, DiffLayout::Split);
        std::fs::write(&p, b"{ not json").unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
    }

    #[test]
    fn round_trips_and_creates_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nested/vibe-ide/gui.json");
        let mut s = Settings {
            diff_layout: DiffLayout::Unified,
            ..Settings::default()
        };
        s.remember(&HostChoice::Remote("devbox".into()));
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p), s);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"diff_layout\": \"unified\""), "{text}");
        assert!(text.contains(r#""kind": "remote""#), "{text}");
        // No temp files left behind; saving again replaces the file.
        Settings::default().save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
        let entries: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
    }

    #[test]
    fn unknown_and_missing_keys_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        std::fs::write(&p, br#"{"future": {"a": 1}, "diff_layout": "unified"}"#).unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.diff_layout, DiffLayout::Unified);
        assert!(s.recent_hosts.is_empty());
        // Unknown keys survive an update by this build.
        Settings::update_at(&p, |s| s.remember(&HostChoice::Local)).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["future"]["a"], 1, "{v}");
        assert_eq!(v["last_host"]["kind"], "local", "{v}");
        std::fs::write(&p, b"{}").unwrap();
        assert_eq!(Settings::load_from(&p), Settings::default());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        Settings::default().save_to(&p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn voice_settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        std::fs::write(
            &p,
            br#"{"voice": {"provider": {"kind": "api", "base_url": "https://api.groq.com/openai/v1",
                "model": "whisper-large-v3-turbo", "api_key_env": "GROQ_API_KEY"}, "language": "en"}}"#,
        )
        .unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.voice.language.as_deref(), Some("en"));
        assert_eq!(
            crate::chat::voice::kind_of(&s.voice),
            crate::chat::voice::ProviderKind::Groq
        );
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p), s);
        // Missing: the default (OpenAI).
        assert_eq!(
            Settings::default().voice,
            vibe_voice::VoiceConfig::default()
        );
    }

    #[test]
    fn updates_keep_the_other_features_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        Settings::update_at(&p, |s| s.remember(&HostChoice::Remote("box".into()))).unwrap();
        Settings::update_at(&p, |s| s.diff_layout = DiffLayout::Unified).unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.diff_layout, DiffLayout::Unified);
        assert_eq!(s.recent_hosts, ["box"]);
        assert_eq!(s.last_host, Some(HostChoice::Remote("box".into())));
    }

    #[test]
    fn remember_orders_and_caps_recent_hosts() {
        let mut s = Settings::default();
        for i in 0..10 {
            s.remember(&HostChoice::Remote(format!("h{i}")));
        }
        s.remember(&HostChoice::Remote("h5".into()));
        assert_eq!(s.recent_hosts.len(), MAX_RECENT);
        assert_eq!(s.recent_hosts[..3], ["h5", "h9", "h8"]);
        s.remember(&HostChoice::Local);
        assert_eq!(s.last_host, Some(HostChoice::Local));
        assert_eq!(s.recent_hosts[0], "h5");
    }
}
