//! Terminal colors per theme. Each theme file brings its own
//! (`crate::themes`); the dark and light palettes here are the fallbacks
//! for what a theme leaves out, with ANSI colors that stay readable on
//! their background (the xterm defaults' blue is nearly invisible on dark,
//! their yellow on light).

use vibe_term::{Palette, Rgb};

pub const fn hex(h: u32) -> Rgb {
    Rgb {
        r: (h >> 16) as u8,
        g: (h >> 8) as u8,
        b: h as u8,
    }
}

/// Dark: VS Code's dark terminal colors.
pub const DARK: Palette = Palette {
    foreground: hex(0xd4d4d4),
    background: hex(0x1e1e1e),
    cursor: hex(0xd4d4d4),
    ansi: [
        hex(0x000000),
        hex(0xcd3131),
        hex(0x0dbc79),
        hex(0xe5e510),
        hex(0x2472c8),
        hex(0xbc3fbc),
        hex(0x11a8cd),
        hex(0xe5e5e5),
        hex(0x666666),
        hex(0xf14c4c),
        hex(0x23d18b),
        hex(0xf5f543),
        hex(0x3b8eea),
        hex(0xd670d6),
        hex(0x29b8db),
        hex(0xffffff),
    ],
};

/// Light: after VS Code's light terminal colors, with darker greens and
/// yellows, and "white" as gray, so everything stays visible on white.
pub const LIGHT: Palette = Palette {
    foreground: hex(0x333333),
    background: hex(0xffffff),
    cursor: hex(0x333333),
    ansi: [
        hex(0x000000),
        hex(0xcd3131),
        hex(0x008000),
        hex(0x7f8100),
        hex(0x0451a5),
        hex(0xbc05bc),
        hex(0x0598bc),
        hex(0x555555),
        hex(0x666666),
        hex(0xcd3131),
        hex(0x00a000),
        hex(0x949800),
        hex(0x0451a5),
        hex(0xbc05bc),
        hex(0x0598bc),
        hex(0xa5a5a5),
    ],
};

/// The fallback palette for a dark or light UI theme.
pub fn for_theme(dark: bool) -> Palette {
    if dark { DARK } else { LIGHT }
}

/// The fallback selection highlight behind selected cells.
pub fn selection_bg(dark: bool) -> Rgb {
    if dark { hex(0x264f78) } else { hex(0xadd6ff) }
}

/// The active theme's colors: the palette and the selection highlight.
static CURRENT: std::sync::RwLock<(Palette, Rgb)> = std::sync::RwLock::new((DARK, hex(0x264f78)));

/// The palette of the current theme (set by [`set_current`]).
pub fn current() -> Palette {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).0
}

/// The selection highlight of the current theme.
pub fn selection() -> Rgb {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).1
}

/// Record the active theme's terminal colors.
pub fn set_current(palette: Palette, selection: Rgb) {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = (palette, selection);
}

/// WCAG relative luminance.
pub fn luminance(c: Rgb) -> f32 {
    let ch = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(c.r) + 0.7152 * ch(c.g) + 0.0722 * ch(c.b)
}

/// WCAG contrast ratio (1..=21).
pub fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_follows_the_theme() {
        assert_eq!(for_theme(true), DARK);
        assert_eq!(for_theme(false), LIGHT);
        assert!(luminance(for_theme(true).background) < 0.05);
        assert!(luminance(for_theme(false).background) > 0.9);
    }

    #[test]
    fn text_is_readable_in_both() {
        for dark in [true, false] {
            let p = for_theme(dark);
            assert!(contrast(p.foreground, p.background) >= 7.0, "{dark}");
            assert!(contrast(p.cursor, p.background) >= 4.5, "{dark}");
            // Red, green, yellow, blue, magenta, cyan (normal and bright).
            for i in (1..=6).chain(9..=14) {
                let c = contrast(p.ansi[i], p.background);
                assert!(c >= 3.0, "dark={dark} ansi {i}: {c:.2}");
            }
            // The selection keeps the foreground legible.
            assert!(contrast(p.foreground, selection_bg(dark)) >= 3.0, "{dark}");
        }
    }
}
