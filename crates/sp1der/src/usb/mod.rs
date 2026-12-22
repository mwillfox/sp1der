//! The USB device backend: [`UsbDevice`] implements the `Device` interface
//! of `sp1der_core::device` over the analyzer's capture interface.
//!
//! It lives in the `sp1der` binary, not in `sp1der-core`, because it needs
//! the OS (USB access through `nusb`, the system clock), and `sp1der-core`
//! must stay OS-free so it builds for WASM. The CLI and the planned MCP
//! server (`sp1der mcp`) are the same binary, so they share it without a
//! separate crate.
//!
//! - [`transport`]: the [`Transport`](transport::Transport) trait (two byte streams and a clock)
//!   that the backend runs on.
//! - [`nusb_transport`]: the real transport, and device discovery by the
//!   capture interface's class triple.
//! - [`backend`]: the protocol logic: framing, the open sequence, `seq`
//!   tracking, damage reporting, bounded waits and the self-test command.
//! - `mock` (tests only): a scripted firmware on virtual time, so all of
//!   the above is tested without hardware.

pub mod backend;
#[cfg(test)]
mod mock;
pub mod nusb_transport;
#[cfg(test)]
// Scripts are built step by step on a default config.
#[allow(clippy::field_reassign_with_default)]
mod tests;
pub mod transport;

pub use backend::{SelfTestError, UsbDevice, hz_text};
pub use nusb_transport::NusbTransport;

/// Find the analyzer (by serial number, or the only one attached), open it
/// and run the open sequence.
pub fn open(serial: Option<&str>) -> Result<UsbDevice<NusbTransport>, String> {
    let candidate = nusb_transport::select(nusb_transport::list()?, serial)?;
    let label = candidate.label();
    let transport = NusbTransport::open(&candidate)?;
    UsbDevice::open(transport).map_err(|e| format!("analyzer {label}: {e}"))
}
