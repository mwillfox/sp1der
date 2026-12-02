//! Wire format shared by the SP1der analyzer firmware and the host.
//!
//! `no_std` and allocation-free. Every byte that crosses USB is defined here
//! and nowhere else (AGENTS.md, hard rule 2).
//!
//! This first version only defines the capture records that `.sp1cap` files
//! store. The USB packet framing and command set come later; they will reuse
//! these record encodings.
//!
//! # Record encoding
//!
//! All integers are little-endian. A record is a fixed [`RecordPrefix`]
//! (kind and body length) followed by a body of exactly `body_len` bytes.
//! Readers skip bodies of unknown kinds, so new kinds can be added without
//! breaking old readers.

#![no_std]

/// Errors from decoding a record or header field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ended before the structure was complete.
    Truncated {
        /// Bytes needed.
        needed: usize,
        /// Bytes available.
        available: usize,
    },
    /// A length field disagrees with the size of its container.
    LengthMismatch {
        /// Length implied by the fields.
        expected: usize,
        /// Length actually present.
        actual: usize,
    },
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            DecodeError::Truncated { needed, available } => {
                write!(f, "truncated: need {needed} bytes, have {available}")
            }
            DecodeError::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "length mismatch: fields imply {expected} bytes, record has {actual}"
                )
            }
        }
    }
}

fn need(buf: &[u8], n: usize) -> Result<(), DecodeError> {
    if buf.len() < n {
        Err(DecodeError::Truncated {
            needed: n,
            available: buf.len(),
        })
    } else {
        Ok(())
    }
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn u64_at(buf: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[at..at + 8]);
    u64::from_le_bytes(b)
}

/// Record kind byte. Unknown values must be skipped, not rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordKind(pub u8);

impl RecordKind {
    /// One EXI transaction: see [`TransactionHeader`].
    pub const TRANSACTION: RecordKind = RecordKind(0x01);
    /// Capture data was lost: see [`OverflowRecord`].
    pub const OVERFLOW: RecordKind = RecordKind(0x02);
}

/// Prefix in front of every record: kind (1 byte) and body length (4 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordPrefix {
    /// What the body contains.
    pub kind: RecordKind,
    /// Body length in bytes, not counting this prefix.
    pub body_len: u32,
}

impl RecordPrefix {
    /// Encoded size in bytes.
    pub const LEN: usize = 5;

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0] = self.kind.0;
        out[1..5].copy_from_slice(&self.body_len.to_le_bytes());
        out
    }

    /// Decode from the start of `buf`.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::LEN)?;
        Ok(RecordPrefix {
            kind: RecordKind(buf[0]),
            body_len: u32_at(buf, 1),
        })
    }
}

/// The chip select line that framed a transaction.
///
/// `ChipSelect(n)` is the EXI device number `n` on the captured channel.
/// [`ChipSelect::NONE`] marks traffic framed by clock gaps with no visible
/// chip select (for example other devices on the shared lines; see
/// `docs/exi-facts.md`, "Channels and visibility").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChipSelect(pub u8);

impl ChipSelect {
    /// No chip select was seen for this transaction.
    pub const NONE: ChipSelect = ChipSelect(0xFF);

    /// The device number, or `None` for [`ChipSelect::NONE`].
    pub fn device(self) -> Option<u8> {
        if self == Self::NONE {
            None
        } else {
            Some(self.0)
        }
    }
}

/// Transaction flag bits. Unknown bits must be preserved.
pub mod tx_flags {
    /// The capture stopped storing bytes before the transaction ended
    /// (buffer limit). The bytes present are correct but incomplete.
    pub const TRUNCATED: u8 = 0x01;
}

