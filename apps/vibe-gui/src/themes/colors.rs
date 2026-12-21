//! The `"vibe"` block of a theme: the colors gpui-component's theme format
//! has no place for (the diff view, the terminal). Everything in it is
//! optional; what's missing comes from the theme's own colors (`colors`,
//! `highlight`) and then from the built-in dark or light palettes.
//!
//! ```json
//! "vibe": {
//!   "diff": {
//!     "fg": "#fcfcfa", "muted": "#939293", "link": "#78dce8",
//!     "added_bg": "#a9dc7626", "added_gutter": "…", "added_emphasis": "…",
//!     "added_sign": "…", "removed_bg": "…", "removed_gutter": "…",
//!     "removed_emphasis": "…", "removed_sign": "…", "hunk_bg": "…",
//!     "hunk_fg": "…", "hunk_hover_bg": "…", "filler_bg": "…",
//!     "syntax": { "keyword": "…", "string": "…", "comment": "…",
//!                 "function": "…", "constant": "…", "type": "…",
//!                 "tag": "…", "variable": "…" }
//!   },
//!   "terminal": {
//!     "foreground": "…", "background": "…", "cursor": "…", "selection": "…",
//!     "black": "…", "red": "…", "green": "…", "yellow": "…", "blue": "…",
//!     "magenta": "…", "cyan": "…", "white": "…", "bright_black": "…", …
//!     "bright_white": "…"
//!   }
//! }
//! ```
//!
//! Colors are anything the theme format takes (`#rgb`, `#rrggbb`,
//! `#rrggbbaa`, `blue-500`, `neutral-800/60`). Terminal colors are opaque:
//! a translucent one is blended over the terminal background.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;
use vibe_term::{Palette, Rgb};

use crate::diff_view::palette::{self as diff, DiffPalette};
use crate::terminal::palette as term;

/// The 16 ANSI color keys, in palette order.
pub const ANSI_KEYS: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "bright_black",
    "bright_red",
    "bright_green",
    "bright_yellow",
    "bright_blue",
    "bright_magenta",
    "bright_cyan",
    "bright_white",
];

/// Diff palette syntax slots ([`DiffPalette::syn`] order) and the
/// `highlight.syntax` keys a theme without them is read from.
const SYNTAX_KEYS: [(&str, &[&str]); 8] = [
    ("keyword", &["keyword"]),
    ("string", &["string"]),
    ("comment", &["comment"]),
    ("function", &["function"]),
    ("constant", &["constant", "number"]),
    ("type", &["type"]),
    ("tag", &["tag"]),
    ("variable", &["variable.parameter", "variable"]),
];

/// What a theme brings beyond the UI chrome and the editor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeColors {
    pub diff: DiffPalette,
    pub terminal: Palette,
    /// Behind selected terminal cells.
    pub selection: Rgb,
}

/// The `"vibe"` block as written (every color optional).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct VibeBlock {
    diff: BTreeMap<String, Value>,
    terminal: BTreeMap<String, String>,
}

/// A color string as `0xRRGGBBAA`.
pub fn parse_color(s: &str) -> Option<u32> {
    let c = gpui_component::try_parse_color(s).ok()?.to_rgb();
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    Some(ch(c.r) << 24 | ch(c.g) << 16 | ch(c.b) << 8 | ch(c.a))
}

/// `0xRRGGBBAA` over the opaque `bg`.
fn blend(c: u32, bg: Rgb) -> Rgb {
    let a = (c & 0xff) as f32 / 255.0;
    let mix = |fg: u32, bg: u8| (fg as f32 * a + bg as f32 * (1.0 - a)).round() as u8;
    Rgb {
        r: mix(c >> 24, bg.r),
        g: mix((c >> 16) & 0xff, bg.g),
        b: mix((c >> 8) & 0xff, bg.b),
    }
}

