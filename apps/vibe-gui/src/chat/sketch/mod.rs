//! Sketches for Claude: the composer's 🎨 button opens a small Paint-like
//! pad ([`pad::SketchPad`]) and the drawing goes into the message as a PNG.
//!
//! - [`model`]: shapes, undo / redo, hit test, SVG / PNG export (pure);
//! - [`pad`]: the overlay entity (toolbar, canvas, inline text).

pub mod model;
pub mod pad;

pub use model::Scene;
pub use pad::{SketchEvent, SketchPad};
