//! The `charts` module's Rust side (#155): its Markdown mappings (tables
//! that should become `v-chart`s) and anything else it needs. Its assets
//! live in `assets/charts/`.

use pulldown_cmark::Event;

/// Markdown hook (registered in [`MODULES`](crate::MODULES)); passes the
/// events through for now.
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    events
}
