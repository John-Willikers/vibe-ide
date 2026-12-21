//! The live settings: the loaded [`Settings`] as a gpui global, and the
//! one write path ([`change`]) that saves them and applies what changed
//! right away (theme, UI font size, key bindings; views read the rest
//! when they draw).

use std::sync::LazyLock;

use gpui::{App, Global, Window, px};
use gpui_component::{Theme, ThemeMode};

use crate::settings::Settings;

struct AppSettings(Settings);

impl Global for AppSettings {}

static DEFAULTS: LazyLock<Settings> = LazyLock::new(Settings::default);

/// The current settings (defaults before [`init`], e.g. in previews).
pub fn get(cx: &App) -> &Settings {
    cx.try_global::<AppSettings>().map_or(&*DEFAULTS, |s| &s.0)
}

/// Load the settings file and apply it. Call once, after
/// `gpui_component::init` and the other key binding setup.
pub fn init(cx: &mut App) {
    let mut settings = Settings::load();
    // Older GUIs saved the then-default OpenAI provider even for users who
    // never set voice up: without a key that can't work, so they get the
    // new default (local Whisper).
    if settings.voice.upgrade_legacy_default() {
        log::info!("voice: switching the unconfigured OpenAI default to local Whisper");
        let voice = settings.voice.clone();
        settings = Settings::update(|s| s.voice = voice);
    }
    init_with(settings, cx);
}

/// [`init`] with given settings (tests, previews).
pub fn init_with(settings: Settings, cx: &mut App) {
    cx.set_global(AppSettings(settings));
    apply_theme(None, cx);
    let keys = get(cx).keybindings.clone();
    crate::commands::apply(&keys, cx);
}

/// Change the settings: saved to disk (merged with the file, see
/// [`Settings::update`]) and applied.
pub fn change(cx: &mut App, f: impl FnOnce(&mut Settings)) {
    let before = get(cx).clone();
    let after = Settings::update(f);
    cx.set_global(AppSettings(after));
    let after = get(cx);
    let theme_changed = after.appearance != before.appearance;
    let keys_changed = after.keybindings != before.keybindings;
    let keys = after.keybindings.clone();
    if theme_changed {
        apply_theme(None, cx);
    }
    if keys_changed {
        crate::commands::apply(&keys, cx);
    }
    cx.refresh_windows();
}

/// Whether the UI is dark per the settings (`system_dark`: the OS
/// appearance, if known; else the app's).
pub fn wants_dark(system_dark: Option<bool>, cx: &App) -> bool {
    let system = system_dark.unwrap_or_else(|| ThemeMode::from(cx.window_appearance()).is_dark());
    get(cx).appearance.theme.is_dark(system)
}

/// Apply the theme and UI font size of the current settings.
pub fn apply_theme(system_dark: Option<bool>, cx: &mut App) {
    let dark = wants_dark(system_dark, cx);
    let size = get(cx).appearance.ui_font_size();
    let mode = if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    if !cx.has_global::<Theme>() || cx.theme_mode() != mode {
        Theme::change(mode, None, cx);
    }
    if Theme::global(cx).font_size != px(size) {
        Theme::update(cx, |t| t.font_size = px(size));
    }
    crate::diff_view::palette::set_dark(dark);
}

/// The OS appearance changed: follow it when the theme is "System".
pub fn on_appearance_changed(window: &mut Window, cx: &mut App) {
    let system_dark = ThemeMode::from(window.appearance()).is_dark();
    apply_theme(Some(system_dark), cx);
}

trait ThemeModeExt {
    fn theme_mode(&self) -> ThemeMode;
}

impl ThemeModeExt for App {
    fn theme_mode(&self) -> ThemeMode {
        Theme::global(self).mode
    }
}