/// The colors of one theme object (an entry of a theme file's `themes`).
pub fn resolve(theme: &Value, dark: bool) -> ThemeColors {
    let block: VibeBlock = theme
        .get("vibe")
        .and_then(|v| match serde_json::from_value(v.clone()) {
            Ok(b) => Some(b),
            Err(e) => {
                log::warn!("theme {}: ignoring its \"vibe\" block: {e}", theme["name"]);
                None
            }
        })
        .unwrap_or_default();
    let ui = |key: &str| theme["colors"][key].as_str().and_then(parse_color);
    let hl = |key: &str| theme["highlight"][key].as_str().and_then(parse_color);
    let syntax = |key: &str| {
        theme["highlight"]["syntax"][key]["color"]
            .as_str()
            .and_then(parse_color)
    };
    let editor_fg = hl("editor.foreground").or_else(|| ui("foreground"));
    let editor_bg = hl("editor.background").or_else(|| ui("background"));

    // Diff: the block, else the theme's editor colors, else the fallback.
    let mut d = *diff::for_theme(dark);
    let given = |key: &str| block.diff.get(key)?.as_str().and_then(parse_color);
    let fields: [(&str, &mut u32, Option<u32>); 15] = [
        ("fg", &mut d.fg, editor_fg),
        ("muted", &mut d.muted, ui("muted.foreground")),
        ("added_bg", &mut d.added_bg, None),
        ("added_gutter", &mut d.added_gutter, None),
        ("added_emphasis", &mut d.added_emphasis, None),
        ("removed_bg", &mut d.removed_bg, None),
        ("removed_gutter", &mut d.removed_gutter, None),
        ("removed_emphasis", &mut d.removed_emphasis, None),
        ("hunk_bg", &mut d.hunk_bg, None),
        ("hunk_fg", &mut d.hunk_fg, None),
        ("hunk_hover_bg", &mut d.hunk_hover_bg, None),
        ("filler_bg", &mut d.filler_bg, None),
        ("link", &mut d.link, None),
        ("added_sign", &mut d.added_sign, hl("created")),
        ("removed_sign", &mut d.removed_sign, hl("deleted")),
    ];
    for (key, field, derived) in fields {
        if let Some(c) = given(key).or(derived) {
            *field = c;
        }
    }
    let given_syntax = |key: &str| {
        block.diff.get("syntax")?[key]
            .as_str()
            .and_then(parse_color)
    };
    for (slot, (key, from)) in d.syn.iter_mut().zip(SYNTAX_KEYS) {
        if let Some(c) = given_syntax(key).or_else(|| from.iter().find_map(|k| syntax(k))) {
            *slot = c;
        }
    }

    // Terminal: the block, else the editor's colors (and the theme's base
    // colors for ANSI), else the fallback.
    let mut t = term::for_theme(dark);
    let given = |key: &str| block.terminal.get(key).and_then(|s| parse_color(s));
    if let Some(c) = given("background").or(editor_bg) {
        // Opaque: there's nothing behind the terminal to blend with.
        t.background = blend(c | 0xff, t.background);
    }
    let bg = t.background;
    let opaque = |c: Option<u32>| c.map(|c| blend(c, bg));
    if let Some(c) = opaque(given("foreground").or(editor_fg)) {
        t.foreground = c;
    }
    if let Some(c) = opaque(given("cursor").or_else(|| ui("caret"))) {
        t.cursor = c;
    }
    let base = |name: &str, bright: bool| {
        let key = format!("base.{name}{}", if bright { ".light" } else { "" });
        ui(&key)
    };
    for (i, (slot, key)) in t.ansi.iter_mut().zip(ANSI_KEYS).enumerate() {
        let name = key.trim_start_matches("bright_");
        let derived = match name {
            "red" | "green" | "yellow" | "blue" | "magenta" | "cyan" => base(name, i >= 8),
            _ => None,
        };
        if let Some(c) = opaque(given(key).or(derived)) {
            *slot = c;
        }
    }
    let selection = opaque(given("selection").or_else(|| ui("selection.background")))
        .unwrap_or_else(|| term::selection_bg(dark));
    ThemeColors {
        diff: d,
        terminal: t,
        selection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_parse_in_every_theme_notation() {
        assert_eq!(parse_color("#ff6188"), Some(0xff6188ff));
        assert_eq!(parse_color("#a9dc7626"), Some(0xa9dc7626));
        assert_eq!(parse_color("#fff"), Some(0xffffffff));
        assert!(parse_color("neutral-800").is_some());
        assert_eq!(parse_color("nope"), None);
        assert_eq!(
            blend(0xffffff80, Rgb { r: 0, g: 0, b: 0 }),
            Rgb {
                r: 128,
                g: 128,
                b: 128
            }
        );
    }

    #[test]
    fn a_theme_without_a_vibe_block_derives_its_colors() {
        let theme = serde_json::json!({
            "name": "Plain", "mode": "dark",
            "colors": {
                "foreground": "#eeeeee", "background": "#101010",
                "muted.foreground": "#888888", "caret": "#ff0000",
                "selection.background": "#ffffff40",
                "base.red": "#ff5555", "base.red.light": "#ff8888"
            },
            "highlight": {
                "syntax": {
                    "keyword": {"color": "#c678dd"},
                    "number": {"color": "#d19a66"},
                    "variable": {"color": "#e06c75"}
                }
            }
        });
        let c = resolve(&theme, true);
        assert_eq!(c.diff.fg, 0xeeeeeeff);
        assert_eq!(c.diff.muted, 0x888888ff);
        assert_eq!(c.diff.syn[0], 0xc678ddff);
        // "constant" falls back to "number", "variable" to "variable".
        assert_eq!(c.diff.syn[4], 0xd19a66ff);
        assert_eq!(c.diff.syn[7], 0xe06c75ff);
        // Missing: the dark fallback.
        assert_eq!(c.diff.syn[1], diff::DARK.syn[1]);
        assert_eq!(c.diff.added_bg, diff::DARK.added_bg);
        assert_eq!(c.terminal.background, term::hex(0x101010));
        assert_eq!(c.terminal.foreground, term::hex(0xeeeeee));
        assert_eq!(c.terminal.cursor, term::hex(0xff0000));
        assert_eq!(c.terminal.ansi[1], term::hex(0xff5555));
        assert_eq!(c.terminal.ansi[9], term::hex(0xff8888));
        assert_eq!(c.terminal.ansi[2], term::DARK.ansi[2]);
        // Translucent selection: blended over the background.
        assert_eq!(c.selection, blend(0xffffff40, term::hex(0x101010)));

        // Nothing at all: exactly the fallbacks.
        let bare = serde_json::json!({"name": "Bare", "mode": "light"});
        let c = resolve(&bare, false);
        assert_eq!(c.diff, diff::LIGHT);
        assert_eq!(c.terminal, term::LIGHT);
        assert_eq!(c.selection, term::selection_bg(false));
    }

    #[test]
    fn the_vibe_block_wins_and_a_broken_one_is_ignored() {
        let theme = serde_json::json!({
            "name": "T", "mode": "dark",
            "colors": {"foreground": "#eeeeee"},
            "vibe": {
                "diff": {"fg": "#123456", "syntax": {"string": "#00ff00"}},
                "terminal": {"red": "#aa0000", "background": "#000000"}
            }
        });
        let c = resolve(&theme, true);
        assert_eq!(c.diff.fg, 0x123456ff);
        assert_eq!(c.diff.syn[1], 0x00ff00ff);
        assert_eq!(c.terminal.ansi[1], term::hex(0xaa0000));
        assert_eq!(c.terminal.background, term::hex(0x000000));
        assert_eq!(c.terminal.foreground, term::hex(0xeeeeee));

        let broken = serde_json::json!({
            "name": "B", "mode": "dark", "vibe": {"terminal": {"red": 5}}
        });
        assert_eq!(resolve(&broken, true).terminal, term::DARK);
    }
}
