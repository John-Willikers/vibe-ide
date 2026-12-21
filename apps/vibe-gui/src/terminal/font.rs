//! Terminal font choice.
//!
//! The family is the first installed one of [`PREFERRED`] (gpui cannot
//! resolve the generic "monospace"). `VIBE_TERM_FONT` puts a family in
//! front of the list and `VIBE_TERM_FONT_SIZE` overrides the size.

/// Monospace families in order of preference.
pub const PREFERRED: &[&str] = &[
    "JetBrains Mono",
    "Fira Code",
    "Cascadia Mono",
    "SF Mono",
    "Menlo",
    "Consolas",
    "Source Code Pro",
    "Hack",
    "DejaVu Sans Mono",
    "Ubuntu Mono",
    "Liberation Mono",
    "Noto Mono",
];

/// Fallback families for glyphs the main font lacks (symbols, CJK, emoji).
pub const FALLBACKS: &[&str] = &[
    "DejaVu Sans Mono",
    "DejaVu Sans",
    "Noto Sans Mono",
    "Noto Sans Symbols 2",
    "Symbola",
    "WenQuanYi Zen Hei Mono",
    "Droid Sans Fallback",
    "Noto Color Emoji",
    "Unifont",
];

pub const DEFAULT_SIZE: f32 = 14.0;

/// The first of `preferred` (after an optional `override_family`) that is
/// in `available` (case-insensitive). Falls back to the override, then to
/// the first preferred family, when nothing matches.
pub fn pick_family(
    available: &[String],
    override_family: Option<&str>,
    preferred: &[&str],
) -> String {
    let has = |want: &str| {
        available
            .iter()
            .find(|a| a.eq_ignore_ascii_case(want))
            .cloned()
    };
    let override_family = override_family.map(str::trim).filter(|s| !s.is_empty());
    override_family
        .into_iter()
        .chain(preferred.iter().copied())
        .find_map(has)
        .or_else(|| override_family.map(str::to_string))
        .unwrap_or_else(|| {
            preferred
                .first()
                .copied()
                .unwrap_or("monospace")
                .to_string()
        })
}

/// Fallbacks that are installed, minus the primary family.
pub fn pick_fallbacks(available: &[String], primary: &str) -> Vec<String> {
    FALLBACKS
        .iter()
        .filter(|f| !f.eq_ignore_ascii_case(primary))
        .filter_map(|f| {
            available
                .iter()
                .find(|a| a.eq_ignore_ascii_case(f))
                .cloned()
        })
        .collect()
}

/// Name fragments of monospace families (gpui can't tell a font's pitch).
const MONO_HINTS: &[&str] = &[
    "mono",
    "code",
    "consol",
    "menlo",
    "monaco",
    "courier",
    "hack",
    "iosevka",
    "terminal",
    "fixed",
    "inconsolata",
    "typewriter",
    "unifont",
];

/// The monospace families among `all` (by name), sorted, without
/// duplicates; the known preferences count even without a hint.
pub fn monospace_candidates(all: &[String]) -> Vec<String> {
    let mut out: Vec<String> = all
        .iter()
        .filter(|f| {
            let l = f.to_lowercase();
            MONO_HINTS.iter().any(|h| l.contains(h))
                || PREFERRED.iter().any(|p| p.eq_ignore_ascii_case(f))
        })
        .filter(|f| !f.starts_with('.'))
        .cloned()
        .collect();
    out.sort_by_key(|f| f.to_lowercase());
    out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    out
}

/// Font size from `VIBE_TERM_FONT_SIZE` (6..=72), else the default.
pub fn size_from_env(value: Option<&str>) -> f32 {
    value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| (6.0..=72.0).contains(v))
        .unwrap_or(DEFAULT_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avail(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_first_installed_preference() {
        let a = avail(&["Ubuntu", "DejaVu Sans Mono", "Liberation Mono"]);
        assert_eq!(pick_family(&a, None, PREFERRED), "DejaVu Sans Mono");
        let a = avail(&["Fira Code", "DejaVu Sans Mono"]);
        assert_eq!(pick_family(&a, None, PREFERRED), "Fira Code");
    }

    #[test]
    fn override_wins_when_installed() {
        let a = avail(&["DejaVu Sans Mono", "Iosevka"]);
        assert_eq!(pick_family(&a, Some("iosevka"), PREFERRED), "Iosevka");
        // Not installed: preferences still apply.
        assert_eq!(
            pick_family(&a, Some("Nope Mono"), PREFERRED),
            "DejaVu Sans Mono"
        );
        // Nothing known installed: the override (gpui may still find it).
        assert_eq!(pick_family(&[], Some("Nope Mono"), PREFERRED), "Nope Mono");
        assert_eq!(pick_family(&[], None, PREFERRED), "JetBrains Mono");
    }

    #[test]
    fn fallbacks_are_installed_and_exclude_primary() {
        let a = avail(&["DejaVu Sans Mono", "DejaVu Sans", "Noto Color Emoji"]);
        assert_eq!(
            pick_fallbacks(&a, "DejaVu Sans Mono"),
            ["DejaVu Sans", "Noto Color Emoji"]
        );
    }

    #[test]
    fn monospace_by_name() {
        let a = avail(&[
            "Ubuntu",
            "DejaVu Sans",
            "DejaVu Sans Mono",
            "Fira Code",
            "Menlo",
            "Liberation Mono",
            "liberation mono",
            ".SystemUIFont",
            "Noto Color Emoji",
        ]);
        assert_eq!(
            monospace_candidates(&a),
            ["DejaVu Sans Mono", "Fira Code", "Liberation Mono", "Menlo"]
        );
    }

    #[test]
    fn size_env() {
        assert_eq!(size_from_env(None), DEFAULT_SIZE);
        assert_eq!(size_from_env(Some("16")), 16.0);
        assert_eq!(size_from_env(Some("2")), DEFAULT_SIZE);
        assert_eq!(size_from_env(Some("x")), DEFAULT_SIZE);
    }
}
