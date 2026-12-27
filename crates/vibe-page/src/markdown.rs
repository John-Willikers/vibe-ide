//! Markdown to kit fragments.

use pulldown_cmark::Event;

/// The core module's Markdown mappings.
pub fn core_hook(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    events
}
