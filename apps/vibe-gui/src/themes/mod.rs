//! Themes: one JSON file per theme drives the whole app. A file is a
//! gpui-component (Zed-style) theme set: `colors` for the UI chrome,
//! `highlight` for the editor's syntax colors, plus a `"vibe"` block for
//! the diff view and the terminal ([`colors`]).
//!
//! - Built in (embedded): Vibe Dark and Vibe Light (the look before
//!   themes), Monokai Pro (Classic).
//! - User themes: every `*.json` in [`crate::settings::themes_dir`],
//!   loaded and watched through gpui-component's `ThemeRegistry`. A user
//!   theme named like a built-in one replaces it.
//!
//! [`Themes`] is the catalog (a gpui global); [`apply`] shows one theme,
//! falling back to Vibe Dark for a name that isn't installed.

pub mod colors;

use std::path::Path;
use std::rc::Rc;

use gpui::{App, Global, SharedString};
use gpui_component::{Theme, ThemeConfig, ThemeRegistry, ThemeSet};

pub use colors::ThemeColors;

pub const VIBE_DARK: &str = "Vibe Dark";
pub const VIBE_LIGHT: &str = "Vibe Light";

/// The embedded theme files, in list order.
const BUILTIN: [&str; 3] = [
    include_str!("../../assets/themes/vibe-dark.json"),
    include_str!("../../assets/themes/vibe-light.json"),
    include_str!("../../assets/themes/monokai-pro.json"),
];

/// One installed theme.
#[derive(Debug, Clone)]
pub struct ThemeEntry {
    pub name: SharedString,
    pub dark: bool,
    /// UI chrome and syntax colors.
    pub config: Rc<ThemeConfig>,
    /// Diff and terminal colors.
    pub colors: ThemeColors,
    /// Shipped with the app (not from the themes folder).
    pub builtin: bool,
}

/// The themes of one theme file, in file order.
pub fn parse(json: &str) -> anyhow::Result<Vec<(ThemeConfig, ThemeColors)>> {
    let set: ThemeSet = serde_json::from_str(json)?;
    let raw: serde_json::Value = serde_json::from_str(json)?;
    let raw = raw["themes"].as_array().cloned().unwrap_or_default();
    Ok(set
        .themes
        .into_iter()
        .zip(raw)
        .map(|(config, raw)| {
            let colors = colors::resolve(&raw, config.mode.is_dark());
            (config, colors)
        })
        .collect())
}

/// The installed themes: built-ins first, then the user's by name.
#[derive(Debug, Clone)]
pub struct Themes {
    entries: Vec<ThemeEntry>,
    /// Theme files in the themes folder that didn't load: (file, why).
    failed: Vec<(String, SharedString)>,
    /// Shown instead of the setting while "Theme: Switch…" is open.
    preview: Option<SharedString>,
}

impl Global for Themes {}

impl Themes {
    /// The built-in themes only.
    pub fn builtin() -> Self {
        let mut entries: Vec<ThemeEntry> = Vec::new();
        for json in BUILTIN {
            let themes = parse(json).expect("built-in themes parse");
            entries.extend(themes.into_iter().map(|(c, colors)| entry(c, colors, true)));
        }
        let mut t = Self {
            entries,
            failed: Vec::new(),
            preview: None,
        };
        t.fill_highlights();
        t
    }

    pub fn entries(&self) -> &[ThemeEntry] {
        &self.entries
    }

    pub fn failed(&self) -> &[(String, SharedString)] {
        &self.failed
    }

    pub fn get(&self, name: &str) -> Option<&ThemeEntry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// The theme `name`, or Vibe Dark when it isn't installed.
    pub fn resolve(&self, name: &str) -> &ThemeEntry {
        self.get(name)
            .or_else(|| self.get(VIBE_DARK))
            .unwrap_or(&self.entries[0])
    }

    /// Add (or replace, by name) themes from the themes folder.
    fn add_user(&mut self, themes: Vec<(ThemeConfig, ThemeColors)>) {
        for (config, colors) in themes {
            let e = entry(config, colors, false);
            match self.entries.iter_mut().find(|x| x.name == e.name) {
                // The first user file of a name wins over later ones.
                Some(x) if !x.builtin => {}
                Some(x) => *x = e,
                None => self.entries.push(e),
            }
        }
    }

