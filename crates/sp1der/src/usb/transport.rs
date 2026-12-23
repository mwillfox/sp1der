//! The byte transport under the USB backend: the capture interface's two
//! bulk endpoints, as byte streams, plus a monotonic clock.
//!
//! [`UsbDevice`](super::UsbDevice) does all framing, sequencing and timing
//! on top of this trait, so its logic runs unchanged against the real
//! endpoints ([`NusbTransport`](super::NusbTransport)) and against the mock
//! firmware in the tests. The clock is part of the trait so that the mock
//! can run on virtual time: a test of a 5 s timeout takes no real time.

use std::fmt;
use std::time::Duration;

/// Why a transport call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The device is gone (unplugged, reset or re-enumerated).
    Disconnected(String),
    /// A write did not complete within its timeout.
    WriteTimeout,
    /// Any other USB failure, one line.
    Other(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Disconnected(s) => write!(f, "device disconnected: {s}"),
            TransportError::WriteTimeout => f.write_str("USB write timed out"),
            TransportError::Other(s) => write!(f, "USB error: {s}"),
        }
    }
}

/// Two byte streams and a clock. See the module docs.
pub trait Transport {
    /// Write all of `bytes` to the device (bulk OUT), waiting at most
    /// `timeout`.
    fn write(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), TransportError>;

    /// Read whatever the device sent (bulk IN) into `buf`, waiting at most
    /// `timeout` for the first byte. Returns the number of bytes read; 0
    /// means the timeout passed with nothing received. Never blocks longer
    /// than `timeout`.
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError>;

    /// Monotonic time since the transport was opened.
    fn now(&self) -> Duration;
}