/// Fixed part of a [`RecordKind::TRANSACTION`] body.
///
/// The body is this header followed by `out_len` bytes sent by the console
/// (DO) and then `in_len` bytes sent by the device (DI). The two lengths may
/// differ: a length of zero means that direction was not captured or not
/// driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransactionHeader {
    /// Start of the transaction (CS falling edge, or first clock edge when
    /// there is no CS), in nanoseconds since the capture started.
    pub timestamp_ns: u64,
    /// Measured clock frequency in hertz, or 0 if unknown.
    pub clock_hz: u32,
    /// Chip select that framed the transaction.
    pub cs: ChipSelect,
    /// Bits from [`tx_flags`].
    pub flags: u8,
    /// Number of DO bytes that follow.
    pub out_len: u32,
    /// Number of DI bytes that follow the DO bytes.
    pub in_len: u32,
}

impl TransactionHeader {
    /// Encoded size in bytes.
    pub const LEN: usize = 22;

    /// Total body length: this header plus the payload bytes.
    pub fn body_len(&self) -> u64 {
        Self::LEN as u64 + u64::from(self.out_len) + u64::from(self.in_len)
    }

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..8].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        out[8..12].copy_from_slice(&self.clock_hz.to_le_bytes());
        out[12] = self.cs.0;
        out[13] = self.flags;
        out[14..18].copy_from_slice(&self.out_len.to_le_bytes());
        out[18..22].copy_from_slice(&self.in_len.to_le_bytes());
        out
    }

    /// Decode from the start of `buf`.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::LEN)?;
        Ok(TransactionHeader {
            timestamp_ns: u64_at(buf, 0),
            clock_hz: u32_at(buf, 8),
            cs: ChipSelect(buf[12]),
            flags: buf[13],
            out_len: u32_at(buf, 14),
            in_len: u32_at(buf, 18),
        })
    }

    /// Decode a complete transaction body, returning the header and the
    /// DO and DI byte slices. The body length must match exactly.
    pub fn split_body(body: &[u8]) -> Result<(Self, &[u8], &[u8]), DecodeError> {
        let header = Self::decode(body)?;
        let expected = header.body_len();
        if expected != body.len() as u64 {
            return Err(DecodeError::LengthMismatch {
                expected: usize::try_from(expected).unwrap_or(usize::MAX),
                actual: body.len(),
            });
        }
        let (out, inp) = body[Self::LEN..].split_at(header.out_len as usize);
        Ok((header, out, inp))
    }
}

/// Body of a [`RecordKind::OVERFLOW`] record: capture data was lost.
///
/// Overflow is always reported in the stream, never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverflowRecord {
    /// When the loss was detected, in nanoseconds since the capture started.
    pub timestamp_ns: u64,
    /// Number of transactions lost, or 0 if unknown.
    pub lost: u32,
}

impl OverflowRecord {
    /// Encoded size in bytes.
    pub const LEN: usize = 12;

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..8].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        out[8..12].copy_from_slice(&self.lost.to_le_bytes());
        out
    }

    /// Decode a complete overflow body. The length must match exactly.
    pub fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        need(body, Self::LEN)?;
        if body.len() != Self::LEN {
            return Err(DecodeError::LengthMismatch {
                expected: Self::LEN,
                actual: body.len(),
            });
        }
        Ok(OverflowRecord {
            timestamp_ns: u64_at(body, 0),
            lost: u32_at(body, 8),
        })
    }
}

/// A signal the analyzer can sample, as used in a pin map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Signal(pub u8);

impl Signal {
    /// EXI clock.
    pub const CLK: Signal = Signal(0);
    /// Data out (console to device).
    pub const DO: Signal = Signal(1);
    /// Data in (device to console).
    pub const DI: Signal = Signal(2);
    /// Chip select.
    pub const CS: Signal = Signal(3);
    /// Device interrupt.
    pub const INT: Signal = Signal(4);
    /// EXTIN line.
    pub const EXTIN: Signal = Signal(5);
    /// First spare channel.
    pub const SPARE0: Signal = Signal(6);
    /// Second spare channel.
    pub const SPARE1: Signal = Signal(7);

