//! Configuration shared by `vibed` and its clients: `config.toml`, the state
//! and projects dirs, agent specs, and where the daemon's socket lives.
//!
//! Unlike `vibe-core` this crate is portable (it builds for Windows too), so
//! the GUI can depend on it. The unix-socket pieces ([`socket`]) only do real
//! work on unix; elsewhere [`prepare_socket_path`] reports that a local
//! daemon is unsupported.

pub mod agents;
pub mod config;
pub mod edit;
pub mod error;
pub mod socket;

pub use agents::{AgentProtocol, HookFlavor};
pub use config::{ClaudeConfig, Config};
pub use error::{ConfigError, Result};
pub use socket::{prepare_hook_socket_path, prepare_socket_path, socket_path};
