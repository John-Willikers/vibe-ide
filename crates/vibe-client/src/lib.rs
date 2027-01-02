//! How Vibe IDE's apps (the GUI, Jarvis) reach `vibed`, without any UI:
//!
//! - [`target`]: connection targets and the command lines that reach the
//!   daemon on them (local socket / `vibed attach`, ssh, WSL);
//! - [`hosts`]: [`HostChoice`] and the hosts saved in the GUI's settings
//!   file ([`SavedHosts`]);
//! - [`connect`]: open, handshake and drain events ([`connect::connect`]),
//!   plus the error texts shared by every client;
//! - [`jarvis`]: the local pipe to the Jarvis tray app and its messages.
//!
//! Installing or upgrading vibed (the bootstrap) stays in the GUI.

pub mod connect;
pub mod hosts;
pub mod jarvis;
pub mod target;

pub use connect::{Connected, Welcome, connect, error_text, is_version_mismatch};
pub use hosts::{HostChoice, SavedHosts};
pub use target::Target;