    /// Short display name, or `None` for an unknown signal id.
    pub fn name(self) -> Option<&'static str> {
        Some(match self {
            Signal::CLK => "CLK",
            Signal::DO => "DO",
            Signal::DI => "DI",
            Signal::CS => "CS",
            Signal::INT => "INT",
            Signal::EXTIN => "EXTIN",
            Signal::SPARE0 => "SPARE0",
            Signal::SPARE1 => "SPARE1",
            _ => return None,
        })
    }
}

/// One pin map entry: which analyzer GPIO samples which signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinAssignment {
    /// The signal.
    pub signal: Signal,
    /// Analyzer GPIO number.
    pub gpio: u8,
}

impl PinAssignment {
    /// Encoded size in bytes.
    pub const LEN: usize = 2;

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        [self.signal.0, self.gpio]
    }

    /// Decode from the start of `buf`.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::LEN)?;
        Ok(PinAssignment {
            signal: Signal(buf[0]),
            gpio: buf[1],
        })
    }
}

/// Read a little-endian `u16` from the start of `buf`.
pub fn read_u16(buf: &[u8]) -> Result<u16, DecodeError> {
    need(buf, 2)?;
    Ok(u16_at(buf, 0))
}

/// Read a little-endian `u32` from the start of `buf`.
pub fn read_u32(buf: &[u8]) -> Result<u32, DecodeError> {
    need(buf, 4)?;
    Ok(u32_at(buf, 0))
}

/// Read a little-endian `u64` from the start of `buf`.
pub fn read_u64(buf: &[u8]) -> Result<u64, DecodeError> {
    need(buf, 8)?;
    Ok(u64_at(buf, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_round_trip() {
        let p = RecordPrefix {
            kind: RecordKind::OVERFLOW,
            body_len: 0x0102_0304,
        };
        let b = p.encode();
        assert_eq!(b, [0x02, 0x04, 0x03, 0x02, 0x01]);
        assert_eq!(RecordPrefix::decode(&b), Ok(p));
        assert!(RecordPrefix::decode(&b[..4]).is_err());
    }

    #[test]
    fn transaction_body_split() {
        let h = TransactionHeader {
            timestamp_ns: 1_204_000,
            clock_hz: 27_000_000,
            cs: ChipSelect(2),
            flags: tx_flags::TRUNCATED,
            out_len: 2,
            in_len: 1,
        };
        let mut body = [0u8; TransactionHeader::LEN + 3];
        body[..TransactionHeader::LEN].copy_from_slice(&h.encode());
        body[TransactionHeader::LEN..].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        let (h2, out, inp) = TransactionHeader::split_body(&body).unwrap();
        assert_eq!(h2, h);
        assert_eq!(out, &[0xAA, 0xBB]);
        assert_eq!(inp, &[0xCC]);
        assert_eq!(h.body_len(), body.len() as u64);
    }

    #[test]
    fn transaction_length_mismatch() {
        let h = TransactionHeader {
            timestamp_ns: 0,
            clock_hz: 0,
            cs: ChipSelect::NONE,
            flags: 0,
            out_len: u32::MAX,
            in_len: u32::MAX,
        };
        let body = h.encode();
        assert!(matches!(
            TransactionHeader::split_body(&body),
            Err(DecodeError::LengthMismatch { .. })
        ));
        assert!(matches!(
            TransactionHeader::split_body(&body[..10]),
            Err(DecodeError::Truncated { .. })
        ));
    }

    #[test]
    fn overflow_round_trip() {
        let o = OverflowRecord {
            timestamp_ns: 5,
            lost: 12,
        };
        assert_eq!(OverflowRecord::decode(&o.encode()), Ok(o));
        assert!(OverflowRecord::decode(&[0u8; 13]).is_err());
    }

    #[test]
    fn chip_select_device() {
        assert_eq!(ChipSelect(2).device(), Some(2));
        assert_eq!(ChipSelect::NONE.device(), None);
    }
}
