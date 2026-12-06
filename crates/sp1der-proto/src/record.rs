//! Capture records: the unit of capture data, shared by `.sp1cap` files and
//! the USB stream.
//!
//! A record is a fixed [`RecordPrefix`] (kind and body length) followed by a
//! body of exactly `body_len` bytes. All integers are little-endian. Readers
//! skip bodies of unknown kinds, so new kinds can be added without breaking
//! old readers.
//!
//! The USB stream carries the same bytes inside
//! [`DeviceMessage::Record`](crate::DeviceMessage::Record) and
//! [`DeviceMessage::RecordPart`](crate::DeviceMessage::RecordPart) messages,
//! so a host can write received records into a `.sp1cap` file unchanged.

use crate::bytes::{Reader, Writer};
use crate::error::{DecodeError, EncodeError};
use crate::info::Signal;

/// Record kind byte. Unknown values must be skipped, not rejected.
///
/// The body layout of a kind never changes: bodies have exact lengths and
/// never grow. A record that needs more fields is a new kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordKind(pub u8);

impl RecordKind {
    /// One EXI transaction: see [`TransactionHeader`].
    pub const TRANSACTION: RecordKind = RecordKind(0x01);
    /// Capture data was lost: see [`OverflowRecord`].
    pub const OVERFLOW: RecordKind = RecordKind(0x02);
    /// A timestamped edge on one signal: see [`EdgeRecord`].
    pub const EDGE: RecordKind = RecordKind(0x03);
    /// One DUT power monitor reading: see [`PowerRecord`].
    pub const POWER: RecordKind = RecordKind(0x04);
    /// A block of raw timing samples: see [`RawHeader`].
    pub const RAW: RecordKind = RecordKind(0x05);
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
        let mut r = Reader::new(buf);
        Ok(RecordPrefix {
            kind: RecordKind(r.u8()?),
            body_len: r.u32()?,
        })
    }
}

/// The chip select line that framed a transaction.
///
/// `ChipSelect(n)` is the EXI device number `n` on the captured channel.
/// [`ChipSelect::NONE`] marks traffic framed by clock gaps with no visible
/// chip select (for example other devices on the shared lines; see
/// `docs/exi-facts.md`, "Channels and visibility"). In a trigger it means
/// "any chip select".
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
    /// there is no CS), in nanoseconds since the capture started. Over USB
    /// the capture starts at the trigger (`docs/usb-protocol.md`,
    /// "Timebase").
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
        let mut r = Reader::new(buf);
        Ok(TransactionHeader {
            timestamp_ns: r.u64()?,
            clock_hz: r.u32()?,
            cs: ChipSelect(r.u8()?),
            flags: r.u8()?,
            out_len: r.u32()?,
            in_len: r.u32()?,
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

fn exact(body: &[u8], len: usize) -> Result<(), DecodeError> {
    if body.len() < len {
        Err(DecodeError::Truncated {
            needed: len,
            available: body.len(),
        })
    } else if body.len() != len {
        Err(DecodeError::LengthMismatch {
            expected: len,
            actual: body.len(),
        })
    } else {
        Ok(())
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
        exact(body, Self::LEN)?;
        let mut r = Reader::new(body);
        Ok(OverflowRecord {
            timestamp_ns: r.u64()?,
            lost: r.u32()?,
        })
    }
}

/// Direction of a signal edge. A closed set: an edge is falling or rising,
/// so no version adds values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    /// High to low.
    Falling = 0,
    /// Low to high.
    Rising = 1,
}

impl Edge {
    fn decode(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(Edge::Falling),
            1 => Ok(Edge::Rising),
            _ => Err(DecodeError::InvalidValue {
                field: "edge",
                value: v.into(),
            }),
        }
    }
}

/// Body of a [`RecordKind::EDGE`] record: one signal changed level.
///
/// The firmware emits these for chip select edges (so each transaction's
/// CS-low window has exact timestamps) and for INT edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeRecord {
    /// When the edge was seen, in nanoseconds since the capture started.
    pub timestamp_ns: u64,
    /// Which signal changed.
    pub signal: Signal,
    /// Which way it changed.
    pub edge: Edge,
}