    /// Built-ins first (in [`BUILTIN`] order), then by name.
    fn sort(&mut self) {
        let order = |name: &str| {
            [VIBE_DARK, VIBE_LIGHT]
                .iter()
                .position(|n| *n == name)
                .unwrap_or(2)
        };
        self.entries.sort_by(|a, b| {
            order(&a.name)
                .cmp(&order(&b.name))
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
    }

    /// A theme without `highlight` would keep the previous theme's syntax
    /// colors (gpui-component leaves them alone): give it Vibe Dark's or
    /// Vibe Light's.
    fn fill_highlights(&mut self) {
        let fallback = |dark: bool| {
            let name = if dark { VIBE_DARK } else { VIBE_LIGHT };
            self.entries
                .iter()
                .find(|e| e.builtin && e.name == name)
                .and_then(|e| e.config.highlight.clone())
        };
        let fills: Vec<_> = self
            .entries
            .iter()
            .map(|e| {
                e.config
                    .highlight
                    .is_none()
                    .then(|| fallback(e.dark))
                    .flatten()
            })
            .collect();
        for (e, fill) in self.entries.iter_mut().zip(fills) {
            if let Some(h) = fill {
                let mut config = (*e.config).clone();
                config.highlight = Some(h);
                e.config = Rc::new(config);
            }
        }
    }
}

fn entry(config: ThemeConfig, colors: ThemeColors, builtin: bool) -> ThemeEntry {
    ThemeEntry {
        name: config.name.clone(),
        dark: config.mode.is_dark(),
        config: Rc::new(config),
        colors,
        builtin,
    }
}

/// The catalog (the built-ins before [`init`], e.g. in previews).
pub fn get(cx: &App) -> &Themes {
    thread_local! {
        static BUILTIN_THEMES: &'static Themes = Box::leak(Box::new(Themes::builtin()));
    }
    cx.try_global::<Themes>()
        .unwrap_or_else(|| BUILTIN_THEMES.with(|t| *t))
}

/// Install the built-in themes (idempotent). Call before applying one.
pub fn init(cx: &mut App) {
    if !cx.has_global::<Themes>() {
        cx.set_global(Themes::builtin());
    }
}

/// Load the user's themes folder and follow its changes: a theme file
/// added, edited or removed shows up in the list (and on screen, if it's
/// the active one) right away.
pub fn watch_user_dir(cx: &mut App) {
    init(cx);
    let Some(dir) = crate::settings::themes_dir() else {
        return;
    };
    cx.observe_global::<ThemeRegistry>(reload).detach();
    if let Err(e) = ThemeRegistry::watch_dir(dir.clone(), cx, reload) {
        log::warn!("themes: cannot watch {}: {e}", dir.display());
    }
}

/// Rebuild the catalog from the built-ins and the registry's theme files.
fn reload(cx: &mut App) {
    let registry = ThemeRegistry::global(cx);
    let mut files: Vec<&Path> = registry
        .themes()
        .keys()
        .filter_map(|name| registry.theme_path(name))
        .collect();
    files.sort();
    files.dedup();
    let mut themes = Themes::builtin();
    themes.preview = get(cx).preview.clone();
    for path in files {
        let loaded = std::fs::read_to_string(path)
            .map_err(anyhow::Error::from)
            .and_then(|json| parse(&json));
        match loaded {
            Ok(t) => themes.add_user(t),
            Err(e) => themes.failed.push((file_name(path), e.to_string().into())),
        }
    }
    for f in registry.failed_files() {
        themes.failed.push((file_name(&f.path), f.message.clone()));
    }
    themes.sort();
    themes.fill_highlights();
    let changed = themes.entries.len() != get(cx).entries.len()
        || themes.failed != get(cx).failed
        || themes
            .entries
            .iter()
            .zip(&get(cx).entries)
            .any(|(a, b)| a.name != b.name || a.colors != b.colors || !same_config(a, b));
    if changed {
        log::info!("themes: {} installed", themes.entries.len());
        cx.set_global(themes);
        crate::app_settings::apply_theme(None, cx);
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Same theme file contents (configs are compared as JSON: the user may
/// have just saved an edit).
fn same_config(a: &ThemeEntry, b: &ThemeEntry) -> bool {
    Rc::ptr_eq(&a.config, &b.config)
        || serde_json::to_value(&*a.config).ok() == serde_json::to_value(&*b.config).ok()
}

/// Preview `name` without saving it (`None`: back to the setting).
pub fn set_preview(name: Option<SharedString>, cx: &mut App) {
    init(cx);
    cx.global_mut::<Themes>().preview = name;
    crate::app_settings::apply_theme(None, cx);
}

/// The theme being previewed, if any.
pub fn preview(cx: &App) -> Option<SharedString> {
    get(cx).preview.clone()
}

/// Show the theme `name` (Vibe Dark if it isn't installed): the UI, the
/// editor, the diff view and the terminal.
pub fn apply(name: &str, cx: &mut App) {
    init(cx);
    let e = get(cx).resolve(name).clone();
    if e.name != name {
        log::warn!("theme {name:?} is not installed; showing {}", e.name);
    }
    let shown = {
        let t = Theme::global(cx);
        let active = if t.is_dark() {
            &t.dark_theme
        } else {
            &t.light_theme
        };
        t.is_dark() == e.dark && Rc::ptr_eq(active, &e.config)
    };
    if !shown {
        Theme::update(cx, |t| t.apply_config(&e.config));
    }
    crate::diff_view::palette::set_current(e.colors.diff);
    crate::terminal::palette::set_current(e.colors.terminal, e.colors.selection);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff_view::palette as diff;
    use crate::terminal::palette as term;

    #[test]
    fn every_builtin_theme_parses_with_its_own_colors() {
        for json in BUILTIN {
            let themes = parse(json).unwrap();
            assert_eq!(themes.len(), 1);
            let (config, _) = &themes[0];
            assert!(config.highlight.is_some(), "{}", config.name);
            // Every color key is one the theme format reads (serde would
            // silently drop a misspelt one).
            let raw: serde_json::Value = serde_json::from_str(json).unwrap();
            let declared = raw["themes"][0]["colors"].as_object().unwrap();
            let parsed = serde_json::to_value(&config.colors).unwrap();
            for key in declared.keys() {
                assert!(!parsed[key.as_str()].is_null(), "{}: {key}", config.name);
            }
            // ...and every "vibe" key is one we read.
            let vibe = &raw["themes"][0]["vibe"];
            for key in vibe["terminal"].as_object().unwrap().keys() {
                let known = ["foreground", "background", "cursor", "selection"];
                assert!(
                    known.contains(&key.as_str()) || colors::ANSI_KEYS.contains(&key.as_str()),
                    "{}: terminal.{key}",
                    config.name
                );
            }
        }
        let t = Themes::builtin();
        let names: Vec<_> = t.entries().iter().map(|e| e.name.as_ref()).collect();
        assert_eq!(names, [VIBE_DARK, VIBE_LIGHT, "Monokai Pro"]);
        assert!(t.entries().iter().all(|e| e.builtin));
    }

    #[test]
    fn vibe_dark_and_light_keep_the_old_look() {
        let t = Themes::builtin();
        let dark = t.get(VIBE_DARK).unwrap();
        assert!(dark.dark);
        assert_eq!(dark.colors.diff, diff::DARK);
        assert_eq!(dark.colors.terminal, term::DARK);
        assert_eq!(dark.colors.selection, term::selection_bg(true));
        let light = t.get(VIBE_LIGHT).unwrap();
        assert!(!light.dark);
        assert_eq!(light.colors.diff, diff::LIGHT);
        assert_eq!(light.colors.terminal, term::LIGHT);
        assert_eq!(light.colors.selection, term::selection_bg(false));
    }

    #[test]
    fn monokai_pro_uses_its_palette() {
        let t = Themes::builtin();
        let m = t.get("Monokai Pro").unwrap();
        assert!(m.dark);
        let c = &m.colors;
        assert_eq!(c.terminal.background, term::hex(0x2d2a2e));
        assert_eq!(c.terminal.foreground, term::hex(0xfcfcfa));
        // keyword red, string yellow, comment gray, function green,
        // constant purple, type cyan, tag red, parameter orange.
        assert_eq!(
            c.diff.syn,
            [
                0xff6188ff, 0xffd866ff, 0x727072ff, 0xa9dc76ff, 0xab9df2ff, 0x78dce8ff, 0xff6188ff,
                0xfc9867ff
            ]
        );
        let readable = |fg: vibe_term::Rgb| term::contrast(fg, c.terminal.background);
        assert!(readable(c.terminal.foreground) >= 7.0);
        for i in (1..=6).chain(9..=14) {
            assert!(readable(c.terminal.ansi[i]) >= 3.0, "ansi {i}");
        }
        assert!(term::contrast(c.terminal.foreground, c.selection) >= 3.0);
    }

    #[test]
    fn unknown_names_fall_back_to_vibe_dark() {
        let t = Themes::builtin();
        assert_eq!(t.resolve("Monokai Pro").name, "Monokai Pro");
        assert_eq!(t.resolve("No Such Theme").name, VIBE_DARK);
        assert_eq!(t.resolve("").name, VIBE_DARK);
    }

    #[test]
    fn user_themes_join_the_list_and_can_replace_a_builtin() {
        let mut t = Themes::builtin();
        let user = r##"{"name": "Mine", "themes": [
            {"name": "Zenburn", "mode": "dark", "colors": {"background": "#3f3f3f"}},
            {"name": "Ayu Light", "mode": "light"},
            {"name": "Monokai Pro", "mode": "dark", "colors": {"background": "#000000"}}
        ]}"##;
        t.add_user(parse(user).unwrap());
        t.sort();
        t.fill_highlights();
        let names: Vec<_> = t.entries().iter().map(|e| e.name.as_ref()).collect();
        assert_eq!(
            names,
            [VIBE_DARK, VIBE_LIGHT, "Ayu Light", "Monokai Pro", "Zenburn"]
        );
        let m = t.get("Monokai Pro").unwrap();
        assert!(!m.builtin);
        assert_eq!(m.colors.terminal.background, term::hex(0x000000));
        // No highlight section: Vibe Light's syntax colors, not the
        // previous theme's.
        let ayu = t.get("Ayu Light").unwrap();
        assert_eq!(
            ayu.config.highlight,
            t.get(VIBE_LIGHT).unwrap().config.highlight
        );
        assert!(parse("{ not json").is_err());
    }
}
