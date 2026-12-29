//! The GUI's per-user settings: one JSON file in the platform config dir
//! (`~/.config/vibe-ide/gui.json` on Linux, `%APPDATA%\vibe-ide\gui.json`
//! on Windows, `~/Library/Application Support/vibe-ide/gui.json` on macOS).
//!
//! Every field has a default and unknown keys are ignored, so older and
//! newer GUIs can share the file; a missing or invalid file means defaults.
//! Writers go through [`Settings::update`] (load, change, save) so one
//! feature never drops another's keys, and saves are atomic: a uniquely
//! named temp file, fsynced and renamed over the old one.

use std::collections::BTreeMap;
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
///
/// Stored as `{"kind": "local"}` or `{"kind": "remote", "host": …}`; a WSL
/// distro is a remote "host" named `wsl:<distro>` ([`WSL_PREFIX`]), in
/// `last_host` and in `recent_hosts` alike, so older GUIs still load the
/// file (they would try `wsl:<distro>` over ssh, and fail harmlessly).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// Its key in [`SessionSettings::presence_hosts`]: the recent key, or
    /// `local` for this computer.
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
}

/// Light or dark: the theme of GUIs before named themes, and still the
/// `theme` key (see [`AppearanceSettings::theme_name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemePref {
    #[default]
    Dark,
    Light,
    /// Follow the OS appearance.
    System,
}

impl ThemePref {
    /// Dark or not, given whether the OS appearance is dark.
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            ThemePref::Dark => true,
            ThemePref::Light => false,
            ThemePref::System => system_dark,
        }
    }
}

/// UI font size bounds (px; gpui-component's rem size).
pub const UI_FONT_SIZES: std::ops::RangeInclusive<f32> = 12.0..=20.0;
pub const DEFAULT_UI_FONT_SIZE: f32 = 16.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    /// Dark, light or system. With a named theme, that theme's mode, so a
    /// GUI that doesn't know [`Self::theme_name`] still picks a close match.
    pub theme: ThemePref,
    /// The chosen theme (`crate::themes`) when it isn't Vibe Dark / Light
    /// or System.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme_name: Option<String>,
    /// Base UI text size in px (scales gpui-component's rem-based sizes).
    pub ui_font_size: f32,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            theme: ThemePref::default(),
            theme_name: None,
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            extra: Default::default(),
        }
    }
}

impl AppearanceSettings {
    /// The UI font size, clamped (a hand-edited file may hold anything).
    pub fn ui_font_size(&self) -> f32 {
        clamp_or(self.ui_font_size, UI_FONT_SIZES, DEFAULT_UI_FONT_SIZE)
    }

    /// The theme follows the OS appearance (Vibe Dark / Vibe Light).
    pub fn follows_system(&self) -> bool {
        self.theme == ThemePref::System
    }

    /// The name of the theme to show, given whether the OS appearance is
    /// dark. It may name a theme that isn't installed (any more):
    /// `crate::themes` falls back to Vibe Dark then.
    pub fn theme_name(&self, system_dark: bool) -> &str {
        use crate::themes::{VIBE_DARK, VIBE_LIGHT};
        match (self.theme, &self.theme_name) {
            (ThemePref::System, _) => {
                if system_dark {
                    VIBE_DARK
                } else {
                    VIBE_LIGHT
                }
            }
            (_, Some(name)) => name,
            (ThemePref::Dark, None) => VIBE_DARK,
            (ThemePref::Light, None) => VIBE_LIGHT,
        }
    }

    /// Choose the theme `name` (`None`: follow the OS). `dark`: the named
    /// theme is a dark one (written as `theme` for older GUIs).
    pub fn set_theme(&mut self, name: Option<&str>, dark: bool) {
        use crate::themes::{VIBE_DARK, VIBE_LIGHT};
        (self.theme, self.theme_name) = match name {
            None => (ThemePref::System, None),
            Some(VIBE_DARK) => (ThemePref::Dark, None),
            Some(VIBE_LIGHT) => (ThemePref::Light, None),
            Some(other) => (
                if dark {
                    ThemePref::Dark
                } else {
                    ThemePref::Light
                },
                Some(other.to_string()),
            ),
        };
    }
}

/// `v` clamped into `range`; `default` when it isn't a number.
pub fn clamp_or(v: f32, range: std::ops::RangeInclusive<f32>, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(*range.start(), *range.end())
    } else {
        default
    }
}