impl EdgeRecord {
    /// Encoded size in bytes.
    pub const LEN: usize = 10;

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..8].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        out[8] = self.signal.0;
        out[9] = self.edge as u8;
        out
    }

    /// Decode a complete edge body. The length must match exactly.
    pub fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        exact(body, Self::LEN)?;
        let mut r = Reader::new(body);
        Ok(EdgeRecord {
            timestamp_ns: r.u64()?,
            signal: Signal(r.u8()?),
            edge: Edge::decode(r.u8()?)?,
        })
    }
}

/// Power record flag bits. Unknown bits must be preserved.
pub mod power_flags {
    /// The shunt reading saturated: the true current is at least the
    /// value given.
    pub const OVERRANGE: u8 = 0x01;
    /// The timestamp is on the device clock (nanoseconds since the device
    /// powered on), not capture time: the reading was taken outside a
    /// capture.
    pub const DEVICE_CLOCK: u8 = 0x02;
}

/// Body of a [`RecordKind::POWER`] record: one DUT power monitor reading.
///
/// The monitor averages over its conversion time, so short peaks read low.
/// Treat values as lower bounds on peak current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerRecord {
    /// When the reading completed, in nanoseconds: since the trigger inside
    /// a capture, or since device power-on when
    /// [`power_flags::DEVICE_CLOCK`] is set.
    pub timestamp_ns: u64,
    /// DUT supply current in microamperes. Negative means current flowing
    /// back into the supply.
    pub current_ua: i32,
    /// DUT supply voltage in millivolts.
    pub bus_mv: u16,
    /// Bits from [`power_flags`].
    pub flags: u8,
}

impl PowerRecord {
    /// Encoded size in bytes.
    pub const LEN: usize = 15;

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..8].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        out[8..12].copy_from_slice(&self.current_ua.to_le_bytes());
        out[12..14].copy_from_slice(&self.bus_mv.to_le_bytes());
        out[14] = self.flags;
        out
    }

    /// Decode a complete power body. The length must match exactly.
    pub fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        exact(body, Self::LEN)?;
        let mut r = Reader::new(body);
        Ok(PowerRecord {
            timestamp_ns: r.u64()?,
            current_ua: r.i32()?,
            bus_mv: r.u16()?,
            flags: r.u8()?,
        })
    }
}

/// Fixed part of a [`RecordKind::RAW`] body: a block of raw timing samples.
///
/// The header is followed by one byte per sample. Bit `n` of a sample byte
/// is the level of `Signal(n)` (bit 0 CLK, bit 1 DO, and so on).
///
/// Samples are numbered from the trigger: sample 0 is the first sample at
/// or after the trigger, and pre-trigger samples have negative numbers.
/// Sample `i` of this block is number `first_sample + i`, taken
/// `(first_sample + i) * 1e9 / sample_rate_hz` nanoseconds after the
/// trigger (before it when negative). Numbering samples instead of
/// timestamping them keeps pre-trigger data exact without a signed
/// timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawHeader {
    /// Number of the first sample in this block, relative to the trigger.
    pub first_sample: i64,
    /// Sample rate in hertz. Exact; sample times are derived from it.
    pub sample_rate_hz: u32,
    /// Bit mask of the signals that were sampled. Bits outside it read as 0.
    pub channels: u8,
}

impl RawHeader {
    /// Encoded size in bytes.
    pub const LEN: usize = 13;

    /// Encode into a fixed buffer.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..8].copy_from_slice(&self.first_sample.to_le_bytes());
        out[8..12].copy_from_slice(&self.sample_rate_hz.to_le_bytes());
        out[12] = self.channels;
        out
    }

    /// Decode a complete raw body, returning the header and the samples.
    pub fn split_body(body: &[u8]) -> Result<(Self, &[u8]), DecodeError> {
        let mut r = Reader::new(body);
        let h = RawHeader {
            first_sample: r.i64()?,
            sample_rate_hz: r.u32()?,
            channels: r.u8()?,
        };
        if h.sample_rate_hz == 0 {
            return Err(DecodeError::InvalidValue {
                field: "sample rate",
                value: 0,
            });
        }
        Ok((h, r.rest()))
    }

    /// Time of sample `i` of this block relative to the trigger, in
    /// nanoseconds (negative before the trigger), rounded toward zero.
    pub fn sample_time_ns(&self, i: u32) -> i128 {
        let n = i128::from(self.first_sample) + i128::from(i);
        n * 1_000_000_000 / i128::from(self.sample_rate_hz.max(1))
    }
}

