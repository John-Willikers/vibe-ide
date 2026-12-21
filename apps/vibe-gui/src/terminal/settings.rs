//! Terminal settings: the settings file's `terminal` section, with the
//! environment variables still taking precedence (`VIBE_TERM_FONT`,
//! `VIBE_TERM_FONT_SIZE`, `VIBE_TERM_SCROLLBACK`).

use crate::settings::{CursorStyle, TerminalSettings, clamp_or};

/// Default lines of client-side scrollback.
pub const DEFAULT_SCROLLBACK: usize = 5_000;
/// Upper bound for `VIBE_TERM_SCROLLBACK` (memory grows with it).
pub const MAX_SCROLLBACK: usize = 100_000;
/// Font size bounds (px).
pub const FONT_SIZES: std::ops::RangeInclusive<f32> = 6.0..=72.0;
/// Line height bounds (× the natural height).
pub const LINE_HEIGHTS: std::ops::RangeInclusive<f32> = 1.0..=2.0;

/// Scrollback lines from a `VIBE_TERM_SCROLLBACK` value: a number up to
/// [`MAX_SCROLLBACK`] (0 disables scrollback), else the default.
pub fn scrollback_from_env(value: Option<&str>) -> usize {
    parse_scrollback(value).unwrap_or(DEFAULT_SCROLLBACK)
}

fn parse_scrollback(value: Option<&str>) -> Option<usize> {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.min(MAX_SCROLLBACK))
}

/// What a terminal uses, settings and environment combined.
#[derive(Debug, Clone, PartialEq)]
pub struct TermConfig {
    /// The wanted family (env first, then settings); `None`: automatic.
    pub family: Option<String>,
    pub font_size: f32,
    pub line_height: f32,
    pub scrollback: usize,
    pub cursor_style: CursorStyle,
    pub cursor_blink: bool,
    pub copy_on_select: bool,
}

/// Settings overridden by the environment (`env` looks a variable up).
pub fn resolve(s: &TerminalSettings, env: impl Fn(&str) -> Option<String>) -> TermConfig {
    let family = env("VIBE_TERM_FONT")
        .filter(|f| !f.trim().is_empty())
        .or_else(|| s.font_family.clone().filter(|f| !f.trim().is_empty()));
    let font_size = env("VIBE_TERM_FONT_SIZE")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| FONT_SIZES.contains(v))
        .unwrap_or_else(|| clamp_or(s.font_size, FONT_SIZES, super::font::DEFAULT_SIZE));
    let scrollback = parse_scrollback(env("VIBE_TERM_SCROLLBACK").as_deref())
        .unwrap_or_else(|| s.scrollback.min(MAX_SCROLLBACK));
    TermConfig {
        family,
        font_size,
        line_height: clamp_or(s.line_height, LINE_HEIGHTS, 1.0),
        scrollback,
        cursor_style: s.cursor_style,
        cursor_blink: s.cursor_blink,
        copy_on_select: s.copy_on_select,
    }
}

/// Which settings an environment variable overrides (for the settings UI).
pub fn env_overrides(env: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    [
        "VIBE_TERM_FONT",
        "VIBE_TERM_FONT_SIZE",
        "VIBE_TERM_SCROLLBACK",
    ]
    .into_iter()
    .filter_map(|k| env(k).filter(|v| !v.trim().is_empty()).map(|v| (k, v)))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollback_env() {
        assert_eq!(scrollback_from_env(None), 5_000);
        assert_eq!(scrollback_from_env(Some(" 20000 ")), 20_000);
        assert_eq!(scrollback_from_env(Some("0")), 0);
        assert_eq!(scrollback_from_env(Some("999999999")), MAX_SCROLLBACK);
        assert_eq!(scrollback_from_env(Some("lots")), 5_000);
        assert_eq!(scrollback_from_env(Some("-1")), 5_000);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn settings_apply_without_env() {
        let s = TerminalSettings {
            font_family: Some("Fira Code".into()),
            font_size: 16.0,
            line_height: 1.3,
            scrollback: 20_000,
            cursor_style: CursorStyle::Bar,
            cursor_blink: true,
            copy_on_select: true,
            ..Default::default()
        };
        let c = resolve(&s, no_env);
        assert_eq!(c.family.as_deref(), Some("Fira Code"));
        assert_eq!(
            (c.font_size, c.line_height, c.scrollback),
            (16.0, 1.3, 20_000)
        );
        assert_eq!(c.cursor_style, CursorStyle::Bar);
        assert!(c.cursor_blink && c.copy_on_select);
        let d = resolve(&TerminalSettings::default(), no_env);
        assert_eq!(d.family, None);
        assert_eq!((d.font_size, d.scrollback), (14.0, 5_000));
    }

    #[test]
    fn env_wins_and_bad_values_are_clamped() {
        let s = TerminalSettings {
            font_family: Some("Fira Code".into()),
            font_size: 300.0,
            line_height: 0.2,
            scrollback: usize::MAX,
            ..Default::default()
        };
        let c = resolve(&s, no_env);
        assert_eq!((c.font_size, c.line_height), (72.0, 1.0));
        assert_eq!(c.scrollback, MAX_SCROLLBACK);
        let env = |k: &str| match k {
            "VIBE_TERM_FONT" => Some("Iosevka".to_string()),
            "VIBE_TERM_FONT_SIZE" => Some("18".to_string()),
            "VIBE_TERM_SCROLLBACK" => Some("100".to_string()),
            _ => None,
        };
        let c = resolve(&s, env);
        assert_eq!(c.family.as_deref(), Some("Iosevka"));
        assert_eq!((c.font_size, c.scrollback), (18.0, 100));
        assert_eq!(env_overrides(env).len(), 3);
        // An invalid env value falls back to the settings.
        let bad = |k: &str| (k == "VIBE_TERM_FONT_SIZE").then(|| "huge".to_string());
        assert_eq!(resolve(&TerminalSettings::default(), bad).font_size, 14.0);
        assert!(env_overrides(no_env).is_empty());
    }
}
