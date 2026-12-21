//! Diffs of a session's changes (Tasks 3.4 / 3.5): the GitHub-style
//! [`DiffView`] (one file, or "All changes" stacked) and the [`ImageView`]
//! (before / after, side by side or swipe).
//!
//! Pure, unit-tested pieces: [`model`] (paint rows, expanding collapsed
//! blocks, gutters, live-update signatures), [`runs`] (spans → paint
//! runs), [`palette`] (colors), [`image`] (image detection, swipe maths,
//! probing), [`settings`] (the remembered Split / Unified choice).

pub mod image;
mod image_view;
pub mod model;
pub mod palette;
pub mod runs;
pub mod settings;
mod view;

pub use image_view::{ImageSource, ImageView, ImageViewEvent};
pub use view::{DiffTarget, DiffView, DiffViewEvent, KEY_CONTEXT, tone_color};
