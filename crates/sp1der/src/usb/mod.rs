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

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub use backend::{SelfTestError, UsbDevice, hz_text};
pub use nusb_transport::NusbTransport;

/// Environment variable that turns USB access off: with it set (to
/// anything but empty or `0`), [`open`] fails at once without touching
/// USB. The CLI tests set it, so `cargo test` never opens an analyzer that
/// happens to be attached.
pub const NO_USB_ENV: &str = "SP1DER_NO_USB";

/// The longest listing, opening and claiming the device may take. These
/// `nusb` calls take no timeout, so they run on a helper thread.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Find the analyzer (by serial number, or the only one attached), open it
/// and run the open sequence.
pub fn open(serial: Option<&str>) -> Result<UsbDevice<NusbTransport>, String> {
    if std::env::var_os(NO_USB_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        return Err(format!(
            "USB access is turned off ({NO_USB_ENV} is set); use --sim or --sim-replay FILE"
        ));
    }
    let serial = serial.map(str::to_string);
    let (tx, rx) = mpsc::channel();
    // If the OS never answers, the thread is left behind; the process
    // exits after reporting the error.
    thread::spawn(move || {
        let r = nusb_transport::list()
            .and_then(|c| nusb_transport::select(c, serial.as_deref()))
            .and_then(|c| NusbTransport::open(&c).map(|t| (c.label(), t)));
        let _ = tx.send(r);
    });
    let (label, transport) = rx.recv_timeout(OPEN_TIMEOUT).map_err(|_| {
        format!(
            "the OS did not list or open the analyzer within {}s",
            OPEN_TIMEOUT.as_secs()
        )
    })??;
    UsbDevice::open(transport).map_err(|e| format!("analyzer {label}: {e}"))
}