/// A decoded record that borrows its variable-length parts from the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordRef<'a> {
    /// [`RecordKind::TRANSACTION`].
    Transaction {
        /// The fixed fields.
        header: TransactionHeader,
        /// Bytes sent by the console.
        out: &'a [u8],
        /// Bytes sent by the device.
        inp: &'a [u8],
    },
    /// [`RecordKind::OVERFLOW`].
    Overflow(OverflowRecord),
    /// [`RecordKind::EDGE`].
    Edge(EdgeRecord),
    /// [`RecordKind::POWER`].
    Power(PowerRecord),
    /// [`RecordKind::RAW`].
    Raw {
        /// The fixed fields.
        header: RawHeader,
        /// One byte per sample.
        samples: &'a [u8],
    },
    /// A kind this version does not understand. Skip it, or keep it as is.
    Unknown {
        /// The kind byte.
        kind: RecordKind,
        /// The raw body.
        body: &'a [u8],
    },
}

impl<'a> RecordRef<'a> {
    /// Decode a record body of the given kind. The body must be complete.
    pub fn decode(kind: RecordKind, body: &'a [u8]) -> Result<Self, DecodeError> {
        Ok(match kind {
            RecordKind::TRANSACTION => {
                let (header, out, inp) = TransactionHeader::split_body(body)?;
                RecordRef::Transaction { header, out, inp }
            }
            RecordKind::OVERFLOW => RecordRef::Overflow(OverflowRecord::decode(body)?),
            RecordKind::EDGE => RecordRef::Edge(EdgeRecord::decode(body)?),
            RecordKind::POWER => RecordRef::Power(PowerRecord::decode(body)?),
            RecordKind::RAW => {
                let (header, samples) = RawHeader::split_body(body)?;
                RecordRef::Raw { header, samples }
            }
            kind => RecordRef::Unknown { kind, body },
        })
    }

    /// Decode a whole record: prefix and body, with nothing after it.
    pub fn decode_record(buf: &'a [u8]) -> Result<Self, DecodeError> {
        let prefix = RecordPrefix::decode(buf)?;
        let body = &buf[RecordPrefix::LEN..];
        if body.len() as u64 != u64::from(prefix.body_len) {
            return Err(DecodeError::LengthMismatch {
                expected: prefix.body_len as usize,
                actual: body.len(),
            });
        }
        Self::decode(prefix.kind, body)
    }

    /// The record's kind.
    pub fn kind(&self) -> RecordKind {
        match self {
            RecordRef::Transaction { .. } => RecordKind::TRANSACTION,
            RecordRef::Overflow(_) => RecordKind::OVERFLOW,
            RecordRef::Edge(_) => RecordKind::EDGE,
            RecordRef::Power(_) => RecordKind::POWER,
            RecordRef::Raw { .. } => RecordKind::RAW,
            RecordRef::Unknown { kind, .. } => *kind,
        }
    }

    /// Body length in bytes, as it goes in the [`RecordPrefix`].
    pub fn body_len(&self) -> usize {
        match self {
            RecordRef::Transaction { out, inp, .. } => {
                TransactionHeader::LEN + out.len() + inp.len()
            }
            RecordRef::Overflow(_) => OverflowRecord::LEN,
            RecordRef::Edge(_) => EdgeRecord::LEN,
            RecordRef::Power(_) => PowerRecord::LEN,
            RecordRef::Raw { samples, .. } => RawHeader::LEN + samples.len(),
            RecordRef::Unknown { body, .. } => body.len(),
        }
    }

    /// Encode the body (without the prefix) into `out`, returning its length.
    ///
    /// A transaction's `out_len` and `in_len` are taken from the slices, so
    /// the header fields need not match them.
    pub fn encode_body(&self, out: &mut [u8]) -> Result<usize, EncodeError> {
        let mut w = Writer::new(out);
        self.write_body(&mut w)?;
        Ok(w.len())
    }

