//! Framing for the USB bulk endpoints.
//!
//! A bulk endpoint is a byte stream: one message may span several USB
//! transfers, and one transfer may hold several messages. Each message is
//! sent as one frame:
//!
//! ```text
//! COBS( major u8 | msg_type u8 | seq u16 | payload | crc32 u32 ) 00
//! ```
//!
//! - COBS removes every `0x00` from the frame body, so `0x00` marks the end
//!   of a frame. A receiver that starts mid-stream or sees corruption drops
//!   bytes up to the next `0x00` and continues from there.
//! - The CRC-32 covers the header and payload. It catches the partial frame
//!   at the start of a stream joined mid-frame.
//! - `major` is the protocol major version. The frame layout itself never
//!   changes, so any host can read the major of any frame and reject an
//!   incompatible device cleanly.
//! - `seq` counts frames per direction, wrapping at 65,536. A gap means
//!   frames were lost. Responses quote the `seq` of the command they answer.
//!
//! See `docs/usb-protocol.md` for the full specification.

use crate::bytes::Writer;
use crate::cobs::{self, Unstuffer};
use crate::crc::crc32;
use crate::error::EncodeError;

/// Protocol major version. Hosts and devices with different majors refuse
/// each other's messages, except the version-stable info exchange.
pub const PROTOCOL_MAJOR: u8 = 1;

/// Protocol minor version. Minor versions only add message types, record
/// kinds, error codes and trailing payload fields, which older peers skip.
pub const PROTOCOL_MINOR: u8 = 0;

/// Frame delimiter byte.
pub const DELIMITER: u8 = 0x00;

/// Size of the frame header: major, message type, sequence number.
pub const FRAME_HEADER_LEN: usize = 4;

/// Size of the CRC-32 trailer.
pub const CRC_LEN: usize = 4;

/// Largest decoded frame (header, payload and CRC), in bytes.
pub const MAX_MESSAGE_LEN: usize = 2048;

/// Largest message payload, in bytes.
pub const MAX_PAYLOAD_LEN: usize = MAX_MESSAGE_LEN - FRAME_HEADER_LEN - CRC_LEN;

/// Largest encoded frame on the wire, including the delimiter. A buffer
/// this size holds any frame [`encode_frame`] produces.
pub const MAX_FRAME_LEN: usize = cobs::max_encoded_len(MAX_MESSAGE_LEN) + 1;

/// Smallest valid decoded frame: header and CRC with an empty payload.
const MIN_MESSAGE_LEN: usize = FRAME_HEADER_LEN + CRC_LEN;

/// The fixed header at the start of every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    /// Protocol major version of the sender.
    pub major: u8,
    /// Message type: host-to-device types are `0x01..=0x7F`, device-to-host
    /// types are `0x80..=0xFF`.
    pub msg_type: u8,
    /// Per-direction frame counter.
    pub seq: u16,
}

/// A decoded frame. The payload borrows from the decoder's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    /// The frame header.
    pub header: FrameHeader,
    /// The message payload.
    pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
    /// Parse a decoded (un-stuffed) frame and check its CRC.
    pub fn parse(decoded: &'a [u8]) -> Result<Self, FrameError> {
        if decoded.len() < MIN_MESSAGE_LEN {
            return Err(FrameError::TooShort { len: decoded.len() });
        }
        let (body, crc) = decoded.split_at(decoded.len() - CRC_LEN);
        let expected = u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]]);
        let actual = crc32(body);
        if expected != actual {
            return Err(FrameError::BadCrc { expected, actual });
        }
        let (head, payload) = body.split_at(FRAME_HEADER_LEN);
        Ok(Frame {
            header: FrameHeader {
                major: head[0],
                msg_type: head[1],
                seq: u16::from_le_bytes([head[2], head[3]]),
            },
            payload,
        })
    }
}

/// Errors from receiving a frame. None of them is fatal: the decoder
/// resynchronizes at the next delimiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The frame is shorter than a header and CRC.
    TooShort {
        /// Decoded length.
        len: usize,
    },
    /// The frame is longer than the receive buffer. Its bytes were dropped
    /// up to the next delimiter.
    TooLong {
        /// The receive buffer size.
        max: usize,
    },
    /// The COBS encoding is broken: the frame ended inside a block.
    Cobs,
    /// The CRC does not match: corrupt data, or the tail of a frame whose
    /// start was missed.
    BadCrc {
        /// CRC carried by the frame.
        expected: u32,
        /// CRC computed over the received bytes.
        actual: u32,
    },
}

