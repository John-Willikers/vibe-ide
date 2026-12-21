//! Vibe IDE desktop GUI.
//!
//! The GUI never touches files or PTYs itself: everything goes through the
//! `vibed` daemon via [`backend::Backend`] (a `vibe-transport` client on a
//! dedicated tokio runtime). Modules:
//! - [`cli`]: command line, connection target, how to find `vibed`;
//! - [`backend`]: the tokio ↔ gpui bridge;
//! - [`chat`]: the conversation view (chat instead of the terminal);
//! - [`app`]: window, top bar, screens;
//! - [`events`]: batching daemon events into one UI update;
//! - [`project_list`]: the Project list screen;
//! - [`terminal`]: the live session terminal (Task 2.4);
//! - [`logic`]: pure helpers (filtering, labels), unit tested;
//! - [`badges`]: agent badges and pulsing dots (hook telemetry).

pub mod app;
pub mod app_icon;
pub mod backend;
pub mod badges;
pub mod bootstrap;
pub mod chat;
pub mod cli;
pub mod diff_view;
pub mod events;
pub mod host_picker;
pub mod logging;
pub mod logic;
pub mod modal;
pub mod project_list;
pub mod session_view;
pub mod settings;
pub mod terminal;
pub mod workspace;
