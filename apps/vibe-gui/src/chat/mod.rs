//! The conversation view (Phase 5.2): a claude.ai-like chat per session,
//! the alternative to its terminal. The daemon runs Claude headless and
//! streams normalized [`vibe_proto::ChatEvent`]s; this module draws them
//! and sends the user's messages, attachments and voice transcripts.
//!
//! - [`model`]: events → rows, seq sync (pure, unit tested);
//! - [`tools`]: one-line tool-call summaries (pure);
//! - [`attach`]: attachment validation and upload paths (pure);
//! - [`logic`]: footer labels, composer decisions, the view switch (pure);
//! - [`voice`]: voice provider presets and the level meter (pure).

pub mod attach;
#[doc(hidden)]
pub mod fixture;
pub mod logic;
pub mod model;
pub mod tools;
pub mod voice;
