//! The USB device and the capture interface's command loop.
//!
//! Every byte on the capture interface comes from `sp1der-proto` (AGENTS.md,
//! hard rule 2): its class triple, strings and IDs from
//! `sp1der_proto::usb`, frames from `encode_frame_in_place`, records from
//! `RecordFrames` (the step-by-step form of `send_record_frames`, which
//! checks `MAX_RECORD_BODY`). A send uses one frame buffer.
//!
//! Not here yet: WebUSB and Microsoft OS 2.0 descriptors, CMSIS-DAP and the
//! CDC UART bridge (see `docs/architecture.md`).

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::yield_now;
use embassy_rp::peripherals::USB;
use embassy_rp::usb::{Driver, Endpoint, In, Out};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use embassy_time::{Duration, Instant, with_deadline};
use embassy_usb::driver::{Endpoint as _, EndpointIn as _, EndpointOut as _};
use embassy_usb::types::StringIndex;
use embassy_usb::{Builder, Handler, UsbDevice};
use sp1der_proto::{
    DELIMITER, DecodeError, DeviceInfo, DeviceMessage, DeviceState, ErrorKind, ErrorReport,
    FirmwareVersion, FrameDecoder, HostMessage, MAX_FRAME_LEN, MAX_MESSAGE_LEN, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, PinMap, RecordFrames, RecordRef, Status, VersionInfo, capability,
    encode_frame_in_place, host_type,
};
use static_cell::StaticCell;

use crate::state::{self, Command};
use crate::{capture, pins};

/// Full-speed bulk packet size.
const PACKET: u16 = 64;

/// Capability bits this firmware reports.
pub const CAPABILITIES: u32 =
    capability::PROTOCOL_CAPTURE | capability::SELF_TEST | capability::TRIGGER_CS_FALLING;

/// Firmware version text, as in `DeviceInfo` and `.sp1cap` headers.
pub const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Device facts for `DeviceInfo`, fixed at startup.
pub struct Info {
    /// USB serial number: the RP2350's unique ID in hex.
    pub serial: &'static str,
    /// System clock.
    pub sys_hz: u32,
    pin_map: [u8; pins::CAPTURE_COUNT * 2],
}

impl Info {
    /// Collect the device facts.
    pub fn new(serial: &'static str, sys_hz: u32) -> Self {
        let mut pin_map = [0u8; pins::CAPTURE_COUNT * 2];
        // The buffer has room for exactly PIN_MAP.
        let _ = PinMap::encode(&pins::PIN_MAP, &mut pin_map);
        Info {
            serial,
            sys_hz,
            pin_map,
        }
    }

    fn message(&self, to_seq: u16) -> DeviceMessage<'_> {
        DeviceMessage::Info(DeviceInfo {
            to_seq,
            version: VersionInfo {
                proto_major: PROTOCOL_MAJOR,
                proto_minor: PROTOCOL_MINOR,
                firmware: FirmwareVersion(FIRMWARE_VERSION),
            },
            serial: self.serial,
            hardware: pins::HARDWARE,
            sys_clock_hz: self.sys_hz,
            buffer_bytes: capture::BUFFER_BYTES,
            max_message_len: MAX_MESSAGE_LEN as u16,
            capabilities: CAPABILITIES,
            max_raw_rate_hz: 0,
            // Always even-length, so it decodes.
            pin_map: PinMap::decode(&self.pin_map).unwrap_or_default(),
        })
    }
}

/// The sending side of the capture interface: the bulk IN endpoint, the
/// device's frame `seq`, the one frame buffer, and the link's state.
///
/// **One send, one deadline.** A send (one message, or one record with all
/// its parts) must be done within [`WRITE_TIMEOUT`] of starting, the
/// leading delimiter included. What is left then is dropped.
///
/// **Stalled link.** A send that times out marks the link stalled. While
/// it is, capture data ([`Urgency::Normal`]) is dropped at once, one `seq`
/// used per message or record (however many frames it had), except that every [`PROBE_INTERVAL`] one send first probes the
/// link with a lone `0x00` for at most [`PROBE_TIMEOUT`]. Replies and
/// one-off messages ([`Urgency::Urgent`]) always probe, with the full
/// [`WRITE_TIMEOUT`]. When a probe goes through, the link is back. So a
/// host that stops reading costs the engine one [`WRITE_TIMEOUT`], then at
/// most [`PROBE_TIMEOUT`] per [`PROBE_INTERVAL`] (plus [`WRITE_TIMEOUT`]
/// per urgent message), instead of [`WRITE_TIMEOUT`] per frame. A new
/// capture starts with the link assumed good ([`Tx::reset_link`]).
///
/// **Cut-off frames.** A frame that fails part way has no trailing `0x00`,
/// so the host's decoder would merge it with the next frame and lose both.
/// Before the next frame the sender writes a lone `0x00` (the probe
/// above, or one with the full timeout), which `docs/usb-protocol.md`
/// allows at any time: the host then loses only the cut frame, and sees
/// its `seq` gap.
pub struct Tx {
    ep: Endpoint<'static, USB, In>,
    seq: u16,
    buf: [u8; MAX_FRAME_LEN],
    /// A frame write failed: the host may hold an unterminated frame.
    cut: bool,
    /// A write timed out and no probe has got through since.
    stalled: bool,
    /// While stalled, when the next probe may be sent.
    next_probe: Instant,
    /// When the send in progress must be done.
    deadline: Instant,
}

