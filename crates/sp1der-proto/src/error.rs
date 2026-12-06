//! Error types shared by every decoder and encoder in this crate.

use core::fmt;

/// Errors from decoding a record, header field value or message payload.
///
/// Decoders never panic: every malformed input maps to one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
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
    /// A field holds a value outside its defined range.
    InvalidValue {
        /// Which field.
        field: &'static str,
        /// The value found.
        value: u32,
    },
    /// A text field is not valid UTF-8.
    InvalidUtf8,
    /// A length is larger than the limit for its field.
    TooLong {
        /// Which field.
        field: &'static str,
        /// The length found.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// The message type is not one this version defines for this direction.
    UnknownMessage {
        /// The message type byte.
        msg_type: u8,
    },
    /// The frame was sent with a protocol major version this build does not
    /// speak.
    IncompatibleVersion {
        /// The frame's major version.
        major: u8,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
            DecodeError::InvalidValue { field, value } => {
                write!(f, "invalid {field}: {value}")
            }
            DecodeError::InvalidUtf8 => write!(f, "text is not valid UTF-8"),
            DecodeError::TooLong { field, len, max } => {
                write!(f, "{field} is {len} bytes, limit is {max}")
            }
            DecodeError::UnknownMessage { msg_type } => {
                write!(f, "unknown message type {msg_type:#04x}")
            }
            DecodeError::IncompatibleVersion { major } => write!(
                f,
                "peer speaks protocol {major}.x, this build speaks {}.x",
                crate::PROTOCOL_MAJOR
            ),
        }
    }
}

impl core::error::Error for DecodeError {}

/// Errors from encoding into a caller-provided buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeError {
    /// The output buffer is too small.
    BufferTooSmall {
        /// Bytes needed.
        needed: usize,
        /// Bytes available.
        available: usize,
    },
    /// A value is too long for its length field or for a message.
    TooLong {
        /// Which field.
        field: &'static str,
        /// The length given.
        len: usize,
        /// The limit.
        max: usize,
    },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::BufferTooSmall { needed, available } => {
                write!(f, "buffer too small: need {needed} bytes, have {available}")
            }
            EncodeError::TooLong { field, len, max } => {
                write!(f, "{field} is {len} bytes, limit is {max}")
            }
        }
    }
}

impl core::error::Error for EncodeError {}
