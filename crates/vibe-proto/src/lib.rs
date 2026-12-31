//! Wire protocol between the `vibed` daemon and its clients.
//!
//! Everything travels over a single byte stream (a unix socket locally, or
//! the stdio of `ssh host vibed attach` remotely) as a sequence of frames:
//!
//! ```text
//! [u32 BE len][u8 kind][u32 BE channel][payload]
//! ```
//!
//! `len` counts every byte after the length field. `kind` is
//! [`FrameKind::Control`] (payload = postcard-encoded `req_id` + [`Message`])
//! or [`FrameKind::PtyData`] (payload = `[u64 BE offset][raw PTY bytes]`).
//! See [`FrameCodec`].

pub mod attach;
mod build;
mod devdrive;
mod error;
mod frame;
pub mod github_repo;
mod messages;
pub mod redact;
mod repo_health;
pub mod schedule;

pub use build::{BuildInfo, short_sha};
pub use devdrive::*;
pub use error::ProtoError;
pub use frame::{Envelope, Frame, FrameCodec, FrameKind, MAX_FRAME_LEN};
pub use messages::*;
pub use repo_health::*;

/// Protocol version negotiated in [`ClientMsg::Hello`].
pub const PROTOCOL_VERSION: u32 = 64;

/// Channel used for control messages not tied to a session.
pub const GLOBAL_CHANNEL: u32 = 0;

/// Check a client's advertised protocol version against ours.
pub fn check_version(client: u32) -> Result<(), ProtoError> {
    if client == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(ProtoError::VersionMismatch {
            client,
            server: PROTOCOL_VERSION,
        })
    }
}