/// [`Tx`], shared by the command task and the engine. Holding the lock
/// across a record's frames keeps its parts consecutive. Take it with
/// [`lock_for_command`] or [`lock_for_engine`].
pub type SharedTx = Mutex<CriticalSectionRawMutex, Tx>;

/// How long one frame may take to leave the device while the link works.
/// A configured host that stops reading would otherwise block the engine
/// and, through the lock, the command task (hard rule 6).
pub const WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long a probe of a stalled link may take: one USB frame (1 ms) and
/// some margin.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(2);

/// How often a stalled link is probed.
pub const PROBE_INTERVAL: Duration = Duration::from_millis(10);

/// Set while the command task waits for the sender, so the engine, which
/// sends far more often, steps aside between its frames.
static COMMAND_WAITING: AtomicBool = AtomicBool::new(false);

/// The longest the engine steps aside for a waiting command. The command
/// task takes the lock at its next poll; this only bounds the wait.
const STEP_ASIDE_LIMIT: Duration = Duration::from_millis(10);

/// Take the sender for the command task. The engine yields it at its next
/// send boundary, so a command reply (the `Ack` of an `Abort`, say)
/// waits for at most one engine send (`WRITE_TIMEOUT`), not a whole pass.
pub async fn lock_for_command(tx: &SharedTx) -> MutexGuard<'_, CriticalSectionRawMutex, Tx> {
    COMMAND_WAITING.store(true, Ordering::Release);
    let guard = tx.lock().await;
    COMMAND_WAITING.store(false, Ordering::Release);
    guard
}

/// Take the sender for the engine, after letting a waiting command go
/// first (bounded by [`STEP_ASIDE_LIMIT`]).
pub async fn lock_for_engine(tx: &SharedTx) -> MutexGuard<'_, CriticalSectionRawMutex, Tx> {
    let until = Instant::now() + STEP_ASIDE_LIMIT;
    while COMMAND_WAITING.load(Ordering::Acquire) && Instant::now() < until {
        yield_now().await;
    }
    tx.lock().await
}

/// How hard a send tries while the link is stalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// Capture data: dropped at once while the link is stalled, except for
    /// a probe every [`PROBE_INTERVAL`].
    Normal,
    /// A reply or a one-off message (`Armed`, `Finished`, command
    /// replies): always tried, with the full [`WRITE_TIMEOUT`].
    Urgent,
}

impl Tx {
    /// Send one message. Returns `false` if it was not sent whole (see
    /// [`Tx::write`]). The whole send takes at most [`WRITE_TIMEOUT`].
    pub async fn send(&mut self, msg: &DeviceMessage<'_>, urgency: Urgency) -> bool {
        if !self.ready(urgency).await {
            self.seq = self.seq.wrapping_add(1);
            return false;
        }
        match encode_frame_in_place(self.seq, msg, &mut self.buf) {
            Ok(n) => {
                self.seq = self.seq.wrapping_add(1);
                self.write(n).await
            }
            Err(e) => {
                defmt::error!("encode: {}", defmt::Debug2Format(&e));
                false
            }
        }
    }

    /// Send one record, split into parts if it is large. Returns `false`
    /// if any frame was not sent whole; the rest of the record is then
    /// dropped too. The whole record, every part included, gets at most
    /// [`WRITE_TIMEOUT`]: a host too slow for that loses it.
    pub async fn send_record(&mut self, record: &RecordRef<'_>) -> bool {
        if !self.ready(Urgency::Normal).await {
            // One `seq` is enough for the host to see the gap.
            self.seq = self.seq.wrapping_add(1);
            return false;
        }
        let mut frames = match RecordFrames::new(record) {
            Ok(f) => f,
            Err(e) => {
                defmt::error!("record: {}", defmt::Debug2Format(&e));
                return false;
            }
        };
        loop {
            match frames.next_frame(&mut self.seq, &mut self.buf) {
                Ok(Some(n)) => {
                    if !self.write(n).await {
                        return false;
                    }
                }
                Ok(None) => return true,
                Err(e) => {
                    defmt::error!("record frame: {}", defmt::Debug2Format(&e));
                    return false;
                }
            }
        }
    }