/// Terminal cursor shape (programs may still pick their own).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalSettings {
    /// Font family; `None`: the first installed of a preference list.
    /// `VIBE_TERM_FONT` overrides it.
    pub font_family: Option<String>,
    /// Font size in px (`VIBE_TERM_FONT_SIZE` overrides it).
    pub font_size: f32,
    /// Line height as a multiple of the natural one.
    pub line_height: f32,
    /// Lines of scrollback (`VIBE_TERM_SCROLLBACK` overrides it).
    pub scrollback: usize,
    pub cursor_style: CursorStyle,
    pub cursor_blink: bool,
    /// Copy a mouse selection to the clipboard when the drag ends.
    pub copy_on_select: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            font_family: None,
            font_size: crate::terminal::font::DEFAULT_SIZE,
            line_height: 1.0,
            scrollback: crate::terminal::settings::DEFAULT_SCROLLBACK,
            cursor_style: CursorStyle::default(),
            cursor_blink: false,
            copy_on_select: false,
            extra: Default::default(),
        }
    }
}

/// What new sessions open in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DefaultView {
    #[default]
    Console,
    Chat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionSettings {
    /// New sessions open in the console or the chat.
    pub default_view: DefaultView,
    /// Retired (#141): what notifies is the host's rules now (Settings →
    /// Notifications). Older GUIs' "notify when an agent finishes" and
    /// "...needs input" toggles, kept only to carry into each host once
    /// ([`Self::notify_migrated`]); `None` when this file never had them.
    #[serde(rename = "notify_done", skip_serializing_if = "Option::is_none")]
    pub legacy_notify_done: Option<bool>,
    #[serde(rename = "notify_input", skip_serializing_if = "Option::is_none")]
    pub legacy_notify_input: Option<bool>,
    /// Hosts (their connection label) the legacy toggles were carried to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notify_migrated: Vec<String>,
    /// Hosts Copy to other hosts set phone push on
    /// ([`HostChoice::presence_key`]): this app reports the user's
    /// presence to them too, not just to the host it is connected to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub presence_hosts: Vec<String>,
    /// Flash the taskbar / bounce the dock with an OS notification (when
    /// the window is unfocused). Stays a GUI preference.
    pub request_attention: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            default_view: DefaultView::default(),
            legacy_notify_done: None,
            legacy_notify_input: None,
            notify_migrated: Vec::new(),
            presence_hosts: Vec::new(),
            request_attention: true,
            extra: Default::default(),
        }
    }
}

/// Settings → Updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    /// Ask the daemon for new builds on connect and every 30 minutes.
    pub auto_check: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: true,
            extra: Default::default(),
        }
    }
}

/// The usage meter: the top-bar pill and Settings → Usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageSettings {
    /// What the plan is called ("Max 20x"); shown on the plan tile.
    pub plan_name: String,
    /// What the plan costs a month (US$): prorated into "what you paid"
    /// and the value multiple. `None`: not set, those tiles hide.
    pub plan_monthly_usd: Option<f64>,
    /// Show the plan-limits pill in the top bar.
    pub show_pill: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for UsageSettings {
    fn default() -> Self {
        Self {
            plan_name: String::new(),
            plan_monthly_usd: None,
            show_pill: true,
            extra: Default::default(),
        }
    }
}

