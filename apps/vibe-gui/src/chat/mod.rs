//! The conversation view (Phase 5.2): a claude.ai-like chat per session,
//! the alternative to its terminal. The daemon runs Claude headless and
//! streams normalized [`vibe_proto::ChatEvent`]s; this module draws them
//! and sends the user's messages, attachments and voice transcripts.
//!
//! - [`model`]: events → rows, seq sync (pure, unit tested);
//! - [`tools`]: one-line tool-call summaries (pure);
//! - [`attach`]: attachment validation and upload paths (pure);
//! - [`logic`]: footer labels, composer decisions, the view switch (pure);
//! - [`voice`]: voice provider presets and the level meter (pure);
//! - [`view`]: the [`ChatView`] entity (sync, send, stop, attachments);
//! - [`render`] / [`composer`]: drawing; [`voice_ui`]: push-to-talk.

pub mod attach;
mod composer;
#[doc(hidden)]
pub mod fixture;
pub mod logic;
pub mod model;
mod render;
pub mod tools;
mod view;
pub mod voice;
mod voice_ui;

use gpui::{App, KeyBinding, actions};

pub use view::{ChatView, ChatViewEvent};

actions!(
    vibe_chat,
    [
        /// Switch the selected session between its console and the chat.
        ToggleChatView,
        /// Start / stop push-to-talk in the chat composer.
        ToggleVoice
    ]
);

/// Key bindings: Ctrl+Shift+J (Cmd+Shift+J on macOS only) toggles Console/Chat
/// anywhere in a workspace; Ctrl+Shift+Space toggles the mic in the chat.
pub fn init(cx: &mut App) {
    #[cfg(target_os = "macos")]
    let toggle = "cmd-shift-j";
    #[cfg(not(target_os = "macos"))]
    let toggle = "ctrl-shift-j";
    cx.bind_keys([
        KeyBinding::new(toggle, ToggleChatView, None),
        KeyBinding::new("ctrl-shift-space", ToggleVoice, Some("ChatView")),
    ]);
}
