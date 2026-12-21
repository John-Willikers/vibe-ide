//! Diff colors: syntax classes (ids from `vibe_diff::style`) and the
//! added / removed / hunk tints, a GitHub-dark inspired palette. Colors
//! are `0xRRGGBBAA`; the view converts them with `gpui::rgba`.

/// Default foreground for plain code.
pub const FG: u32 = 0xe6edf3ff;
/// Line numbers, hunk headers, markers.
pub const MUTED: u32 = 0x8b949eff;

pub const ADDED_BG: u32 = 0x2ea04326;
pub const ADDED_GUTTER: u32 = 0x3fb9504d;
pub const ADDED_EMPHASIS: u32 = 0x2ea04380;
pub const REMOVED_BG: u32 = 0xf8514926;
pub const REMOVED_GUTTER: u32 = 0xf851494d;
pub const REMOVED_EMPHASIS: u32 = 0xf8514980;
/// Hunk header and collapsed-lines band.
pub const HUNK_BG: u32 = 0x388bfd1a;
pub const HUNK_FG: u32 = 0x9fb3c8ff;
pub const HUNK_HOVER_BG: u32 = 0x388bfd33;
/// Blank cell beside a one-sided change in the split view.
pub const FILLER_BG: u32 = 0x6e76811a;
/// Links in rows ("View file").
pub const LINK: u32 = 0x58a6ffff;
pub const ADDED_SIGN: u32 = 0x3fb950ff;
pub const REMOVED_SIGN: u32 = 0xf85149ff;

/// Foreground for syntax class `style` (unknown ids are plain).
pub fn syntax(style: u16) -> u32 {
    const KEYWORD: u32 = 0xff7b72ff;
    const STRING: u32 = 0xa5d6ffff;
    const COMMENT: u32 = 0x8b949eff;
    const FUNCTION: u32 = 0xd2a8ffff;
    const CONSTANT: u32 = 0x79c0ffff;
    const TYPE: u32 = 0xffa657ff;
    const TAG: u32 = 0x7ee787ff;
    const VARIABLE: u32 = 0xffa657ff;
    match style {
        1 => FUNCTION,       // attribute
        2 => CONSTANT,       // boolean
        3 | 4 => COMMENT,    // comment, comment.documentation
        5 | 6 => CONSTANT,   // constant, constant.builtin
        7 => TYPE,           // constructor
        8 => FG,             // embedded
        9 => CONSTANT,       // escape
        10..=13 => FUNCTION, // function{,.builtin,.macro,.method}
        14 => KEYWORD,       // keyword
        15 => TYPE,          // label
        16 | 17 => TYPE,     // module, namespace
        18 => CONSTANT,      // number
        19 => KEYWORD,       // operator
        20 => CONSTANT,      // property
        21..=23 => FG,       // punctuation{,.bracket,.delimiter}
        24 => KEYWORD,       // punctuation.special
        25 => STRING,        // string
        26 => CONSTANT,      // string.special
        27 => TAG,           // tag
        28 | 29 => TYPE,     // type, type.builtin
        30 => KEYWORD,       // variable.builtin (self)
        31 => VARIABLE,      // variable.parameter
        _ => FG,
    }
}

/// Comments are drawn in italics.
pub fn is_italic(style: u16) -> bool {
    matches!(style, 3 | 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_unknown_are_default_fg() {
        assert_eq!(syntax(0), FG);
        assert_eq!(syntax(999), FG);
    }

    #[test]
    fn main_classes_have_distinct_colors() {
        // keyword, string, comment, function, type, number
        let ids = [14, 25, 3, 10, 28, 18];
        let colors: std::collections::HashSet<u32> = ids.iter().map(|&i| syntax(i)).collect();
        assert_eq!(colors.len(), ids.len());
        assert!(ids.iter().all(|&i| syntax(i) != FG));
    }

    #[test]
    fn every_class_is_opaque() {
        for id in 0..=31 {
            assert_eq!(syntax(id) & 0xff, 0xff, "style {id}");
        }
        assert!(is_italic(3) && is_italic(4) && !is_italic(14));
    }
}
