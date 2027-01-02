//! The conversation view (Phase 5.2): a claude.ai-like chat per session,
//! the alternative to its terminal. The daemon runs Claude headless and
//! streams normalized [`vibe_proto::ChatEvent`]s; this module draws them
//! and sends the user's messages, attachments and voice transcripts.
//!
//! - [`model`]: events → rows, seq sync (pure, unit tested);
//! - [`agents`]: the session's Agents tab (its sub-agents, any one's
//!   thread followed live);
//! - [`tools`]: one-line tool-call summaries (pure);
//! - [`attach`]: attachment validation and upload paths (pure);
//! - [`media`]: what tool calls read or returned, previewed inline
//!   (images, PDF pages, HTML pages);
//! - [`logic`]: footer labels, composer decisions, the view switch (pure);
//! - [`voice`]: voice provider presets and the level meter (pure);
//! - [`view`]: the [`ChatView`] entity (sync, send, stop);
//! - [`composer`]: the reusable [`Composer`] (textarea, attachments, mic,
//!   Send), with [`voice_ui`] (push-to-talk) on it;
//! - [`render`] / [`frame`]: the chat view's drawing;
//! - [`permissions`]: Allow / Deny prompts when Claude asks before a tool;
//! - [`sketch`]: the composer's sketch pad (drawings sent as PNGs).

mod agents;
pub mod attach;
pub mod composer;
mod dictated;
#[doc(hidden)]
pub mod fixture;
mod frame;
pub mod logic;
pub mod media;
pub mod model;
pub mod permissions;
mod render;
pub mod sketch;
pub mod tools;
mod view;
pub mod voice;
mod voice_live;
mod voice_ui;

use gpui::{App, actions};

pub use agents::AgentsView;
pub use composer::{Attachment, Composer, ComposerEvent, ComposerOptions, ComposerStatus};
pub(crate) use render::file_chip;
pub use view::{ChatView, ChatViewEvent, PageSource};

actions!(
    vibe_chat,
    [
        /// Switch the selected session between its console and the chat.
        ToggleChatView,
        /// Start / stop push-to-talk in the focused composer.
        ToggleVoice
    ]
);

/// Chat setup. Its key bindings (Ctrl+Shift+J toggles Console/Chat
/// anywhere, Ctrl+Shift+Space the mic in the focused composer) are part of the
/// app keymap ([`crate::commands`]).
pub fn init(_cx: &mut App) {}
