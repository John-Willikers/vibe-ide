//! Configuration shared by `vibed` and its clients: `config.toml`, the state
//! and projects dirs, agent specs, and where the daemon's socket lives.
//!
//! Unlike `vibe-core` this crate is portable (it builds for Windows too), so
//! the GUI can depend on it. [`socket`] resolves the daemon's IPC endpoints:
//! unix sockets on unix, named pipes on Windows.

pub mod agents;
pub mod config;
pub mod edit;
pub mod error;
pub mod socket;

pub use agents::{AgentProtocol, HookFlavor};
pub use config::{
    ClaudeConfig, Config, NTFY_SERVER, NotificationsConfig, NtfyConfig, PhonePolicy, check_ntfy,
    parse_quiet, valid_ntfy_server, valid_ntfy_topic,
};
pub use error::{ConfigError, Result};
pub use socket::{prepare_hook_socket_path, prepare_socket_path, socket_path};
