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
    // Data display.
    "v-stats",
    "v-stat",
    "v-kv",
    "v-kv-item",
    "v-progress",
    "v-ring",
    "v-steps",
    "v-step",
    "v-timeline",
    "v-event",
    "v-checklist",
    "v-compare",
    // Interactive.
    "v-tabs",
    "v-tab",
    "v-accordion",
    "v-dropdown",
    "v-carousel",
    "v-filter",
    // Code and technical.
    "v-diff",
    "v-terminal",
    "v-tree",
    "v-flow",
    "v-node",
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
    ("v-stat", &["label", "value", "unit", "delta", "icon"]),
    ("v-kv-item", &["key", "value"]),
    ("v-progress", &["value", "max", "label"]),
    ("v-ring", &["value", "max", "label"]),
    ("v-steps", &["current"]),
    ("v-event", &["when", "icon"]),
    ("v-tab", &["label", "icon"]),
    ("v-accordion", &["multi"]),
    ("v-dropdown", &["label"]),
    ("v-filter", &["for"]),
    ("v-node", &["icon"]),
    // Checklist items (`<v-checklist><li done>`).
    ("li", &["done"]),
];

/// Markdown hook (registered in [`MODULES`](crate::MODULES)); passes the
/// events through for now.
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    events
}
