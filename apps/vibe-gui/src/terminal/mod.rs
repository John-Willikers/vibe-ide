//! The live terminal of a session (Task 2.4).
//!
//! - [`TerminalView`] (`view`): one per session; attaches to the session's
//!   PTY stream, feeds a [`vibe_term::TermModel`], sends keys/paste/mouse
//!   and resizes back as `PtyInput`/`PtyResize`.
//! - [`TerminalRouter`] (`router`): per workspace; maps the connection's
//!   PTY channels to views and holds the shared backend.
//! - `element`: the gpui element that paints the grid.
//! - Pure, unit-tested pieces: `stream` (offset ordering, gaps), `geometry`
//!   (grid size, pointer → cell), `runs` (cells → paint runs), `keys` (key
//!   press → bytes or shortcut), `font` (font choice).

mod element;
pub mod font;
pub mod geometry;
pub mod glyphs;
pub mod keys;
pub mod palette;
mod router;
pub mod runs;
pub mod settings;
pub mod stream;
mod view;

use gpui::{App, KeyBinding, NoAction};

pub use router::TerminalRouter;
pub(crate) use view::font_choice;
pub use view::{TerminalEvent, TerminalView};

/// Key context of a focused terminal.
pub const KEY_CONTEXT: &str = "VibeTerminal";

/// Register the terminal's key bindings. Call once after
/// `gpui_component::init`.
///
/// gpui-component's `Root` binds Tab/Shift+Tab (focus cycling) and Ctrl+C
/// (Copy) for the whole window; key bindings win over key-down handlers,
/// so inside a terminal those keys are unbound here and reach the PTY.
pub fn init(cx: &mut App) {
    let ctx = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("tab", NoAction {}, ctx),
        KeyBinding::new("shift-tab", NoAction {}, ctx),
        KeyBinding::new("ctrl-c", NoAction {}, ctx),
        KeyBinding::new("cmd-c", NoAction {}, ctx),
        KeyBinding::new("escape", NoAction {}, ctx),
        KeyBinding::new("enter", NoAction {}, ctx),
    ]);
}
