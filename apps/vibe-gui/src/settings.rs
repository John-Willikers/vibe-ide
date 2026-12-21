//! GUI settings persisted as JSON in the platform config dir
//! (`~/.config/vibe-ide/gui.json` on Linux, `%APPDATA%\vibe-ide\gui.json`
//! on Windows, `~/Library/Application Support/vibe-ide/gui.json` on macOS).
//!
//! For now: the last host the user connected to and recently used hosts,
//! for the host picker. Unknown fields are ignored and missing ones take
//! their defaults, so older and newer builds can share the file.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Recent hosts kept.
pub const MAX_RECENT: usize = 8;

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The host chosen last; preselected in the picker.
    pub last_host: Option<HostChoice>,
    /// Remote hosts connected to, most recent first.
    pub recent_hosts: Vec<String>,
}

impl Settings {
    /// `<config dir>/vibe-ide/gui.json`, if the platform has a config dir.
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("vibe-ide").join("gui.json"))
    }

    /// Settings from `path`; defaults if it is missing or unreadable (a
    /// broken file is logged, and replaced on the next save).
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                log::warn!("ignoring {}: {e}", path.display());
                Self::default()
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                log::warn!("cannot read {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Write to `path` atomically (temp file + rename), creating its dir.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        std::fs::write(&tmp, text + "\n")?;
        std::fs::rename(&tmp, path)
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

    #[test]
    fn round_trips_and_tolerates_bad_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sub/gui.json");
        assert_eq!(Settings::load(&path), Settings::default());
        let mut s = Settings::default();
        s.remember(&HostChoice::Remote("devbox".into()));
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""kind": "remote""#), "{text}");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        // Unknown fields are fine.
        std::fs::write(&path, r#"{"recent_hosts":["a"],"theme":"x"}"#).unwrap();
        assert_eq!(Settings::load(&path).recent_hosts, ["a"]);
    }
}
