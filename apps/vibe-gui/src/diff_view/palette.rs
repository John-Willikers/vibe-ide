//! Diff colors: syntax classes (ids from `vibe_diff::style`) and the
//! added / removed / hunk tints, GitHub-inspired, one palette per theme
//! ([`DARK`], [`LIGHT`]). Colors are `0xRRGGBBAA`; the view converts them
//! with `gpui::rgba`.

/// Diff colors for one theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffPalette {
    /// Default foreground for plain code.
    pub fg: u32,
    /// Line numbers, hunk headers, markers.
    pub muted: u32,
    pub added_bg: u32,
    pub added_gutter: u32,
    pub added_emphasis: u32,
    pub removed_bg: u32,
    pub removed_gutter: u32,
    pub removed_emphasis: u32,
    /// Hunk header and collapsed-lines band.
    pub hunk_bg: u32,
    pub hunk_fg: u32,
    pub hunk_hover_bg: u32,
    /// Blank cell beside a one-sided change in the split view.
    pub filler_bg: u32,
    /// Links in rows ("View file").
    pub link: u32,
    pub added_sign: u32,
    pub removed_sign: u32,
    /// Syntax classes: keyword, string, comment, function, constant,
    /// type, tag, variable.
    pub syn: [u32; 8],
}

/// GitHub-dark inspired.
pub const DARK: DiffPalette = DiffPalette {
    fg: 0xe6edf3ff,
    muted: 0x8b949eff,
    added_bg: 0x2ea04326,
    added_gutter: 0x3fb9504d,
    added_emphasis: 0x2ea04380,
    removed_bg: 0xf8514926,
    removed_gutter: 0xf851494d,
    removed_emphasis: 0xf8514980,
    hunk_bg: 0x388bfd1a,
    hunk_fg: 0x9fb3c8ff,
    hunk_hover_bg: 0x388bfd33,
    filler_bg: 0x6e76811a,
    link: 0x58a6ffff,
    added_sign: 0x3fb950ff,
    removed_sign: 0xf85149ff,
    syn: [
        0xff7b72ff, 0xa5d6ffff, 0x8b949eff, 0xd2a8ffff, 0x79c0ffff, 0xffa657ff, 0x7ee787ff,
        0xffa657ff,
    ],
};

/// GitHub-light inspired.
pub const LIGHT: DiffPalette = DiffPalette {
    fg: 0x1f2328ff,
    muted: 0x59636eff,
    added_bg: 0x1a7f371f,
    added_gutter: 0x1a7f3740,
    added_emphasis: 0x1a7f3759,
    removed_bg: 0xcf222e1a,
    removed_gutter: 0xcf222e38,
    removed_emphasis: 0xcf222e4d,
    hunk_bg: 0x0969da14,
    hunk_fg: 0x3d5a80ff,
    hunk_hover_bg: 0x0969da29,
    filler_bg: 0x8c959f1f,
    link: 0x0969daff,
    added_sign: 0x1a7f37ff,
    removed_sign: 0xcf222eff,
    syn: [
        0xcf222eff, 0x0a3069ff, 0x6e7781ff, 0x8250dfff, 0x0550aeff, 0x953800ff, 0x116329ff,
        0x953800ff,
    ],
};

/// The palette for a dark or light UI theme.
pub fn for_theme(dark: bool) -> &'static DiffPalette {
    if dark { &DARK } else { &LIGHT }
}

static LIGHT_THEME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The palette of the current theme (set by [`set_dark`] when the theme
/// changes; rows are drawn by free functions without an app context).
pub fn current() -> &'static DiffPalette {
    for_theme(!LIGHT_THEME.load(std::sync::atomic::Ordering::Relaxed))
}

/// Record the UI theme for [`current`].
pub fn set_dark(dark: bool) {
    LIGHT_THEME.store(!dark, std::sync::atomic::Ordering::Relaxed);
}

impl DiffPalette {
    /// Foreground for syntax class `style` (unknown ids are plain).
    pub fn syntax(&self, style: u16) -> u32 {
        let [
            keyword,
            string,
            comment,
            function,
            constant,
            ty,
            tag,
            variable,
        ] = self.syn;
        match style {
            1 => function,       // attribute
            2 => constant,       // boolean
            3 | 4 => comment,    // comment, comment.documentation
            5 | 6 => constant,   // constant, constant.builtin
            7 => ty,             // constructor
            8 => self.fg,        // embedded
            9 => constant,       // escape
            10..=13 => function, // function{,.builtin,.macro,.method}
            14 => keyword,       // keyword
            15 => ty,            // label
            16 | 17 => ty,       // module, namespace
            18 => constant,      // number
            19 => keyword,       // operator
            20 => constant,      // property
            21..=23 => self.fg,  // punctuation{,.bracket,.delimiter}
            24 => keyword,       // punctuation.special
            25 => string,        // string
            26 => constant,      // string.special
            27 => tag,           // tag
            28 | 29 => ty,       // type, type.builtin
            30 => keyword,       // variable.builtin (self)
            31 => variable,      // variable.parameter
            _ => self.fg,
        }
    }
}

/// Comments are drawn in italics.
pub fn is_italic(style: u16) -> bool {
    matches!(style, 3 | 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn both() -> [&'static DiffPalette; 2] {
        [&DARK, &LIGHT]
    }

    #[test]
    fn plain_and_unknown_are_default_fg() {
        for p in both() {
            assert_eq!(p.syntax(0), p.fg);
            assert_eq!(p.syntax(999), p.fg);
        }
    }

    #[test]
    fn main_classes_have_distinct_colors() {
        // keyword, string, comment, function, type, number
        let ids = [14, 25, 3, 10, 28, 18];
        for p in both() {
            let colors: std::collections::HashSet<u32> = ids.iter().map(|&i| p.syntax(i)).collect();
            assert_eq!(colors.len(), ids.len());
            assert!(ids.iter().all(|&i| p.syntax(i) != p.fg));
        }
    }

    #[test]
    fn every_class_is_opaque() {
        for p in both() {
            for id in 0..=31 {
                assert_eq!(p.syntax(id) & 0xff, 0xff, "style {id}");
            }
        }
        assert!(is_italic(3) && is_italic(4) && !is_italic(14));
    }

    fn rgb(c: u32) -> vibe_term::Rgb {
        vibe_term::Rgb {
            r: (c >> 24) as u8,
            g: (c >> 16) as u8,
            b: (c >> 8) as u8,
        }
    }

    #[test]
    fn palette_follows_the_theme_and_reads_on_its_background() {
        use crate::terminal::palette::contrast;
        assert_eq!(for_theme(true), &DARK);
        assert_eq!(for_theme(false), &LIGHT);
        set_dark(false);
        assert_eq!(current(), &LIGHT);
        set_dark(true);
        assert_eq!(current(), &DARK);
        // Code colors against the theme's (near) background.
        for (p, bg) in [(&DARK, 0x0d1117ffu32), (&LIGHT, 0xffffffff)] {
            for c in p
                .syn
                .iter()
                .chain([&p.fg, &p.link, &p.added_sign, &p.removed_sign])
            {
                let r = contrast(rgb(*c), rgb(bg));
                assert!(r >= 3.0, "{c:08x} on {bg:08x}: {r:.2}");
            }
            assert!(contrast(rgb(p.muted), rgb(bg)) >= 3.0);
        }
    }
}
