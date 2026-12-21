//! The monospace family for code, paths and logs outside the terminal
//! (the terminal picks its own, `terminal::font`): the first installed one
//! of a per-platform list, resolved once at startup, so Windows doesn't ask
//! for a Linux font ("failed to load font DejaVu Sans Mono").

use std::sync::OnceLock;

use gpui::{App, SharedString, font};

/// Monospace families per platform, best first.
pub const MONO_CANDIDATES: &[&str] = if cfg!(target_os = "windows") {
    &[
        "Cascadia Mono",
        "Cascadia Code",
        "Consolas",
        "Lucida Console",
        "Courier New",
    ]
} else if cfg!(target_os = "macos") {
    &["SF Mono", "Menlo", "Monaco", "Courier New"]
} else {
    &[
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Noto Sans Mono",
        "Ubuntu Mono",
    ]
};

static MONO: OnceLock<SharedString> = OnceLock::new();

/// The monospace family (the platform's first choice until [`init`] ran).
pub fn mono() -> SharedString {
    MONO.get()
        .cloned()
        .unwrap_or_else(|| SharedString::new_static(MONO_CANDIDATES[0]))
}

/// Pick the installed family (once per process, before the first window).
pub fn init(cx: &App) {
    let ts = cx.text_system();
    // A family nothing installs resolves to the fallback font; an
    // installed one resolves to something else (one lookup each, no scan
    // of every font on the machine).
    let missing = ts.resolve_font(&font("vibe-ide-font-that-is-not-installed"));
    let family = first_installed(MONO_CANDIDATES, |f| ts.resolve_font(&font(f)) != missing);
    log::info!("fonts: monospace family {family:?}");
    let _ = MONO.set(family);
}

/// The first of `candidates` that `installed` accepts, else the first one.
pub fn first_installed(candidates: &[&str], installed: impl Fn(&str) -> bool) -> SharedString {
    candidates
        .iter()
        .copied()
        .find(|f| installed(f))
        .or(candidates.first().copied())
        .unwrap_or("monospace")
        .to_string()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_first_installed_candidate() {
        let win = [
            "Cascadia Mono",
            "Cascadia Code",
            "Consolas",
            "Lucida Console",
            "Courier New",
        ];
        assert_eq!(
            first_installed(&win, |f| f == "Consolas" || f == "Courier New"),
            "Consolas"
        );
        assert_eq!(first_installed(&win, |_| false), "Cascadia Mono");
        assert_eq!(first_installed(&[], |_| true), "monospace");
        assert!(!MONO_CANDIDATES.is_empty());
        if cfg!(windows) {
            assert!(!MONO_CANDIDATES.contains(&"DejaVu Sans Mono"));
        }
    }
}