/// The system-resources pill in the top bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemSettings {
    /// Show server CPU/RAM in the top bar (the daemon samples only while
    /// it's shown).
    pub show_pill: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for SystemSettings {
    fn default() -> Self {
        Self {
            show_pill: true,
            extra: Default::default(),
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
    /// Remote hosts connected to, most recent first ([`HostChoice::recent_key`]:
    /// ssh hosts and `wsl:<distro>`).
    pub recent_hosts: Vec<String>,
    /// ssh hosts whose "Password login is on" tip got "Not now".
    pub password_tip_dismissed: Vec<String>,
    /// The machine's own name (its daemon's Welcome) for each host
    /// connected to before, by [`HostChoice::presence_key`]: what the host
    /// picker and the host lists show instead of the address.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub host_names: BTreeMap<String, String>,
    /// Hosts removed from the Connect screen ([`HostChoice::recent_key`]):
    /// `~/.ssh/config` aliases and WSL distros stay off the list until
    /// connected to (or added) again, or shown again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden_hosts: Vec<String>,
    /// Projects whose "each session uses about N GB" notice got ×
    /// ([`crate::logic::storage::dismiss_key`]: `host/project id`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub storage_notice_dismissed: Vec<String>,
    /// Push-to-talk in the chat composer: where speech becomes text.
    pub voice: vibe_voice::VoiceConfig,
    pub appearance: AppearanceSettings,
    pub terminal: TerminalSettings,
    pub sessions: SessionSettings,
    pub updates: UpdateSettings,
    pub usage: UsageSettings,
    pub system: SystemSettings,
    /// Set just before the app quits to install an update: the next
    /// launch connects straight back to this host (and clears it).
    pub resume_after_update: Option<HostChoice>,
    /// Key binding overrides: command id (`logic::keymap::Command::id`) →
    /// chord in gpui syntax ("ctrl-shift-p"); `""` unbinds. Commands not
    /// listed keep their default.
    pub keybindings: BTreeMap<String, String>,
    /// Keys this build doesn't know (written by a newer GUI): kept as they
    /// are, so saving never drops another version's settings.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Where an unparseable settings file is copied (`gui.json.bak`).
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

/// `<config dir>/vibe-ide/gui.json`; `None` when there is no config dir.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibe-ide").join("gui.json"))
}

/// User themes, next to the settings file: `<config dir>/vibe-ide/themes`
/// (`%APPDATA%\vibe-ide\themes` on Windows).
pub fn themes_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibe-ide").join("themes"))
}

impl Settings {
    /// Settings from `path`; defaults when the file is missing or invalid.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                // The next save replaces the file: keep the user's copy.
                let bak = backup_path(path);
                match std::fs::write(&bak, &bytes) {
                    Ok(()) => log::warn!(
                        "ignoring invalid settings {} ({e}); saved a copy as {}",
                        path.display(),
                        bak.display()
                    ),
                    Err(be) => log::warn!(
                        "ignoring invalid settings {} ({e}); no backup: {be}",
                        path.display()
                    ),
                }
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
    /// remote host or WSL distro moves to the front of the recent list.
    pub fn remember(&mut self, choice: &HostChoice) {
        if let Some(key) = choice.recent_key() {
            self.hidden_hosts.retain(|h| *h != key);
            self.recent_hosts.retain(|r| *r != key);
            self.recent_hosts.insert(0, key);
            self.recent_hosts.truncate(MAX_RECENT);
        }
        self.last_host = Some(choice.clone());
    }

    /// Add `host` (a `recent_hosts` entry) to the recent list without
    /// connecting (Settings → Connection → Add host): at the front, the
    /// oldest dropped past [`MAX_RECENT`]. A host already there keeps its
    /// place, and the last host is left alone. False when it was there.
    pub fn add_host(&mut self, host: &str) -> bool {
        self.hidden_hosts.retain(|h| h != host);
        if self.recent_hosts.iter().any(|h| h == host) {
            return false;
        }
        self.recent_hosts.insert(0, host.to_string());
        self.recent_hosts.truncate(MAX_RECENT);
        true
    }

    /// Drop `host` (a `recent_hosts` entry) from the recent list (and as
    /// the last host).
    pub fn forget_host(&mut self, host: &str) {
        self.recent_hosts.retain(|h| h != host);
        self.password_tip_dismissed.retain(|h| h != host);
        self.host_names.remove(host);
        if self.last_host == Some(HostChoice::from_recent(host)) {
            self.last_host = None;
        }
    }

    /// Remove `host` (a `recent_hosts` entry) from the Connect screen:
    /// forgotten, and hidden too when `listed` (it also comes from
    /// `~/.ssh/config` or is an installed WSL distro).
    pub fn remove_from_picker(&mut self, host: &str, listed: bool) {
        self.forget_host(host);
        if listed && !self.hidden_hosts.iter().any(|h| h == host) {
            self.hidden_hosts.push(host.to_string());
        }
    }

    /// Record the name `choice`'s machine gives itself. False when it was
    /// known already (nothing to save). WSL distros are left out: they
    /// carry the Windows PC's name, and the distro name says more.
    pub fn record_host_name(&mut self, choice: &HostChoice, name: &str) -> bool {
        if !self.is_new_host_name(choice, name) {
            return false;
        }
        self.host_names
            .insert(choice.presence_key(), name.trim().to_string());
        true
    }

    /// Whether [`record_host_name`](Self::record_host_name) would change
    /// anything (so a reconnect doesn't rewrite the file).
    pub fn is_new_host_name(&self, choice: &HostChoice, name: &str) -> bool {
        let name = name.trim();
        !name.is_empty()
            && !matches!(choice, HostChoice::Wsl(_))
            && self
                .host_names
                .get(&choice.presence_key())
                .map(String::as_str)
                != Some(name)
    }

    /// The machine name recorded for `choice`, when it differs from the
    /// address typed for it.
    pub fn host_name(&self, choice: &HostChoice) -> Option<&str> {
        let key = choice.presence_key();
        self.host_names
            .get(&key)
            .map(String::as_str)
            .filter(|n| !matches!(choice, HostChoice::Remote(h) if h == n))
    }

    /// What to call `choice`: its machine name once connected to, else
    /// [`HostChoice::label`] (the address, "This computer", "WSL: …").
    pub fn host_label(&self, choice: &HostChoice) -> String {
        self.host_name(choice)
            .map_or_else(|| choice.label(), str::to_string)
    }

    /// "Not now" on `host`'s "Password login is on" tip: it stays hidden
    /// for that host (until it is forgotten).
    pub fn dismiss_password_tip(&mut self, host: &str) {
        if !self.password_tip_dismissed(host) {
            self.password_tip_dismissed.push(host.to_string());
        }
    }

    pub fn password_tip_dismissed(&self, host: &str) -> bool {
        self.password_tip_dismissed.iter().any(|h| h == host)
    }

    /// × on a project's disk cost notice (`key`: see
    /// [`crate::logic::storage::dismiss_key`]): it stays hidden.
    pub fn dismiss_storage_notice(&mut self, key: &str) {
        if !self.storage_notice_dismissed(key) {
            self.storage_notice_dismissed.push(key.to_string());
        }
    }

    pub fn storage_notice_dismissed(&self, key: &str) -> bool {
        self.storage_notice_dismissed.iter().any(|k| k == key)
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
        // The broken file is kept next to it before anything overwrites it.
        let bak = dir.path().join("gui.json.bak");
        assert_eq!(backup_path(&p), bak);
        assert_eq!(std::fs::read(&bak).unwrap(), b"{ not json");
        Settings::update_at(&p, |s| s.diff_layout = DiffLayout::Unified).unwrap();
        assert_eq!(std::fs::read(&bak).unwrap(), b"{ not json");
        assert_eq!(Settings::load_from(&p).diff_layout, DiffLayout::Unified);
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
        // Missing: the default (local Whisper).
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
    fn older_files_migrate_to_defaults() {
        // A Phase 5 file: no appearance / terminal / sessions / keybindings.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        std::fs::write(
            &p,
            br#"{"diff_layout": "unified", "recent_hosts": ["box"], "voice": {"language": "en"}}"#,
        )
        .unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.diff_layout, DiffLayout::Unified);
        assert_eq!(s.appearance, AppearanceSettings::default());
        assert_eq!(s.appearance.theme, ThemePref::Dark);
        assert_eq!(s.terminal.font_size, 14.0);
        assert_eq!(s.terminal.scrollback, 5_000);
        assert_eq!(s.sessions.legacy_notify_done, None);
        assert!(s.keybindings.is_empty());
        // Partly filled sections keep their other defaults.
        std::fs::write(
            &p,
            br#"{"terminal": {"font_size": 16}, "sessions": {"default_view": "chat"}}"#,
        )
        .unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.terminal.font_size, 16.0);
        assert_eq!(s.terminal.line_height, 1.0);
        assert_eq!(s.sessions.default_view, DefaultView::Chat);
        assert!(s.sessions.request_attention);
    }

    #[test]
    fn unknown_keys_inside_sections_survive() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        std::fs::write(
            &p,
            br#"{"appearance": {"theme": "light", "accent": "teal"},
                 "terminal": {"ligatures": true},
                 "sessions": {"sound": "chime"},
                 "keybindings": {"OpenFile": "", "FutureCommand": "ctrl-q"},
                 "agents": [{"name": "gemini"}]}"#,
        )
        .unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.appearance.theme, ThemePref::Light);
        Settings::update_at(&p, |s| s.terminal.cursor_blink = true).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["appearance"]["accent"], "teal", "{v}");
        assert_eq!(v["terminal"]["ligatures"], true, "{v}");
        assert_eq!(v["terminal"]["cursor_blink"], true, "{v}");
        assert_eq!(v["sessions"]["sound"], "chime", "{v}");
        assert_eq!(v["keybindings"]["FutureCommand"], "ctrl-q", "{v}");
        assert_eq!(v["keybindings"]["OpenFile"], "", "{v}");
        assert_eq!(v["agents"][0]["name"], "gemini", "{v}");
    }

    #[test]
    fn retired_notify_toggles_are_kept_for_the_migration() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        std::fs::write(
            &p,
            br#"{"sessions": {"notify_done": false, "notify_input": true}}"#,
        )
        .unwrap();
        let mut s = Settings::load_from(&p);
        assert_eq!(s.sessions.legacy_notify_done, Some(false));
        assert_eq!(s.sessions.legacy_notify_input, Some(true));
        s.sessions.notify_migrated.push("devbox".into());
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["sessions"]["notify_done"], false, "{v}");
        assert_eq!(v["sessions"]["notify_migrated"][0], "devbox", "{v}");
        // A file that never had them doesn't grow them.
        let v = serde_json::to_value(Settings::default()).unwrap();
        assert!(v["sessions"].get("notify_done").is_none(), "{v}");
        assert!(v["sessions"].get("notify_migrated").is_none(), "{v}");
    }

    #[test]
    fn invalid_section_values_fall_back() {
        // A wrong type in one section drops the whole file to defaults
        // (serde), but out-of-range numbers are clamped where they're used.
        let a = AppearanceSettings {
            ui_font_size: 99.0,
            ..Default::default()
        };
        assert_eq!(a.ui_font_size(), 20.0);
        let a = AppearanceSettings {
            ui_font_size: f32::NAN,
            ..Default::default()
        };
        assert_eq!(a.ui_font_size(), DEFAULT_UI_FONT_SIZE);
        assert_eq!(clamp_or(1.0, 12.0..=20.0, 16.0), 12.0);
    }

    #[test]
    fn theme_pref_resolves() {
        assert!(ThemePref::Dark.is_dark(false));
        assert!(!ThemePref::Light.is_dark(true));
        assert!(ThemePref::System.is_dark(true));
        assert!(!ThemePref::System.is_dark(false));
    }

    fn appearance(json: &str) -> AppearanceSettings {
        let s: Settings = serde_json::from_str(json).unwrap();
        s.appearance
    }

    #[test]
    fn older_theme_values_pick_the_matching_theme() {
        use crate::themes::{VIBE_DARK, VIBE_LIGHT};
        let a = appearance(r#"{"appearance": {"theme": "dark"}}"#);
        assert_eq!(a.theme_name(false), VIBE_DARK);
        assert!(!a.follows_system());
        let a = appearance(r#"{"appearance": {"theme": "light"}}"#);
        assert_eq!(a.theme_name(true), VIBE_LIGHT);
        let a = appearance(r#"{"appearance": {"theme": "system"}}"#);
        assert!(a.follows_system());
        assert_eq!(a.theme_name(true), VIBE_DARK);
        assert_eq!(a.theme_name(false), VIBE_LIGHT);
        assert_eq!(appearance("{}").theme_name(false), VIBE_DARK);
    }

    #[test]
    fn named_themes_stay_readable_by_older_guis() {
        let mut a = AppearanceSettings::default();
        a.set_theme(Some("Monokai Pro"), true);
        assert_eq!(a.theme_name(false), "Monokai Pro");
        let v = serde_json::to_value(&a).unwrap();
        // An older GUI reads "dark" (and keeps the name as an unknown key).
        assert_eq!(v["theme"], "dark", "{v}");
        assert_eq!(v["theme_name"], "Monokai Pro", "{v}");
        assert_eq!(serde_json::from_value::<AppearanceSettings>(v).unwrap(), a);
        a.set_theme(Some("Solarized Light"), false);
        assert_eq!(a.theme, ThemePref::Light);
        // The built-ins and System are written the old way.
        a.set_theme(Some(crate::themes::VIBE_LIGHT), false);
        assert_eq!((a.theme, a.theme_name.as_deref()), (ThemePref::Light, None));
        a.set_theme(None, true);
        assert_eq!(
            (a.theme, a.theme_name.as_deref()),
            (ThemePref::System, None)
        );
        let v = serde_json::to_value(&a).unwrap();
        assert!(v.get("theme_name").is_none(), "{v}");
        // System wins over a name an older GUI left behind.
        let a = appearance(r#"{"appearance": {"theme": "system", "theme_name": "Monokai Pro"}}"#);
        assert_eq!(a.theme_name(true), crate::themes::VIBE_DARK);
    }

    #[test]
    fn system_settings_default_on() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.system.show_pill);
        let s: Settings = serde_json::from_str(r#"{"system": {}}"#).unwrap();
        assert!(s.system.show_pill, "missing keys default");
        let s: Settings = serde_json::from_str(r#"{"system": {"show_pill": false}}"#).unwrap();
        assert!(!s.system.show_pill);
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn usage_settings_default_and_round_trip() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.usage.show_pill);
        assert_eq!(s.usage.plan_monthly_usd, None);
        let s: Settings = serde_json::from_str(
            r#"{"usage": {"plan_name": "Max 20x", "plan_monthly_usd": 200.0}}"#,
        )
        .unwrap();
        assert_eq!(s.usage.plan_name, "Max 20x");
        assert_eq!(s.usage.plan_monthly_usd, Some(200.0));
        assert!(s.usage.show_pill, "missing keys default");
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn wsl_distros_are_remembered_as_prefixed_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        let wsl = HostChoice::Wsl("Ubuntu-24.04".into());
        Settings::update_at(&p, |s| {
            s.remember(&HostChoice::Remote("box".into()));
            s.remember(&wsl);
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        // The shape older GUIs read: a remote host named `wsl:<distro>`.
        assert_eq!(
            v["recent_hosts"],
            serde_json::json!(["wsl:Ubuntu-24.04", "box"])
        );
        assert_eq!(
            v["last_host"],
            serde_json::json!({"kind": "remote", "host": "wsl:Ubuntu-24.04"})
        );
        let s = Settings::load_from(&p);
        assert_eq!(s.last_host, Some(wsl.clone()));
        assert_eq!(HostChoice::from_recent(&s.recent_hosts[0]), wsl);
        assert_eq!(
            HostChoice::from_recent("box"),
            HostChoice::Remote("box".into())
        );
        assert_eq!(wsl.label(), "WSL: Ubuntu-24.04");
        // Old files still load as they were.
        std::fs::write(
            &p,
            br#"{"last_host": {"kind": "remote", "host": "devbox"}, "recent_hosts": ["devbox"]}"#,
        )
        .unwrap();
        let s = Settings::load_from(&p);
        assert_eq!(s.last_host, Some(HostChoice::Remote("devbox".into())));
        std::fs::write(&p, br#"{"last_host": {"kind": "local"}}"#).unwrap();
        assert_eq!(Settings::load_from(&p).last_host, Some(HostChoice::Local));
        // Forgetting the distro clears it as the last host too.
        let mut s = Settings::default();
        s.remember(&wsl);
        s.forget_host("wsl:Ubuntu-24.04");
        assert!(s.recent_hosts.is_empty());
        assert_eq!(s.last_host, None);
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
        s.remember(&HostChoice::Remote("h9".into()));
        s.forget_host("h9");
        assert!(!s.recent_hosts.contains(&"h9".to_string()));
        assert_eq!(s.last_host, None);
        s.forget_host("h5");
        assert_eq!(s.recent_hosts[0], "h8");
    }

    #[test]
    fn add_host_puts_new_hosts_first_without_connecting() {
        let mut s = Settings::default();
        s.remember(&HostChoice::Remote("old".into()));
        assert!(s.add_host("me@new"));
        assert_eq!(s.recent_hosts, ["me@new", "old"]);
        // Not the last host: nothing connected to it.
        assert_eq!(s.last_host, Some(HostChoice::Remote("old".into())));

        // Already there: it keeps its place.
        assert!(!s.add_host("old"));
        assert_eq!(s.recent_hosts, ["me@new", "old"]);

        // Capped like remember: the oldest goes.
        for i in 0..MAX_RECENT {
            s.add_host(&format!("h{i}"));
        }
        assert_eq!(s.recent_hosts.len(), MAX_RECENT);
        assert_eq!(s.recent_hosts[0], format!("h{}", MAX_RECENT - 1));
        assert!(!s.recent_hosts.contains(&"old".to_string()));
        assert_eq!(s.last_host, Some(HostChoice::Remote("old".into())));

        // Saved and read back like any recent host.
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.recent_hosts, s.recent_hosts);
    }

    #[test]
    fn password_tip_is_dismissed_per_host() {
        let mut s = Settings::default();
        s.remember(&HostChoice::Remote("box".into()));
        assert!(!s.password_tip_dismissed("box"));
        s.dismiss_password_tip("box");
        s.dismiss_password_tip("box");
        assert!(s.password_tip_dismissed("box"));
        assert!(!s.password_tip_dismissed("other"));
        assert_eq!(s.password_tip_dismissed, ["box"]);
        // Saved and read back.
        let text = serde_json::to_string(&s).unwrap();
        assert!(
            text.contains(r#""password_tip_dismissed":["box"]"#),
            "{text}"
        );
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert!(back.password_tip_dismissed("box"));
        // Forgetting the host forgets the dismissal too.
        s.forget_host("box");
        assert!(!s.password_tip_dismissed("box"));
    }

    #[test]
    fn storage_notice_is_dismissed_per_project_and_saved() {
        let mut s = Settings::default();
        // Not written while empty.
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("storage_notice_dismissed"), "{text}");
        s.dismiss_storage_notice("box/my-app");
        s.dismiss_storage_notice("box/my-app");
        assert_eq!(s.storage_notice_dismissed, ["box/my-app"]);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(back.storage_notice_dismissed("box/my-app"));
        assert!(!back.storage_notice_dismissed("box/other"));
    }

    #[test]
    fn host_names_replace_addresses_once_connected() {
        let mut s = Settings::default();
        let server = HostChoice::Remote("jester.net".into());
        let lan = HostChoice::Remote("192.168.1.13".into());
        assert_eq!(s.host_label(&server), "jester.net");
        assert_eq!(s.host_label(&HostChoice::Local), "This computer");
        assert!(s.record_host_name(&server, "ns1009340"));
        assert!(!s.record_host_name(&server, "ns1009340"));
        assert!(s.record_host_name(&HostChoice::Local, "BigRig"));
        assert!(!s.record_host_name(&lan, " "));
        // WSL distros keep their distro name.
        let wsl = HostChoice::Wsl("Ubuntu".into());
        assert!(!s.record_host_name(&wsl, "BigRig"));
        assert_eq!(s.host_label(&server), "ns1009340");
        assert_eq!(s.host_label(&HostChoice::Local), "BigRig");
        assert_eq!(s.host_label(&lan), "192.168.1.13");
        assert_eq!(s.host_label(&wsl), "WSL: Ubuntu");
        // A name that is just the address adds nothing.
        let named = HostChoice::Remote("devbox".into());
        s.record_host_name(&named, "devbox");
        assert_eq!(s.host_name(&named), None);
        // Saved and read back; forgetting the host forgets its name.
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.host_names, s.host_names);
        s.forget_host("jester.net");
        assert_eq!(s.host_label(&server), "jester.net");
    }

    #[test]
    fn removed_hosts_stay_hidden_until_used_again() {
        let mut s = Settings::default();
        s.remember(&HostChoice::Remote("old".into()));
        s.remember(&HostChoice::Remote("cfg".into()));
        s.remove_from_picker("old", false);
        s.remove_from_picker("cfg", true);
        s.remove_from_picker("cfg", true);
        assert!(s.recent_hosts.is_empty());
        assert_eq!(s.last_host, None);
        assert_eq!(s.hidden_hosts, ["cfg"]);
        // Connecting (or adding it) brings it back.
        s.remember(&HostChoice::Remote("cfg".into()));
        assert!(s.hidden_hosts.is_empty());
        s.remove_from_picker("cfg", true);
        s.add_host("cfg");
        assert!(s.hidden_hosts.is_empty());
        // Empty lists are not written.
        let text = serde_json::to_string(&Settings::default()).unwrap();
        assert!(
            !text.contains("hidden_hosts") && !text.contains("host_names"),
            "{text}"
        );
    }
}
