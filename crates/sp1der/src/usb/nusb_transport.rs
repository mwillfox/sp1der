//! [`Transport`] over the capture interface's bulk endpoints, with `nusb`.
//!
//! The capture interface is found by its class triple
//! (`sp1der_proto::usb::is_capture_interface`), never by interface number,
//! so it never collides with the CMSIS-DAP interface of the same device.
//!
//! Bounded waits (hard rule 6): reads and writes wait at most their
//! timeout. Listing, opening and claiming are `nusb` calls without a
//! timeout; [`super::open`] runs them on a helper thread and gives up after
//! [`super::OPEN_TIMEOUT`].

use std::time::{Duration, Instant};

use nusb::descriptors::TransferType;
use nusb::transfer::{Bulk, Direction, In, Out, TransferError};
use nusb::{Endpoint, Interface, MaybeFuture};
use sp1der_proto::usb;

use super::transport::{Transport, TransportError};

/// Bytes requested by each bulk IN transfer: 64 full-speed packets. A
/// transfer completes early at the end of every frame (a short packet or a
/// zero-length packet).
const IN_TRANSFER_LEN: usize = 4096;

/// Bulk IN transfers kept queued with the OS at all times, so the host
/// controller keeps taking the device's packets between [`Transport::read`]
/// calls. The firmware drops a frame the host does not take within 250 ms.
/// Each transfer ends at a frame boundary, so this is how many frames the
/// host buffers while nobody reads: 32 frames, up to 64 KiB, about 65 ms of
/// a full-speed stream at its fastest, more when frames are small. Longer
/// pauses still lose data, reported as overflow.
const IN_QUEUE: usize = 32;

/// After a cancelled write, how long to wait for the cancellation to
/// complete before giving up on the endpoint.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(1);

/// Where to look when no analyzer is found.
const HINT: &str = "see docs/dev-environment.md (udev rules, and usbipd under WSL2)";

/// Most analyzers listed in a "more than one found" error.
const MAX_LISTED: usize = 8;

/// One analyzer found on the bus.
#[derive(Debug, Clone)]
pub struct Candidate {
    info: nusb::DeviceInfo,
    interface: u8,
}

impl Candidate {
    /// The USB serial number, if the device reports one.
    pub fn serial(&self) -> Option<&str> {
        self.info.serial_number()
    }

    /// One-line description: serial, bus and address, VID:PID.
    pub fn label(&self) -> String {
        format!(
            "serial {:?} (bus {} address {}, {:04x}:{:04x})",
            self.serial().unwrap_or("-"),
            self.info.busnum(),
            self.info.device_address(),
            self.info.vendor_id(),
            self.info.product_id()
        )
    }
}

/// List every attached USB device with a capture interface.
pub fn list() -> Result<Vec<Candidate>, String> {
    let devices = nusb::list_devices().wait().map_err(|e| {
        format!(
            "cannot list USB devices: {e}; for no hardware, use --sim or --sim-replay FILE; {HINT}"
        )
    })?;
    Ok(devices
        .filter_map(|info| {
            let interface = info
                .interfaces()
                .find(|i| usb::is_capture_interface(i.class(), i.subclass(), i.protocol()))?
                .interface_number();
            Some(Candidate { info, interface })
        })
        .collect())
}

/// Pick the analyzer to use: the one whose serial number is `serial`, or
/// the only one attached.
pub fn select(candidates: Vec<Candidate>, serial: Option<&str>) -> Result<Candidate, String> {
    let what = format!(
        "USB interface class {:02x}/{:02x}/{:02x}",
        usb::CAPTURE_CLASS,
        usb::CAPTURE_SUBCLASS,
        usb::CAPTURE_PROTOCOL
    );
    if let Some(want) = serial {
        let n = candidates.len();
        return candidates
            .into_iter()
            .find(|c| c.serial() == Some(want))
            .ok_or_else(|| {
                format!("no SP1der analyzer with serial {want:?} ({n} analyzers found); {HINT}")
            });
    }
    match candidates.len() {
        0 => Err(format!(
            "no SP1der analyzer found (looked for {what}); for no hardware, use --sim or --sim-replay FILE; {HINT}"
        )),
        1 => Ok(candidates.into_iter().next().expect("one candidate")),
        n => {
            let shown: Vec<String> = candidates
                .iter()
                .take(MAX_LISTED)
                .map(Candidate::label)
                .collect();
            let more = n.saturating_sub(MAX_LISTED);
            let more = if more > 0 {
                format!(", +{more} more")
            } else {
                String::new()
            };
            Err(format!(
                "{n} SP1der analyzers found; choose one with --device SERIAL: {}{more}",
                shown.join(", ")
            ))
        }
    }
}