impl core::fmt::Display for FrameError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FrameError::TooShort { len } => write!(f, "frame too short ({len} bytes)"),
            FrameError::TooLong { max } => write!(f, "frame longer than {max} bytes"),
            FrameError::Cobs => write!(f, "frame ends inside a COBS block"),
            FrameError::BadCrc { expected, actual } => {
                write!(f, "frame CRC mismatch: {expected:#010x} != {actual:#010x}")
            }
        }
    }
}

impl core::error::Error for FrameError {}

/// A message that can be sent in a frame.
pub trait Message {
    /// The message type byte.
    fn msg_type(&self) -> u8;

    /// Encode the payload into `out`, returning its length.
    fn encode_payload(&self, out: &mut [u8]) -> Result<usize, EncodeError>;
}

/// Encode `msg` as one frame with the current [`PROTOCOL_MAJOR`], ready to
/// write to the bulk endpoint. Returns the number of bytes written to `out`,
/// delimiter included. A buffer of [`MAX_FRAME_LEN`] bytes always suffices.
pub fn encode_frame<M: Message + ?Sized>(
    seq: u16,
    msg: &M,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let mut raw = [0u8; MAX_MESSAGE_LEN];
    let payload_len = msg
        .encode_payload(&mut raw[FRAME_HEADER_LEN..MAX_MESSAGE_LEN - CRC_LEN])
        .map_err(|e| match e {
            EncodeError::BufferTooSmall { needed, .. } => EncodeError::TooLong {
                field: "message payload",
                len: needed,
                max: MAX_PAYLOAD_LEN,
            },
            e => e,
        })?;
    let header = FrameHeader {
        major: PROTOCOL_MAJOR,
        msg_type: msg.msg_type(),
        seq,
    };
    finish_frame(header, &mut raw, payload_len, out)
}

/// Offset of the decoded frame inside the buffer of
/// [`encode_frame_in_place`].
const IN_PLACE_OFFSET: usize = cobs::in_place_offset(MAX_MESSAGE_LEN);

/// Like [`encode_frame`], but with no internal buffer: the message is
/// encoded inside `buf` and then COBS-stuffed in place. Use it on the
/// firmware, where it keeps a send down to the one frame buffer.
///
/// Returns the number of bytes at the start of `buf` to send, delimiter
/// included.
pub fn encode_frame_in_place<M: Message + ?Sized>(
    seq: u16,
    msg: &M,
    buf: &mut [u8; MAX_FRAME_LEN],
) -> Result<usize, EncodeError> {
    let start = IN_PLACE_OFFSET;
    let payload_len = msg
        .encode_payload(&mut buf[start + FRAME_HEADER_LEN..start + MAX_MESSAGE_LEN - CRC_LEN])
        .map_err(|e| match e {
            EncodeError::BufferTooSmall { needed, .. } => EncodeError::TooLong {
                field: "message payload",
                len: needed,
                max: MAX_PAYLOAD_LEN,
            },
            e => e,
        })?;
    let raw = &mut buf[start..start + MAX_MESSAGE_LEN];
    let mut w = Writer::new(&mut raw[..FRAME_HEADER_LEN]);
    w.u8(PROTOCOL_MAJOR)?;
    w.u8(msg.msg_type())?;
    w.u16(seq)?;
    let body_len = FRAME_HEADER_LEN + payload_len;
    let crc = crc32(&raw[..body_len]);
    raw[body_len..body_len + CRC_LEN].copy_from_slice(&crc.to_le_bytes());
    let n = cobs::encode_in_place(buf, start, body_len + CRC_LEN)?;
    buf[n] = DELIMITER;
    Ok(n + 1)
}

/// Encode a frame from a raw header and payload. Use [`encode_frame`]
/// for normal messages; this exists for tests and tools that need to
/// produce frames of another version.
pub fn encode_raw_frame(
    header: FrameHeader,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(EncodeError::TooLong {
            field: "message payload",
            len: payload.len(),
            max: MAX_PAYLOAD_LEN,
        });
    }
    let mut raw = [0u8; MAX_MESSAGE_LEN];
    raw[FRAME_HEADER_LEN..FRAME_HEADER_LEN + payload.len()].copy_from_slice(payload);
    finish_frame(header, &mut raw, payload.len(), out)
}

fn finish_frame(
    header: FrameHeader,
    raw: &mut [u8; MAX_MESSAGE_LEN],
    payload_len: usize,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let mut w = Writer::new(&mut raw[..FRAME_HEADER_LEN]);
    w.u8(header.major)?;
    w.u8(header.msg_type)?;
    w.u16(header.seq)?;
    let body_len = FRAME_HEADER_LEN + payload_len;
    let crc = crc32(&raw[..body_len]);
    raw[body_len..body_len + CRC_LEN].copy_from_slice(&crc.to_le_bytes());
    let raw_len = body_len + CRC_LEN;
    let n = cobs::encode(&raw[..raw_len], out)?;
    match out.get_mut(n) {
        Some(b) => *b = DELIMITER,
        None => {
            return Err(EncodeError::BufferTooSmall {
                needed: n + 1,
                available: out.len(),
            });
        }
    }
    Ok(n + 1)
}

