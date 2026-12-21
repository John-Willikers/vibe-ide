//! Agent telemetry, without I/O beyond reading a transcript file:
//!
//! - [`hook`]: Claude Code hook payloads (what `vibe-hook` forwards) parsed
//!   into a [`hook::Hook`];
//! - [`tracker`]: per-session edit attribution ("which agent touched which
//!   file"), "editing now" state and the status machine;
//! - [`title`]: session titles from the transcript JSONL, plus helpers for
//!   the `claude -p` fallback;
//! - [`chat`]: Claude's headless stream-json chat (parse, transcript import, input);
//! - [`settings`]: the per-session `--settings` JSON registering `vibe-hook`.

pub mod chat;
pub mod hook;
pub mod settings;
pub mod title;
pub mod tracker;

pub use chat::{RateLimit, RateWindow};
pub use hook::{Hook, HookKind};
pub use tracker::{BashSnapshot, Outcome, Snapshot, SnapshotNeed, Touched, Tracker, next_status};
