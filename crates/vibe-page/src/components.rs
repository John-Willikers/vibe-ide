//! The `components` module's Rust side (#154): its sanitizer allowlist and
//! its Markdown mappings (a leading `h1` + paragraph as `v-hero`, fenced
//! `diff` as `v-diff`, fenced `console`/`shell-session` as `v-terminal`).
//! Its assets live in `assets/components/`.

use pulldown_cmark::{CodeBlockKind, CowStr, Event, HeadingLevel, Tag, TagEnd};

use crate::html::escape;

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
    (
        "v-stat",
        &["label", "value", "unit", "delta", "invert", "icon"],
    ),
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

/// Markdown hook (registered in [`MODULES`](crate::MODULES)):
///
/// - a document that opens with an `h1` followed by a paragraph gets them
///   as a `<v-hero title="…">` holding the paragraph;
/// - fenced `diff` blocks become `<v-diff>`;
/// - fenced `console` and `shell-session` blocks become `<v-terminal>`.
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    let mut out = Vec::with_capacity(events.len());
    let mut i = hero(&events, &mut out);
    while i < events.len() {
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = &events[i] {
            let tag = match info.split_whitespace().next().unwrap_or("") {
                "diff" | "patch" => Some("v-diff"),
                "console" | "shell-session" => Some("v-terminal"),
                _ => None,
            };
            if let Some(tag) = tag {
                let mut text = String::new();
                let mut j = i + 1;
                while j < events.len() && !matches!(events[j], Event::End(TagEnd::CodeBlock)) {
                    if let Event::Text(t) = &events[j] {
                        text.push_str(t);
                    }
                    j += 1;
                }
                out.push(Event::Html(CowStr::from(format!(
                    "<{tag}>\n{}</{tag}>\n",
                    escape(&text)
                ))));
                i = j + 1;
                continue;
            }
        }
        out.push(events[i].clone());
        i += 1;
    }
    out
}

/// If the document opens with an `h1` and a paragraph, writes them to `out`
/// as a hero and returns how many events that took (else 0).
fn hero<'a>(events: &[Event<'a>], out: &mut Vec<Event<'a>>) -> usize {
    if !matches!(
        events.first(),
        Some(Event::Start(Tag::Heading {
            level: HeadingLevel::H1,
            ..
        }))
    ) {
        return 0;
    }
    let Some(h_end) = events
        .iter()
        .position(|e| matches!(e, Event::End(TagEnd::Heading(HeadingLevel::H1))))
    else {
        return 0;
    };
    if !matches!(events.get(h_end + 1), Some(Event::Start(Tag::Paragraph))) {
        return 0;
    }
    let Some(p_end) = events[h_end + 1..]
        .iter()
        .position(|e| matches!(e, Event::End(TagEnd::Paragraph)))
        .map(|p| h_end + 1 + p)
    else {
        return 0;
    };
    // The title is the heading's plain text.
    let mut title = String::new();
    for e in &events[1..h_end] {
        match e {
            Event::Text(t) | Event::Code(t) => title.push_str(t),
            Event::SoftBreak | Event::HardBreak => title.push(' '),
            _ => {}
        }
    }
    let title = title.trim();
    if title.is_empty() {
        return 0;
    }
    out.push(Event::Html(CowStr::from(format!(
        "<v-hero title=\"{}\">\n",
        escape(title)
    ))));
    out.extend(events[h_end + 1..=p_end].iter().cloned());
    out.push(Event::Html("</v-hero>\n".into()));
    p_end + 1
}
