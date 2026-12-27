//! The `components` module's Rust side (#154): its Markdown mappings (a
//! leading `h1` + paragraph as `v-hero`, fenced `diff` as `v-diff`, fenced
//! `console`/`shell-session` as `v-terminal`) and anything else it needs.
//! Its assets live in `assets/components/`.

use pulldown_cmark::Event;

/// Markdown hook (registered in [`MODULES`](crate::MODULES)); passes the
/// events through for now.
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    events
}