/// Streaming frame decoder with a fixed buffer of `N` decoded bytes.
///
/// Feed it whatever each USB transfer returned; it hands back one frame or
/// error at a time:
///
/// ```
/// use sp1der_proto::{FrameDecoder, MAX_MESSAGE_LEN};
///
/// let mut dec = FrameDecoder::<MAX_MESSAGE_LEN>::new();
/// let mut transfer: &[u8] = &[0x00, 0x01, 0x00];
/// while !transfer.is_empty() {
///     let (used, event) = dec.feed(transfer);
///     transfer = &transfer[used..];
///     match event {
///         Some(Ok(frame)) => { /* decode frame.payload */ }
///         Some(Err(e)) => { /* count it; the decoder already resynced */ }
///         None => {}
///     }
/// }
/// ```
///
/// Empty frames (consecutive delimiters) are skipped silently, so a sender
/// may write a lone `0x00` to make the receiver start fresh.
pub struct FrameDecoder<const N: usize = MAX_MESSAGE_LEN> {
    buf: [u8; N],
    len: usize,
    unstuff: Unstuffer,
    overflowed: bool,
}

impl<const N: usize> Default for FrameDecoder<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FrameDecoder<N> {
    /// A decoder with an empty buffer.
    pub const fn new() -> Self {
        FrameDecoder {
            buf: [0u8; N],
            len: 0,
            unstuff: Unstuffer::new(),
            overflowed: false,
        }
    }

    /// Drop any partial frame, for example after the device was reset.
    pub fn reset(&mut self) {
        self.len = 0;
        self.unstuff = Unstuffer::default();
        self.overflowed = false;
    }

    /// Consume bytes from `input` until a frame ends or the input runs out.
    ///
    /// Returns how many bytes were consumed, and the completed frame or
    /// error if one ended. Call again with the rest of the input.
    pub fn feed<'s>(&'s mut self, input: &[u8]) -> (usize, Option<Result<Frame<'s>, FrameError>>) {
        for (i, &b) in input.iter().enumerate() {
            if b == DELIMITER {
                let used = i + 1;
                let len = self.len;
                let started = self.unstuff.started();
                let complete = self.unstuff.complete();
                let overflowed = self.overflowed;
                self.reset();
                if overflowed {
                    return (used, Some(Err(FrameError::TooLong { max: N })));
                }
                if !started {
                    continue;
                }
                if !complete {
                    return (used, Some(Err(FrameError::Cobs)));
                }
                return (used, Some(Frame::parse(&self.buf[..len])));
            }
            if self.overflowed {
                continue;
            }
            let (bytes, count) = self.unstuff.push(b);
            match self.buf.get_mut(self.len..self.len + count) {
                Some(dst) => {
                    dst.copy_from_slice(&bytes[..count]);
                    self.len += count;
                }
                None => self.overflowed = true,
            }
        }
        (input.len(), None)
    }
}

/// What [`SeqTracker::observe`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqEvent {
    /// The first frame, or the one expected.
    InOrder,
    /// This many frames (1 to 32,768) were lost just before this one.
    Missed(u16),
    /// The frame is this many (1 to 32,767) behind the one expected: a
    /// duplicate, a reordered frame, or a peer that restarted its counter.
    /// Treat it as damage. The tracker continues from this frame.
    Behind(u16),
}

/// Tracks the sequence numbers of received frames to detect lost frames.
#[derive(Debug, Clone, Copy, Default)]
pub struct SeqTracker {
    next: Option<u16>,
}

impl SeqTracker {
    /// A tracker that accepts any first sequence number.
    pub const fn new() -> Self {
        SeqTracker { next: None }
    }

    /// Record a received frame. A gap of up to 32,768 counts as lost
    /// frames; a larger one means the frame is behind the expected one.
    pub fn observe(&mut self, seq: u16) -> SeqEvent {
        let event = match self.next {
            None => SeqEvent::InOrder,
            Some(next) => match seq.wrapping_sub(next) {
                0 => SeqEvent::InOrder,
                gap @ 1..=0x8000 => SeqEvent::Missed(gap),
                _ => SeqEvent::Behind(next.wrapping_sub(seq)),
            },
        };
        self.next = Some(seq.wrapping_add(1));
        event
    }

    /// Forget the last sequence number, for example after the device was
    /// reset or reconnected and restarted its counter.
    pub fn reset(&mut self) {
        self.next = None;
    }
}
