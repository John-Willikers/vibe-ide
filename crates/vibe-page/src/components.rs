//! The `components` module's Rust side (#154): its sanitizer allowlist and
//! its Markdown mappings (a leading `h1` + paragraph as `v-hero`, fenced
//! `diff` as `v-diff`, fenced `console`/`shell-session` as `v-terminal`).
//! Its assets live in `assets/components/`.

use pulldown_cmark::Event;

/// The `v-*` tags the module adds.
pub const TAGS: &[&str] = &[
    // Page and layout.
    "v-hero",
    "v-section",
    "v-toc",
    "v-grid",
    "v-split",
    "v-card",
    "v-divider",
    // Small inline pieces.
    "v-badge",
    "v-icon",
    "v-delta",
    "v-avatar",
    "v-avatars",
    "v-tooltip",
    "v-button",
];

/// The attributes the module adds, per tag (`"*"`: every tag). `title` is
/// already allowed everywhere by the base set.
pub const ATTRIBUTES: &[(&str, &[&str])] = &[
    ("*", &["size"]),
    ("v-hero", &["eyebrow"]),
    ("v-section", &["icon"]),
    ("v-grid", &["cols"]),
    ("v-split", &["ratio"]),
    ("v-card", &["icon", "href"]),
    ("v-divider", &["label"]),
    ("v-badge", &["variant", "pill"]),
    ("v-icon", &["name"]),
    ("v-delta", &["value", "invert"]),
    ("v-avatar", &["name"]),
    ("v-tooltip", &["tip"]),
    ("v-button", &["href", "variant"]),
];

/// Markdown hook (registered in [`MODULES`](crate::MODULES)); passes the
/// events through for now.
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    events
}