/// The capture interface's bulk endpoints.
pub struct NusbTransport {
    // Keeps the interface claimed while the endpoints are in use.
    _interface: Interface,
    ep_in: Endpoint<Bulk, In>,
    ep_out: Endpoint<Bulk, Out>,
    /// Bytes of the last IN transfer not yet returned by `read`.
    pending: Vec<u8>,
    pos: usize,
    started: Instant,
}

impl NusbTransport {
    /// Open the device and claim its capture interface.
    pub fn open(c: &Candidate) -> Result<Self, String> {
        let label = c.label();
        let device = c
            .info
            .open()
            .wait()
            .map_err(|e| format!("cannot open the analyzer {label}: {e}; check its udev rule (docs/dev-environment.md)"))?;
        let interface = device.claim_interface(c.interface).wait().map_err(|e| {
            format!(
                "cannot claim the capture interface of {label}: {e}; is another program using it?"
            )
        })?;
        let (mut addr_in, mut addr_out) = (None, None);
        if let Some(desc) = interface.descriptor() {
            for ep in desc.endpoints() {
                if ep.transfer_type() != TransferType::Bulk {
                    continue;
                }
                match ep.direction() {
                    Direction::In => addr_in = addr_in.or(Some(ep.address())),
                    Direction::Out => addr_out = addr_out.or(Some(ep.address())),
                }
            }
        }
        let (Some(addr_in), Some(addr_out)) = (addr_in, addr_out) else {
            return Err(format!(
                "the capture interface of {label} has no bulk IN and OUT endpoint pair"
            ));
        };
        let ep_err = |e: nusb::Error| format!("cannot open an endpoint of {label}: {e}");
        let mut ep_in = interface.endpoint::<Bulk, In>(addr_in).map_err(ep_err)?;
        let ep_out = interface.endpoint::<Bulk, Out>(addr_out).map_err(ep_err)?;
        let len = IN_TRANSFER_LEN.next_multiple_of(ep_in.max_packet_size().max(1));
        while ep_in.pending() < IN_QUEUE {
            let buf = ep_in.allocate(len);
            ep_in.submit(buf);
        }
        Ok(NusbTransport {
            _interface: interface,
            ep_in,
            ep_out,
            pending: Vec::with_capacity(len),
            pos: 0,
            started: Instant::now(),
        })
    }
}

fn transfer_error(e: TransferError) -> TransportError {
    match e {
        TransferError::Disconnected => TransportError::Disconnected("USB transfer failed".into()),
        e => TransportError::Other(e.to_string()),
    }
}

impl Transport for NusbTransport {
    fn write(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), TransportError> {
        // Not `transfer_blocking`: after a cancel it waits for the
        // cancellation with no bound. Here every wait has one.
        if self.ep_out.pending() > 0 {
            // A write cancelled earlier has still not come back.
            match self.ep_out.wait_next_complete(timeout) {
                Some(_) => {}
                None => return Err(TransportError::WriteTimeout),
            }
        }
        self.ep_out.submit(bytes.to_vec().into());
        let Some(done) = self.ep_out.wait_next_complete(timeout) else {
            self.ep_out.cancel_all();
            // Collect it if the cancellation completes soon; if not, the
            // next write waits for it first.
            let _ = self.ep_out.wait_next_complete(CANCEL_TIMEOUT);
            return Err(TransportError::WriteTimeout);
        };
        match done.status {
            Ok(()) => Ok(()),
            Err(TransferError::Cancelled) => Err(TransportError::WriteTimeout),
            Err(e) => Err(transfer_error(e)),
        }
    }

    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        if self.pos >= self.pending.len() {
            if self.ep_in.pending() == 0 {
                return Err(TransportError::Other("no IN transfer queued".into()));
            }
            let Some(done) = self.ep_in.wait_next_complete(timeout) else {
                return Ok(0);
            };
            let n = done.actual_len.min(done.buffer.len());
            self.pending.clear();
            self.pending.extend_from_slice(&done.buffer[..n]);
            self.pos = 0;
            let status = done.status;
            let mut again = done.buffer;
            again.clear();
            self.ep_in.submit(again);
            if let Err(e) = status
                && n == 0
            {
                return Err(transfer_error(e));
            }
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }
}
