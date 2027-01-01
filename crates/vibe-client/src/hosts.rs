//! The hosts the user connects to, as the GUI saves them in `gui.json`
//! (`~/.config/vibe-ide/gui.json` on Linux, `%APPDATA%\vibe-ide\gui.json`
//! on Windows): [`HostChoice`], and [`SavedHosts`], the read-only view of
//! that file other apps (Jarvis) use. Only the GUI writes the file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::target::{Target, local_state_dir};

/// Where a client connects.
///
/// Stored as `{"kind": "local"}` or `{"kind": "remote", "host": …}`; a WSL
/// distro is a remote "host" named `wsl:<distro>` ([`WSL_PREFIX`]), in
/// `last_host` and in `recent_hosts` alike, so older GUIs still load the
/// file (they would try `wsl:<distro>` over ssh, and fail harmlessly).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "StoredHost", into = "StoredHost")]
pub enum HostChoice {
    /// The daemon on this computer (default state dir).
    Local,
    /// The daemon on an ssh host.
    Remote(String),
    /// The daemon inside a WSL distro on this computer (Windows).
    Wsl(String),
}

/// Prefix of a WSL distro in `recent_hosts` and `last_host`.
pub const WSL_PREFIX: &str = "wsl:";

/// [`HostChoice`] as gui.json has always spelled it.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "host", rename_all = "lowercase")]
enum StoredHost {
    Local,
    Remote(String),
}

impl From<StoredHost> for HostChoice {
    fn from(s: StoredHost) -> Self {
        match s {
            StoredHost::Local => HostChoice::Local,
            StoredHost::Remote(h) => HostChoice::from_recent(&h),
        }
    }
}

impl From<HostChoice> for StoredHost {
    fn from(c: HostChoice) -> Self {
        match c.recent_key() {
            Some(key) => StoredHost::Remote(key),
            None => StoredHost::Local,
        }
    }
}

impl HostChoice {
    pub fn label(&self) -> String {
        match self {
            HostChoice::Local => "This computer".into(),
            HostChoice::Remote(h) => h.clone(),
            HostChoice::Wsl(d) => format!("WSL: {d}"),
        }
    }

    /// The entry in `recent_hosts`: the ssh host, or `wsl:<distro>`.
    /// `None` for this computer (never listed).
    pub fn recent_key(&self) -> Option<String> {
        match self {
            HostChoice::Local => None,
            HostChoice::Remote(h) => Some(h.clone()),
            HostChoice::Wsl(d) => Some(format!("{WSL_PREFIX}{d}")),
        }
    }

    /// Its key in the GUI's `presence_hosts` and `host_names`: the recent
    /// key, or `local` for this computer.
    pub fn presence_key(&self) -> String {
        self.recent_key().unwrap_or_else(|| "local".into())
    }

    /// [`presence_key`](Self::presence_key) back.
    pub fn from_presence_key(key: &str) -> Self {
        if key == "local" {
            HostChoice::Local
        } else {
            HostChoice::from_recent(key)
        }
    }

    /// The choice a `recent_hosts` entry stands for.
    pub fn from_recent(key: &str) -> Self {
        match key.strip_prefix(WSL_PREFIX) {
            Some(d) if !d.is_empty() => HostChoice::Wsl(d.to_string()),
            _ => HostChoice::Remote(key.to_string()),
        }
    }

    /// Where this choice connects to ("This computer": the default state
    /// dir, see [`local_state_dir`]).
    pub fn target(&self) -> anyhow::Result<Target> {
        Ok(match self {
            HostChoice::Remote(host) => Target::Remote { host: host.clone() },
            HostChoice::Wsl(distro) => Target::Wsl {
                distro: distro.clone(),
            },
            HostChoice::Local => Target::Local {
                state_dir: local_state_dir(vibe_config::Config::default_state_dir()?),
            },
        })
    }
}

/// `<config dir>/vibe-ide/gui.json`; `None` when there is no config dir.
pub fn gui_settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibe-ide").join("gui.json"))
}

/// The host keys of `gui.json` (every other key is ignored).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SavedHosts {
    pub last_host: Option<HostChoice>,
    /// Most recent first ([`HostChoice::recent_key`]).
    pub recent_hosts: Vec<String>,
    /// Machine names by [`HostChoice::presence_key`].
    pub host_names: BTreeMap<String, String>,
    /// Removed from the Connect screen ([`HostChoice::recent_key`]).
    pub hidden_hosts: Vec<String>,
}

impl SavedHosts {
    /// The hosts of `path`; none when it is missing or unreadable.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("ignoring unreadable {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// [`load_from`](Self::load_from) the GUI's settings file.
    pub fn load() -> Self {
        gui_settings_path().map_or_else(Self::default, |p| Self::load_from(&p))
    }

    /// Every host the user has connected to from the GUI, in the Connect
    /// screen's order: "This computer" first when it was ever connected
    /// to (it has a recorded name, or was the last host), then the recent
    /// hosts not removed from the list.
    pub fn known(&self) -> Vec<HostChoice> {
        let mut out = Vec::new();
        if self.host_names.contains_key("local") || self.last_host == Some(HostChoice::Local) {
            out.push(HostChoice::Local);
        }
        for key in &self.recent_hosts {
            if key.trim().is_empty() || self.hidden_hosts.contains(key) {
                continue;
            }
            let choice = HostChoice::from_recent(key);
            if !out.contains(&choice) {
                out.push(choice);
            }
        }
        out
    }

    /// What to call `choice`: its machine name when recorded (not for WSL
    /// distros, which carry the PC's name), else [`HostChoice::label`].
    pub fn label(&self, choice: &HostChoice) -> String {
        self.host_names
            .get(&choice.presence_key())
            .filter(|_| !matches!(choice, HostChoice::Wsl(_)))
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| choice.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_shapes_round_trip() {
        for (c, json) in [
            (HostChoice::Local, r#"{"kind":"local"}"#),
            (
                HostChoice::Remote("box".into()),
                r#"{"kind":"remote","host":"box"}"#,
            ),
            (
                HostChoice::Wsl("Ubuntu".into()),
                r#"{"kind":"remote","host":"wsl:Ubuntu"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&c).unwrap(), json);
            assert_eq!(serde_json::from_str::<HostChoice>(json).unwrap(), c);
        }
    }

    #[test]
    fn known_hosts_come_from_the_gui_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        assert!(SavedHosts::load_from(&p).known().is_empty());
        std::fs::write(
            &p,
            r#"{"diff_layout":"split","last_host":{"kind":"remote","host":"devbox"},
                "recent_hosts":["devbox","wsl:Ubuntu","old"],
                "hidden_hosts":["old"],
                "host_names":{"local":"DESKTOP-1","devbox":"server-1"},
                "voice":{"whatever":1}}"#,
        )
        .unwrap();
        let s = SavedHosts::load_from(&p);
        assert_eq!(
            s.known(),
            vec![
                HostChoice::Local,
                HostChoice::Remote("devbox".into()),
                HostChoice::Wsl("Ubuntu".into())
            ]
        );
        assert_eq!(s.label(&HostChoice::Remote("devbox".into())), "server-1");
        assert_eq!(s.label(&HostChoice::Local), "DESKTOP-1");
        assert_eq!(s.label(&HostChoice::Wsl("Ubuntu".into())), "WSL: Ubuntu");
    }
}