    /// Encode prefix and body into `out`, returning the length.
    pub fn encode_record(&self, out: &mut [u8]) -> Result<usize, EncodeError> {
        let mut w = Writer::new(out);
        w.bytes(&self.prefix()?.encode())?;
        self.write_body(&mut w)?;
        Ok(w.len())
    }

    /// The prefix for this record.
    pub fn prefix(&self) -> Result<RecordPrefix, EncodeError> {
        let len = self.body_len();
        Ok(RecordPrefix {
            kind: self.kind(),
            body_len: u32::try_from(len).map_err(|_| EncodeError::TooLong {
                field: "record body",
                len,
                max: u32::MAX as usize,
            })?,
        })
    }

    /// Copy body bytes starting at `offset` into `out`, as many as fit.
    /// Returns the number copied (0 when `offset` is at or past the end).
    ///
    /// Used to split a large record into parts without first encoding the
    /// whole body.
    pub fn copy_body(&self, offset: usize, out: &mut [u8]) -> usize {
        let mut fixed = [0u8; TransactionHeader::LEN];
        let segments: [&[u8]; 3] = match self {
            RecordRef::Transaction {
                header,
                out: o,
                inp,
            } => {
                let h = TransactionHeader {
                    out_len: o.len() as u32,
                    in_len: inp.len() as u32,
                    ..*header
                };
                fixed = h.encode();
                [&fixed[..], o, inp]
            }
            RecordRef::Overflow(o) => {
                fixed[..OverflowRecord::LEN].copy_from_slice(&o.encode());
                [&fixed[..OverflowRecord::LEN], &[], &[]]
            }
            RecordRef::Edge(e) => {
                fixed[..EdgeRecord::LEN].copy_from_slice(&e.encode());
                [&fixed[..EdgeRecord::LEN], &[], &[]]
            }
            RecordRef::Power(p) => {
                fixed[..PowerRecord::LEN].copy_from_slice(&p.encode());
                [&fixed[..PowerRecord::LEN], &[], &[]]
            }
            RecordRef::Raw { header, samples } => {
                fixed[..RawHeader::LEN].copy_from_slice(&header.encode());
                [&fixed[..RawHeader::LEN], samples, &[]]
            }
            RecordRef::Unknown { body, .. } => [body, &[], &[]],
        };
        let mut skip = offset;
        let mut n = 0;
        for seg in segments {
            if skip >= seg.len() {
                skip -= seg.len();
                continue;
            }
            let src = &seg[skip..];
            skip = 0;
            let take = src.len().min(out.len() - n);
            out[n..n + take].copy_from_slice(&src[..take]);
            n += take;
            if n == out.len() {
                break;
            }
        }
        n
    }

    pub(crate) fn write_body(&self, w: &mut Writer<'_>) -> Result<(), EncodeError> {
        let len32 = |len: usize, field| {
            u32::try_from(len).map_err(|_| EncodeError::TooLong {
                field,
                len,
                max: u32::MAX as usize,
            })
        };
        match self {
            RecordRef::Transaction { header, out, inp } => {
                let h = TransactionHeader {
                    out_len: len32(out.len(), "DO bytes")?,
                    in_len: len32(inp.len(), "DI bytes")?,
                    ..*header
                };
                w.bytes(&h.encode())?;
                w.bytes(out)?;
                w.bytes(inp)
            }
            RecordRef::Overflow(o) => w.bytes(&o.encode()),
            RecordRef::Edge(e) => w.bytes(&e.encode()),
            RecordRef::Power(p) => w.bytes(&p.encode()),
            RecordRef::Raw { header, samples } => {
                w.bytes(&header.encode())?;
                w.bytes(samples)
            }
            RecordRef::Unknown { body, .. } => w.bytes(body),
        }
    }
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
        assert!(OverflowRecord::decode(&[0u8; 11]).is_err());
    }

    #[test]
    fn chip_select_device() {
        assert_eq!(ChipSelect(2).device(), Some(2));
        assert_eq!(ChipSelect::NONE.device(), None);
    }
}
