//! GUI-independent client-side terminal model for Vibe IDE.
//!
//! [`TermModel`] wraps an `alacritty_terminal::Term` that consumes the raw
//! PTY output streamed by `vibed` and flattens the visible viewport into a
//! [`Frame`] of cells with fully resolved colors, so the painter stays dumb.
//! The [`input`] functions encode keys, paste, mouse and focus events into
//! the bytes to send back as `PtyInput`.
//!
//! The daemon's own headless terminal answers every terminal query (DSR,
//! DA, OSC color queries, CSI 14t, ...). The client terminal therefore drops
//! every reply it would produce; see [`TermModel::dropped_replies`].
//!
//! After lag or a reconnect the daemon may send a screen snapshot (ANSI
//! bytes): apply it with [`TermModel::reset_with_snapshot`].

pub mod input;
mod model;
pub mod palette;

pub use alacritty_terminal::index::Side;
pub use alacritty_terminal::term::TermMode;
pub use alacritty_terminal::vte::ansi::Rgb;
pub use input::{
    Key, Modifiers, MouseButton, MouseEvent, MouseEventKind, TermModeSnapshot, encode_focus,
    encode_key, encode_mouse, encode_paste,
};
pub use model::{
    Cell, CellFlags, Cursor, CursorShape, Frame, FrameSelection, SelectionKind, TermModel,
    UnderlineKind, ViewportPoint, ZeroWidth,
};
pub use palette::Palette;
