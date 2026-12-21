//! Protocol-level errors.

use std::io;

/// Errors produced while framing, encoding, decoding, or handshaking.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// Underlying transport I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),

    /// A control payload could not be deserialized.
    #[error("failed to decode control message: {0}")]
    Decode(#[source] postcard::Error),

    /// A control message could not be serialized.
    #[error("failed to encode control message: {0}")]
    Encode(#[source] postcard::Error),

    /// The frame length exceeds [`crate::MAX_FRAME_LEN`].
    #[error("frame of {len} bytes exceeds the maximum frame size")]
    FrameTooLarge { len: usize },

    /// The frame header carried an unrecognised kind byte.
    #[error("unknown frame kind {0}")]
    UnknownKind(u8),

    /// The frame is structurally invalid (e.g. too short for its kind).
    #[error("malformed frame: {0}")]
    Malformed(&'static str),

    /// Client and daemon speak different protocol versions.
    #[error("protocol version mismatch: client {client}, server {server}")]
    VersionMismatch { client: u32, server: u32 },
}
