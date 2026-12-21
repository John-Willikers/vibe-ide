//! Protocol-level errors.

use std::io;

use crate::ErrorCode;

/// Errors produced while framing, encoding, decoding, or handshaking.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// Underlying transport I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),

    /// A control payload could not be deserialized. (The codec reports bad
    /// payloads as [`crate::Frame::Undecodable`] instead; this is for callers
    /// decoding postcard themselves.)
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

impl ProtoError {
    /// The [`ErrorCode`] to send to the peer in `ServerMsg::Error`.
    pub fn code(&self) -> ErrorCode {
        match self {
            ProtoError::Io(_) => ErrorCode::Io,
            ProtoError::Encode(_) => ErrorCode::Internal,
            ProtoError::VersionMismatch { .. } => ErrorCode::VersionMismatch,
            ProtoError::Decode(_)
            | ProtoError::FrameTooLarge { .. }
            | ProtoError::UnknownKind(_)
            | ProtoError::Malformed(_) => ErrorCode::InvalidRequest,
        }
    }
}

impl From<&ProtoError> for ErrorCode {
    fn from(e: &ProtoError) -> Self {
        e.code()
    }
}
