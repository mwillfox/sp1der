//! Descriptions of the analyzer itself: signals, pin map and firmware
//! version.
//!
//! These value encodings are shared by the USB
//! [`DeviceInfo`](crate::DeviceInfo) message and the `.sp1cap` file header
//! (fields 4 and 5), so a capture records the device's own bytes.

use crate::bytes::Writer;
use crate::error::{DecodeError, EncodeError};

/// A signal the analyzer can sample, as used in a pin map and in raw
/// samples (bit `n` of a raw sample is `Signal(n)`).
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
        match buf {
            [signal, gpio, ..] => Ok(PinAssignment {
                signal: Signal(*signal),
                gpio: *gpio,
            }),
            _ => Err(DecodeError::Truncated {
                needed: Self::LEN,
                available: buf.len(),
            }),
        }
    }
}

/// An encoded pin map, borrowed: a sequence of 2-byte [`PinAssignment`]
/// entries with no count or terminator (the container gives the length).
///
/// Entries keep their order, and unknown signal ids are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PinMap<'a>(&'a [u8]);

impl<'a> PinMap<'a> {
    /// Validate an encoded pin map. Its length must be a multiple of 2.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, DecodeError> {
        if !bytes.len().is_multiple_of(PinAssignment::LEN) {
            return Err(DecodeError::InvalidValue {
                field: "pin map length",
                value: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            });
        }
        Ok(PinMap(bytes))
    }

    /// The encoded bytes.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.0
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.0.len() / PinAssignment::LEN
    }

    /// Whether the map has no entries.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The entries, in order.
    pub fn iter(&self) -> impl Iterator<Item = PinAssignment> + 'a {
        self.0
            .as_chunks::<{ PinAssignment::LEN }>()
            .0
            .iter()
            .map(|&[signal, gpio]| PinAssignment {
                signal: Signal(signal),
                gpio,
            })
    }

    /// Encoded length of a pin map with these entries.
    pub fn encoded_len(pins: &[PinAssignment]) -> usize {
        pins.len() * PinAssignment::LEN
    }

    /// Encode entries into `out`, returning the length written.
    pub fn encode(pins: &[PinAssignment], out: &mut [u8]) -> Result<usize, EncodeError> {
        let mut w = Writer::new(out);
        for p in pins {
            w.bytes(&p.encode())?;
        }
        Ok(w.len())
    }
}

/// The analyzer firmware version: free-form UTF-8 text such as
/// `0.1.0+g1a2b3c4`, with no length prefix or terminator (the container
/// gives the length).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FirmwareVersion<'a>(pub &'a str);

impl<'a> FirmwareVersion<'a> {
    /// Decode a firmware version. It must be valid UTF-8.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, DecodeError> {
        core::str::from_utf8(bytes)
            .map(FirmwareVersion)
            .map_err(|_| DecodeError::InvalidUtf8)
    }

    /// The encoded bytes.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.0.as_bytes()
    }

    /// The version text.
    pub fn as_str(&self) -> &'a str {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_map_round_trip() {
        let pins = [
            PinAssignment {
                signal: Signal::CLK,
                gpio: 2,
            },
            PinAssignment {
                signal: Signal(0x42),
                gpio: 9,
            },
        ];
        let mut buf = [0u8; 4];
        assert_eq!(PinMap::encode(&pins, &mut buf), Ok(4));
        assert_eq!(buf, [0, 2, 0x42, 9]);
        let map = PinMap::decode(&buf).unwrap();
        assert_eq!(map.len(), 2);
        assert!(map.iter().eq(pins.iter().copied()));
        assert!(PinMap::decode(&buf[..3]).is_err());
        assert!(PinMap::encode(&pins, &mut buf[..3]).is_err());
        assert!(PinMap::decode(&[]).unwrap().is_empty());
    }

    #[test]
    fn firmware_version() {
        assert_eq!(FirmwareVersion::decode(b"0.1.0").unwrap().as_str(), "0.1.0");
        assert_eq!(
            FirmwareVersion::decode(&[0xFF]),
            Err(DecodeError::InvalidUtf8)
        );
    }
}
