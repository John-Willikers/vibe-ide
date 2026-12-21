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

/// Maximum value of the `len` field (kind + channel + payload): 16 MiB.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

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
}

/// Stateless `tokio_util` codec for [`Frame`]s.
#[derive(Debug, Default, Clone, Copy)]
pub struct FrameCodec;

impl Decoder for FrameCodec {
    type Item = Frame;
    type Error = ProtoError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, ProtoError> {
        if src.len() < LEN_BYTES {
            src.reserve(LEN_BYTES + HEADER_BYTES);
            return Ok(None);
        }
        let len = u32::from_be_bytes(src[..LEN_BYTES].try_into().expect("4 bytes")) as usize;
        if len > MAX_FRAME_LEN {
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
            src.reserve(total - src.len());
            return Ok(None);
        }

        let mut frame = src.split_to(total).freeze();
        frame.advance(LEN_BYTES);
        let kind = FrameKind::try_from(frame.get_u8())?;
        let channel = frame.get_u32();

        let out = match kind {
            FrameKind::Control => {
                let (envelope, rest): ((Option<u64>, Message), &[u8]) =
                    postcard::take_from_bytes(&frame).map_err(ProtoError::Decode)?;
                if !rest.is_empty() {
                    return Err(ProtoError::Malformed(
                        "trailing bytes after control message",
                    ));
                }
                let (req_id, msg) = envelope;
                Frame::Control(Envelope {
                    channel,
                    req_id,
                    msg,
                })
            }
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
        }
        Ok(())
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