    /// Send an error reply.
    pub async fn error(&mut self, to_seq: u16, kind: ErrorKind) -> bool {
        let msg = DeviceMessage::Error(ErrorReport {
            to_seq: Some(to_seq),
            kind,
        });
        self.send(&msg, Urgency::Urgent).await
    }

    /// Forget a stalled link: a new capture tries the host afresh. A
    /// pending delimiter after a cut-off frame is still sent.
    pub fn reset_link(&mut self) {
        self.stalled = false;
    }

    /// Start a send, and say whether a frame may be written now: the link
    /// is not stalled (or a probe just got through), and the host's
    /// decoder is clean (after a cut-off frame, a lone delimiter has gone
    /// out).
    async fn ready(&mut self, urgency: Urgency) -> bool {
        let now = Instant::now();
        self.deadline = now + WRITE_TIMEOUT;
        let probe_until = match (self.stalled, urgency) {
            (true, Urgency::Normal) => {
                if now < self.next_probe {
                    return false;
                }
                self.next_probe = now + PROBE_INTERVAL;
                now + PROBE_TIMEOUT
            }
            (true, Urgency::Urgent) => self.deadline,
            (false, _) if self.cut => self.deadline,
            (false, _) => return true,
        };
        match with_deadline(probe_until, self.ep.write_transfer(&[DELIMITER], false)).await {
            Ok(Ok(())) => {
                if self.stalled {
                    defmt::info!("capture IN link back");
                }
                self.cut = false;
                self.stalled = false;
                true
            }
            Ok(Err(_)) => false,
            Err(_) => {
                self.stall();
                false
            }
        }
    }

    fn stall(&mut self) {
        if !self.stalled {
            defmt::warn!("capture IN write timed out; link stalled, dropping frames");
        }
        self.stalled = true;
        self.next_probe = Instant::now() + PROBE_INTERVAL;
    }

    /// Write one encoded frame, by the current send's deadline. A ZLP ends
    /// a transfer that fills whole packets, so a host read completes at
    /// the end of every frame.
    ///
    /// Returns `false` if the frame was dropped: no host (endpoint
    /// disabled), or not sent by the deadline (the link is then stalled).
    /// Either way the frame may be cut off, so the next frame is preceded
    /// by a delimiter. Its `seq` was used, so the host sees the loss.
    async fn write(&mut self, n: usize) -> bool {
        let frame = self.ep.write_transfer(&self.buf[..n], true);
        match with_deadline(self.deadline, frame).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                defmt::debug!("capture IN endpoint disabled; frame dropped");
                self.cut = true;
                false
            }
            Err(_) => {
                self.cut = true;
                self.stall();
                false
            }
        }
    }
}

struct Strings {
    capture: StringIndex,
}

impl Handler for Strings {
    fn get_string(&mut self, index: StringIndex, _lang_id: u16) -> Option<&str> {
        (index == self.capture).then_some(sp1der_proto::usb::CAPTURE_INTERFACE_NAME)
    }
}

/// Build the USB device with the capture interface. Returns the device
/// (to run in its own task), the shared sender and the OUT endpoint.
pub fn build(
    driver: Driver<'static, USB>,
    serial: &'static str,
) -> (
    UsbDevice<'static, Driver<'static, USB>>,
    &'static SharedTx,
    Endpoint<'static, USB, Out>,
) {
    use sp1der_proto::usb::*;

    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 64]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
    static STRINGS: StaticCell<Strings> = StaticCell::new();
    static TX: StaticCell<SharedTx> = StaticCell::new();

    let mut config = embassy_usb::Config::new(VENDOR_ID, PRODUCT_ID);
    config.manufacturer = Some(MANUFACTURER);
    config.product = Some(PRODUCT);
    config.serial_number = Some(serial);
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    let mut builder = Builder::new(
        driver,
        config,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 64]),
        &mut [],
        CONTROL_BUF.init([0; 64]),
    );
    let mut function = builder.function(CAPTURE_CLASS, CAPTURE_SUBCLASS, CAPTURE_PROTOCOL);
    let mut interface = function.interface();
    let name = interface.string();
    let mut alt = interface.alt_setting(
        CAPTURE_CLASS,
        CAPTURE_SUBCLASS,
        CAPTURE_PROTOCOL,
        Some(name),
    );
    let ep_out = alt.endpoint_bulk_out(None, PACKET);
    let ep_in = alt.endpoint_bulk_in(None, PACKET);
    drop(function);
    builder.handler(STRINGS.init(Strings { capture: name }));

    let tx = TX.init(Mutex::new(Tx {
        ep: ep_in,
        seq: 0,
        buf: [0; MAX_FRAME_LEN],
        cut: false,
        stalled: false,
        next_probe: Instant::from_ticks(0),
        deadline: Instant::from_ticks(0),
    }));
    (builder.build(), tx, ep_out)
}

