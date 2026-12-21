//! Binary framing for the client/daemon byte stream.
//!
//! ```text
//! [u32 BE len][u8 kind][u32 BE channel][payload]
//! ```
//!
//! `len` covers `kind + channel + payload`. Payload by kind:
//! - [`FrameKind::Control`]: postcard-encoded `(req_id: Option<u64>, msg: Message)`.
//! - [`FrameKind::PtyData`]: `[u64 BE offset][raw PTY bytes]`, not serialized.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio_util::codec::{Decoder, Encoder};

use crate::{Message, ProtoError};

/// Hard ceiling on the `len` field (kind + channel + payload): 16 MiB.
///
/// This is the default and maximum inbound limit of a [`FrameCodec`], and the
/// limit enforced on every outbound frame.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Upper bound on how much the decoder reserves at once while waiting for a
/// frame body, so a header claiming a huge `len` can't force a big allocation.
const RESERVE_CHUNK: usize = 64 * 1024;

/// Size of the `len` prefix.
const LEN_BYTES: usize = 4;
/// Size of `kind + channel`, the fixed part counted by `len`.
const HEADER_BYTES: usize = 1 + 4;
/// Size of the PtyData offset prefix.
const OFFSET_BYTES: usize = 8;

/// The kind byte of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Control = 0,
    PtyData = 1,
}

impl TryFrom<u8> for FrameKind {
    type Error = ProtoError;

    fn try_from(b: u8) -> Result<Self, ProtoError> {
        match b {
            0 => Ok(FrameKind::Control),
            1 => Ok(FrameKind::PtyData),
            other => Err(ProtoError::UnknownKind(other)),
        }
    }
}

/// A control message plus routing metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// [`crate::GLOBAL_CHANNEL`] (0) for connection-wide traffic.
    pub channel: u32,
    /// Set by the client on requests and echoed by the daemon on the
    /// matching response; `None` for unsolicited events.
    pub req_id: Option<u64>,
    pub msg: Message,
}

/// One frame on the wire.
// Control frames are the common case and are moved around a handful of
// times at most; boxing them to shrink PtyData frames isn't worth it.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Control(Envelope),
    /// Raw PTY output for the session bound to `channel` (see
    /// [`crate::ServerMsg::Attached`]). `offset` is the session-stream byte
    /// offset of `bytes[0]`, used to resume after reconnect.
    PtyData {
        channel: u32,
        offset: u64,
        bytes: Bytes,
    },
    /// Decode-only: a well-framed control frame whose payload could not be
    /// deserialized. The frame's bytes are consumed, so the stream stays in
    /// sync; reply with `ServerMsg::Error { code: ErrorCode::InvalidRequest, .. }`
    /// (echoing `req_id` when it was readable) and keep going.
    /// Cannot be encoded.
    Undecodable {
        channel: u32,
        req_id: Option<u64>,
    },
}

/// `tokio_util` codec for [`Frame`]s.
///
/// `max_frame_len` bounds *inbound* frames only. A daemon should start with a
/// small limit (e.g. 64 KiB) until the `Hello` handshake succeeds, then raise
/// it with [`FrameCodec::set_max_frame_len`]. Outbound frames are always
/// checked against [`MAX_FRAME_LEN`].
#[derive(Debug, Clone, Copy)]
pub struct FrameCodec {
    max_frame_len: usize,
}

impl Default for FrameCodec {
    fn default() -> Self {
        Self {
            max_frame_len: MAX_FRAME_LEN,
        }
    }
}

impl FrameCodec {
    /// Codec accepting inbound frames up to [`MAX_FRAME_LEN`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Codec accepting inbound frames with `len <= n` (capped at [`MAX_FRAME_LEN`]).
    pub fn with_max_frame_len(n: usize) -> Self {
        Self {
            max_frame_len: n.min(MAX_FRAME_LEN),
        }
    }

    /// Current inbound frame limit.
    pub fn max_frame_len(&self) -> usize {
        self.max_frame_len
    }

