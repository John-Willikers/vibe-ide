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
//! - [`project_list`]: the Project list screen; [`move_project`]: its
//!   Move to… dialog (also opened from other views); [`schedules_view`]: its
//!   Schedules panel (recurring jobs on the host);
//! - [`plan_view`]: the issue planner's Plan tab and Issues view;
//! - [`plan_tab`]: a session's live plan (its issues' task lists);
//! - [`actions_view`]: the project's GitHub Actions runs;
//! - [`terminal`]: the live session terminal (Task 2.4);
//! - [`logic`]: pure helpers (filtering, labels), unit tested;
//! - [`badges`]: agent badges and pulsing dots (hook telemetry);
//! - [`settings`] / [`app_settings`]: the settings file and the live copy;
//!   [`settings_view`]: the Settings screen;
//! - [`html_view`]: the HTML viewer (a sandboxed native webview);
//!   [`html_demo`]: its `--html-demo` sample window;
//! - [`themes`]: the theme files (UI, syntax, diff and terminal colors);
//! - [`commands`]: app commands as gpui actions and the keymap;
//!   [`palette`]: the command palette and file finder;
//! - [`updates`]: new builds from the server, the update pill and install;
//! - [`feedback`]: the Send feedback view (an issue on the Vibe IDE repo);
//! - [`jarvis_panel`]: the Jarvis tray app's panel (over its local pipe);
//! - [`ssh_keys`]: key setup (install a key on a password-only ssh host);
//!   [`key_setup_dialog`]: its Set up key login dialog.

pub mod actions_view;
pub mod add_host_dialog;
pub mod app;
pub mod app_icon;
pub mod app_settings;
pub mod backend;
pub mod badges;
pub mod bootstrap;
pub mod chat;
pub mod cli;
pub mod commands;
pub mod dev_drive_dialog;
pub mod diff_view;
pub mod events;
pub mod feedback;
pub mod fonts;
pub mod host_picker;
pub mod html_demo;
pub mod html_view;
pub mod jarvis_panel;
pub mod key_setup_dialog;
pub mod logging;
pub mod logic;
pub mod modal;
pub mod model_downloads;
pub mod move_project;
pub mod notify;
pub mod palette;
pub mod plan_tab;
pub mod plan_view;
pub mod presence;
pub mod project_list;
pub mod recover_sessions;
pub mod repo_repair;
pub mod run_view;
pub mod schedules_view;
pub mod session_view;
pub mod settings;
pub mod settings_view;
pub mod setup;
pub mod ssh_keys;
pub mod sysstats;
pub mod terminal;
pub mod themes;
pub mod updates;
pub mod usage;
pub mod workspace;

/// This GUI's build: version, CI build number, commit (see
/// `build-support/stamp.rs`).
pub fn vibe_build_info() -> vibe_proto::BuildInfo {
    vibe_proto::build_info!()
}