/// Run the USB device.
#[embassy_executor::task]
pub async fn device_task(mut device: UsbDevice<'static, Driver<'static, USB>>) -> ! {
    device.run().await
}

/// Read commands from the capture interface and answer them. `Arm` and
/// `SelfTest` go to the engine, which replies itself.
#[embassy_executor::task]
pub async fn command_task(
    mut ep: Endpoint<'static, USB, Out>,
    tx: &'static SharedTx,
    info: &'static Info,
) -> ! {
    let mut decoder = FrameDecoder::<MAX_MESSAGE_LEN>::new();
    let mut packet = [0u8; PACKET as usize];
    loop {
        ep.wait_enabled().await;
        decoder.reset();
        loop {
            let Ok(n) = ep.read(&mut packet).await else {
                break; // Disconnected or reconfigured.
            };
            let mut input = &packet[..n];
            while !input.is_empty() {
                let (used, event) = decoder.feed(input);
                input = &input[used..];
                let (seq, msg) = match event {
                    Some(Ok(frame)) => (frame.header.seq, HostMessage::from_frame(&frame)),
                    Some(Err(e)) => {
                        defmt::debug!("bad frame: {}", defmt::Debug2Format(&e));
                        continue;
                    }
                    None => continue,
                };
                handle(seq, msg, tx, info).await;
            }
        }
    }
}

async fn handle(seq: u16, msg: Result<HostMessage, DecodeError>, tx: &SharedTx, info: &Info) {
    let msg = match msg {
        Ok(msg) => msg,
        Err(e) => {
            let kind = match e {
                DecodeError::IncompatibleVersion { .. } => ErrorKind::IncompatibleVersion {
                    device_major: PROTOCOL_MAJOR,
                },
                DecodeError::UnknownMessage { msg_type } => ErrorKind::UnknownMessage { msg_type },
                _ => ErrorKind::Malformed,
            };
            lock_for_command(tx).await.error(seq, kind).await;
            return;
        }
    };
    match msg {
        // A reply the host does not read in time is dropped; the host
        // times out and asks again (hard rule 6).
        HostMessage::GetInfo(_) => {
            lock_for_command(tx)
                .await
                .send(&info.message(seq), Urgency::Urgent)
                .await;
        }
        HostMessage::GetStatus => {
            use core::sync::atomic::Ordering::Relaxed;
            let status = Status {
                to_seq: seq,
                state: state::state(),
                power_enabled: false,
                device_time_ns: state::device_time_ns(Instant::now()),
                buffer_used: state::BUFFER_USED.load(Relaxed),
                transactions: state::TRANSACTIONS.load(Relaxed),
                lost: state::LOST.load(Relaxed),
                overflows: state::OVERFLOWS.load(Relaxed),
            };
            lock_for_command(tx)
                .await
                .send(&DeviceMessage::Status(status), Urgency::Urgent)
                .await;
        }
        HostMessage::SetPower(_) => {
            let kind = ErrorKind::Unsupported {
                msg_type: host_type::SET_POWER,
            };
            lock_for_command(tx).await.error(seq, kind).await;
        }
        HostMessage::Abort => {
            if state::state() == DeviceState::IDLE {
                lock_for_command(tx)
                    .await
                    .error(seq, ErrorKind::NotActive)
                    .await;
            } else {
                // Ack first: the engine's Finished must follow it.
                lock_for_command(tx)
                    .await
                    .send(&DeviceMessage::Ack { to_seq: seq }, Urgency::Urgent)
                    .await;
                state::ABORT.signal(());
            }
        }
        HostMessage::Arm(cfg) => start(seq, DeviceState::ARMED, Command::Arm(seq, cfg), tx).await,
        HostMessage::SelfTest(cfg) => {
            start(seq, DeviceState::SELF_TEST, Command::SelfTest(seq, cfg), tx).await
        }
    }
}

async fn start(seq: u16, to: DeviceState, cmd: Command, tx: &SharedTx) {
    match state::claim(to) {
        Ok(()) => {
            state::ABORT.reset();
            state::COMMANDS.send(cmd).await;
        }
        Err(current) => {
            lock_for_command(tx)
                .await
                .error(seq, ErrorKind::Busy { state: current })
                .await;
        }
    }
}