    /// Change the inbound frame limit (capped at [`MAX_FRAME_LEN`]).
    pub fn set_max_frame_len(&mut self, n: usize) {
        self.max_frame_len = n.min(MAX_FRAME_LEN);
    }
}

impl Decoder for FrameCodec {
    type Item = Frame;
    type Error = ProtoError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, ProtoError> {
        if src.len() < LEN_BYTES {
            src.reserve(LEN_BYTES + HEADER_BYTES);
            return Ok(None);
        }
        let len = u32::from_be_bytes(src[..LEN_BYTES].try_into().expect("4 bytes")) as usize;
        if len > self.max_frame_len {
            return Err(ProtoError::FrameTooLarge { len });
        }
        if len < HEADER_BYTES {
            return Err(ProtoError::Malformed("frame shorter than its header"));
        }
        // Reject garbage early, before buffering a whole bogus frame.
        if src.len() > LEN_BYTES {
            FrameKind::try_from(src[LEN_BYTES])?;
        }
        let total = LEN_BYTES + len;
        if src.len() < total {
            src.reserve((total - src.len()).min(RESERVE_CHUNK));
            return Ok(None);
        }

        let mut frame = src.split_to(total).freeze();
        frame.advance(LEN_BYTES);
        let kind = FrameKind::try_from(frame.get_u8())?;
        let channel = frame.get_u32();

        let out = match kind {
            FrameKind::Control => decode_control(channel, &frame),
            FrameKind::PtyData => {
                if frame.len() < OFFSET_BYTES {
                    return Err(ProtoError::Malformed("pty frame shorter than its offset"));
                }
                let offset = frame.get_u64();
                Frame::PtyData {
                    channel,
                    offset,
                    bytes: frame,
                }
            }
        };
        Ok(Some(out))
    }
}

impl Encoder<Frame> for FrameCodec {
    type Error = ProtoError;

    fn encode(&mut self, item: Frame, dst: &mut BytesMut) -> Result<(), ProtoError> {
        match item {
            Frame::Control(Envelope {
                channel,
                req_id,
                msg,
            }) => {
                let body = postcard::to_allocvec(&(req_id, &msg)).map_err(ProtoError::Encode)?;
                let len = checked_len(body.len())?;
                write_header(dst, len, FrameKind::Control, channel);
                dst.put_slice(&body);
            }
            Frame::PtyData {
                channel,
                offset,
                bytes,
            } => {
                let len = checked_len(OFFSET_BYTES + bytes.len())?;
                write_header(dst, len, FrameKind::PtyData, channel);
                dst.put_u64(offset);
                dst.put_slice(&bytes);
            }
            Frame::Undecodable { .. } => {
                return Err(ProtoError::Malformed(
                    "Frame::Undecodable cannot be encoded",
                ));
            }
        }
        Ok(())
    }
}

/// Decode a control payload: `req_id` first, then the message, so a bad
/// message still reports which request it belonged to.
fn decode_control(channel: u32, payload: &[u8]) -> Frame {
    let undecodable = |req_id| Frame::Undecodable { channel, req_id };
    let Ok((req_id, rest)) = postcard::take_from_bytes::<Option<u64>>(payload) else {
        return undecodable(None);
    };
    match postcard::take_from_bytes::<Message>(rest) {
        Ok((msg, [])) => Frame::Control(Envelope {
            channel,
            req_id,
            msg,
        }),
        _ => undecodable(req_id),
    }
}

/// Compute the `len` field for a payload, enforcing [`MAX_FRAME_LEN`].
fn checked_len(payload: usize) -> Result<usize, ProtoError> {
    let len = HEADER_BYTES + payload;
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge { len });
    }
    Ok(len)
}

fn write_header(dst: &mut BytesMut, len: usize, kind: FrameKind, channel: u32) {
    dst.reserve(LEN_BYTES + len);
    // `len <= MAX_FRAME_LEN`, so it fits in a u32.
    dst.put_u32(len as u32);
    dst.put_u8(kind as u8);
    dst.put_u32(channel);
}
