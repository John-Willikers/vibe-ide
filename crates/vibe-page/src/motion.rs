//! The `motion` module's Rust side (#154): any Markdown mappings or helpers
//! the motion system needs. Its assets live in `assets/motion/`.

use pulldown_cmark::Event;

/// Markdown hook (registered in [`MODULES`](crate::MODULES)); passes the
/// events through for now.
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    events
}
