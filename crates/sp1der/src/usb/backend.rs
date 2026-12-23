//! [`UsbDevice`]: the [`Device`] interface over the USB wire protocol.
//!
//! Every byte is framed, checked and decoded with `sp1der-proto` (AGENTS.md,
//! hard rule 2); this module only decides what to send and what the
//! replies mean. It follows `docs/usb-protocol.md`:
//!
//! - **Opening** sends a lone `0x00`, then `GetInfo`, and drops everything
//!   until the `DeviceInfo` whose `to_seq` matches. It caches that info,
//!   maps the device clock to wall-clock time with `GetStatus`, and stops a
//!   capture left running by an earlier session (`Abort`, then drain until
//!   `Finished`).
//! - **Damage** (frame errors, `seq` gaps, undecodable frames, broken
//!   record parts) during a capture becomes an overflow record with an
//!   unknown count at that point in the stream. When `Finished` reports
//!   more transactions than arrived, one more overflow record carries the
//!   known difference. Loss is never silent.
//! - **Waits are bounded** (hard rule 6). Every reply has a timeout. While
//!   a capture runs and nothing arrives, the host polls `GetStatus`; a
//!   device that stops answering, or that reports idle when its `Finished`
//!   never arrived, ends the capture as truncated.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sp1der_core::device::{
    Armed, CaptureEnd, CaptureMode, CaptureRequest, CaptureState, Device, DeviceError, DeviceInfo,
    OperatorAction, Progress, StopReason, Transport as Link, Trigger, TriggerKind, duration_text,
    validate_request,
};
use sp1der_core::model::{Record, Transaction};
use sp1der_core::sp1cap::Header;
use sp1der_proto::{
    self as proto, ArgField, ArmConfig, BytePattern, ChipSelect, DeviceMessage, DeviceState,
    Direction, EdgeSelect, ErrorKind, FinishReason, Frame, FrameDecoder, HostMessage,
    MAX_FRAME_LEN, MAX_MESSAGE_LEN, MAX_RECORD_BODY, Message, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    PinAssignment, ProtocolLimits, RecordAssembler, RecordRef, Refusal, SelfTestConfig, SeqEvent,
    SeqTracker, VersionInfo, capability, device_type, encode_frame, host_type,
};

use super::transport::{Transport, TransportError};

/// How long one USB write may take.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the host waits for the reply to a command.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(1);

/// `GetInfo` attempts at open, each with a new `seq`.
pub const INFO_ATTEMPTS: u32 = 3;

/// How long the reply to `SelfTest` may take: the firmware first watches
/// CLK for at least `SELF_TEST_WATCH_MS`.
pub const SELF_TEST_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// At open, how long a capture left running by an earlier session may take
/// to stop. The firmware's final drain alone has a 2 s budget.
pub const OPEN_ABORT_TIMEOUT: Duration = Duration::from_secs(5);

/// During a capture, poll `GetStatus` after this long with nothing
/// received.
pub const LIVENESS_IDLE: Duration = Duration::from_secs(2);

/// Unanswered status polls in a row before the capture is declared broken.
pub const LIVENESS_ATTEMPTS: u32 = 3;

/// Bytes one [`Device::wait`] call reads at most before it returns early,
/// so a fast stream cannot keep one call busy or grow the record buffer
/// without bound between drains.
pub const WAIT_MAX_BYTES: usize = 4 << 20;

/// Replies kept for matching by `to_seq`; older ones are dropped.
const MAX_REPLIES: usize = 16;

/// Most damage events kept as text for the summary.
const MAX_DAMAGE_NOTES: usize = 4;

/// A reply to a command, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reply {
    Ack,
    Error(ErrorKind),
    Info(Box<InfoOwned>),
    /// A `DeviceInfo` of another major version: only its version-stable
    /// prefix is readable.
    Incompatible {
        major: u8,
        minor: u8,
        firmware: String,
    },
    Status(proto::Status),
    Armed(proto::Armed),
}

/// [`proto::DeviceInfo`], owned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct InfoOwned {
    major: u8,
    minor: u8,
    firmware: String,
    serial: String,
    hardware: String,
    sys_clock_hz: u32,
    buffer_bytes: u32,
    max_message_len: u16,
    capabilities: u32,
    pins: Vec<PinAssignment>,
}

impl InfoOwned {
    fn from_proto(i: &proto::DeviceInfo<'_>) -> Self {
        InfoOwned {
            major: i.version.proto_major,
            minor: i.version.proto_minor,
            firmware: i.version.firmware.as_str().to_string(),
            serial: i.serial.to_string(),
            hardware: i.hardware.to_string(),
            sys_clock_hz: i.sys_clock_hz,
            buffer_bytes: i.buffer_bytes,
            max_message_len: i.max_message_len,
            capabilities: i.capabilities,
            pins: i.pin_map.iter().collect(),
        }
    }

    fn has(&self, bits: u32) -> bool {
        self.capabilities & bits == bits
    }

    fn to_core(&self) -> DeviceInfo {
        let name = if self.hardware.is_empty() {
            proto::usb::PRODUCT.to_string()
        } else {
            format!("{} ({})", proto::usb::PRODUCT, self.hardware)
        };
        let mut triggers = vec![TriggerKind::Immediate];
        for (bit, kind) in [
            (capability::TRIGGER_CS_FALLING, TriggerKind::CsFall),
            (capability::TRIGGER_PATTERN, TriggerKind::Pattern),
            (capability::TRIGGER_INT_EDGE, TriggerKind::IntEdge),
        ] {
            if self.has(bit) {
                triggers.push(kind);
            }
        }
        let yes = |bit| if self.has(bit) { "yes" } else { "no" };
        DeviceInfo {
            name,
            transport: Link::Usb,
            firmware: Some(self.firmware.clone()),
            serial: (!self.serial.is_empty()).then(|| self.serial.clone()),
            pin_map: self.pins.clone(),
            buffer_bytes: Some(self.buffer_bytes),
            nominal_clock_hz: None,
            modes: if self.has(capability::PROTOCOL_CAPTURE) {
                vec![CaptureMode::Protocol]
            } else {
                Vec::new()
            },
            triggers,
            detail: Some(format!(
                "protocol {}.{}, system clock {}, max frame {} bytes, self-test {}, DUT reset {}, power monitor {}",
                self.major,
                self.minor,
                hz_text(self.sys_clock_hz),
                self.max_message_len,
                yes(capability::SELF_TEST),
                yes(capability::DUT_RESET),
                yes(capability::POWER_MONITOR),
            )),
        }
    }
}

/// Format a frequency compactly: `27MHz`, `1.5MHz`, `500kHz`, `1200Hz`.
pub fn hz_text(hz: u32) -> String {
    let (unit, div) = if hz >= 1_000_000 {
        ("MHz", 1_000_000)
    } else if hz >= 1_000 {
        ("kHz", 1_000)
    } else {
        return format!("{hz}Hz");
    };
    let whole = hz / div;
    let frac = hz % div;
    if frac == 0 {
        format!("{whole}{unit}")
    } else {
        // Up to 3 decimals, trailing zeros dropped.
        let digits = format!("{:03}", frac * 1_000 / div);
        let digits = digits.trim_end_matches('0');
        if digits.is_empty() {
            // A fraction below the third decimal.
            format!("{whole}{unit}")
        } else {
            format!("{whole}.{digits}{unit}")
        }
    }
}

/// The name of an argument field in an `InvalidArgument` error.
fn field_name(f: ArgField) -> &'static str {
    match f {
        ArgField::TRIGGER_TIMEOUT => "trigger timeout",
        ArgField::TRIGGER => "trigger",
        ArgField::PATTERN => "pattern",
        ArgField::SAMPLE_RATE => "sample rate",
        ArgField::SAMPLES => "samples",
        ArgField::PRETRIGGER => "pre-trigger samples",
        ArgField::CHANNELS => "channels",
        ArgField::CLOCK => "self-test clock",
        ArgField::POWER_PERIOD => "power period",
        ArgField::TRANSACTIONS => "transactions",
        ArgField::MAX_DURATION => "max duration",
        _ => "unknown field",
    }
}

/// The protocol name of a self-test refusal reason, verbatim from
/// `docs/usb-protocol.md`, or `reason N` for one this version does not
/// know.
pub fn refusal_name(r: Refusal) -> String {
    match r {
        Refusal::CLOCK_ACTIVITY => "ClockActivity".into(),
        Refusal::DUT_NOT_IN_RESET => "DutNotInReset".into(),
        Refusal::DUT_RESET_UNAVAILABLE => "DutResetUnavailable".into(),
        Refusal::CONSOLE_POWERED => "ConsolePowered".into(),
        Refusal(n) => format!("reason {n}"),
    }
}

/// What a refusal's detail value means.
pub fn refusal_detail(r: Refusal, detail: u32) -> String {
    match r {
        Refusal::CLOCK_ACTIVITY => format!("{detail} clock edges seen on CLK"),
        Refusal::DUT_NOT_IN_RESET => format!("DUT supply at {detail} mV"),
        Refusal::DUT_RESET_UNAVAILABLE => "the analyzer cannot hold the DUT in reset".into(),
        Refusal::CONSOLE_POWERED => format!("SP1 3.3 V at {detail} mV"),
        _ => format!("detail {detail}"),
    }
}

/// One line for a device error.
pub fn error_text(k: &ErrorKind) -> String {
    match *k {
        ErrorKind::UnknownMessage { msg_type } => {
            format!("UnknownMessage (type {msg_type:#04x})")
        }
        ErrorKind::Malformed => "Malformed".into(),
        ErrorKind::InvalidArgument { field } => {
            format!("InvalidArgument ({}, field {})", field_name(field), field.0)
        }
        ErrorKind::Busy { state } => format!("Busy (device state {})", state.0),
        ErrorKind::NotActive => "NotActive".into(),
        ErrorKind::IncompatibleVersion { device_major } => {
            format!("IncompatibleVersion (device protocol {device_major}.x)")
        }
        ErrorKind::SelfTestRefused { reason, detail } => format!(
            "SelfTestRefused: {} ({})",
            refusal_name(reason),
            refusal_detail(reason, detail)
        ),
        ErrorKind::Unsupported { msg_type } => format!("Unsupported (type {msg_type:#04x})"),
        ErrorKind::Internal { code } => format!("Internal (code {code})"),
        ErrorKind::Other { code, reason, arg } => {
            format!("error code {code} (reason {reason}, arg {arg})")
        }
    }
}

fn device_error(k: &ErrorKind) -> DeviceError {
    match k {
        ErrorKind::Busy { .. } => DeviceError::Busy,
        ErrorKind::Unsupported { .. } => DeviceError::Unsupported(error_text(k)),
        ErrorKind::InvalidArgument { .. } => DeviceError::InvalidRequest(error_text(k)),
        _ => DeviceError::Rejected(error_text(k)),
    }
}

fn transport_error(e: TransportError) -> DeviceError {
    match e {
        TransportError::WriteTimeout => {
            DeviceError::Timeout("the device did not accept a command".into())
        }
        e => DeviceError::Disconnected(e.to_string()),
    }
}

fn ms_ceil(d: Duration) -> u32 {
    let ms = d.as_nanos().div_ceil(1_000_000);
    u32::try_from(ms).unwrap_or(u32::MAX).max(1)
}

/// Why [`UsbDevice::self_test`] did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfTestError {
    /// The firmware refused for safety (hard rule 1). The generator never
    /// started and no line was driven.
    Refused {
        /// Why.
        reason: Refusal,
        /// Reason-specific detail.
        detail: u32,
    },
    /// Anything else.
    Device(DeviceError),
}

impl std::fmt::Display for SelfTestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SelfTestError::Refused { reason, detail } => write!(
                f,
                "self-test refused by the device: {} ({})",
                refusal_name(*reason),
                refusal_detail(*reason, *detail)
            ),
            SelfTestError::Device(e) => e.fmt(f),
        }
    }
}

/// What the running command is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Capture,
    SelfTest { clock_hz: u32 },
}

/// One armed capture or self-test.
#[derive(Debug)]
struct Run {
    kind: RunKind,
    cmd_seq: u16,
    /// Host time when the command was sent.
    started: Duration,
    armed_dev_ns: Option<u64>,
    triggered: bool,
    trigger_dev_ns: Option<u64>,
    end: Option<CaptureEnd>,
    buffer: VecDeque<Record>,
    transactions: u64,
    overflows: u64,
    lost: u64,
    unknown: u64,
    last_ts: u64,
    /// Stream damage seen before the trigger: the lost frame may have been
    /// `Triggered` itself.
    damage_before_trigger: bool,
    /// The last record is an overflow the host added for damage. One loss
    /// often shows twice (a bad frame, then the `seq` gap after it), so
    /// more damage before the next record adds no second overflow.
    damage_reported: bool,
    /// Overflow records the host added for damage (unknown count). Once
    /// `Finished` gives the device's transaction count, the number of
    /// transactions lost is known exactly, so these no longer count as
    /// unknown.
    host_unknown: u64,
    device_error: Option<String>,
    damage: Vec<String>,
}

impl Run {
    fn new(kind: RunKind, cmd_seq: u16, started: Duration) -> Self {
        Run {
            kind,
            cmd_seq,
            started,
            armed_dev_ns: None,
            triggered: false,
            trigger_dev_ns: None,
            end: None,
            buffer: VecDeque::new(),
            transactions: 0,
            overflows: 0,
            lost: 0,
            unknown: 0,
            last_ts: 0,
            damage_before_trigger: false,
            damage_reported: false,
            host_unknown: 0,
            device_error: None,
            damage: Vec::new(),
        }
    }

    fn active(&self) -> bool {
        self.end.is_none()
    }

    fn push(&mut self, r: Record) {
        match &r {
            Record::Transaction(t) => {
                self.transactions += 1;
                self.last_ts = self.last_ts.max(t.timestamp_ns);
            }
            Record::Overflow(o) => {
                self.overflows += 1;
                if o.lost == 0 {
                    self.unknown += 1;
                } else {
                    self.lost += u64::from(o.lost);
                }
                self.last_ts = self.last_ts.max(o.timestamp_ns);
            }
            Record::Edge(e) => self.last_ts = self.last_ts.max(e.timestamp_ns),
            Record::Unknown { .. } => {}
        }
        self.damage_reported = false;
        self.buffer.push_back(r);
    }

    fn overflow(&mut self, lost: u32) {
        let ts = self.last_ts;
        self.push(Record::Overflow(proto::OverflowRecord {
            timestamp_ns: ts,
            lost,
        }));
    }

    /// A record arrived. One with no `Triggered` before it means that
    /// message was lost: the capture did trigger, at an unknown time.
    fn record(&mut self, r: Record) {
        if !self.triggered {
            self.triggered = true;
            if self.damage_before_trigger {
                self.overflow(0);
                self.host_unknown += 1;
            }
        }
        self.push(r);
    }

    fn damaged(&mut self, what: String) {
        if !self.active() {
            return;
        }
        if self.damage.len() < MAX_DAMAGE_NOTES {
            self.damage.push(what);
        }
        if self.triggered {
            if !self.damage_reported {
                self.overflow(0);
                self.host_unknown += 1;
                self.damage_reported = true;
            }
        } else {
            self.damage_before_trigger = true;
        }
    }

    fn finished(&mut self, f: &proto::Finished) {
        if !self.active() {
            return;
        }
        let missing = u64::from(f.transactions).saturating_sub(self.transactions);
        if missing > 0 {
            // The device recorded these but they never arrived. A trigger
            // must have fired for the device to record anything.
            self.triggered = true;
            self.overflow(u32::try_from(missing).unwrap_or(u32::MAX));
        }
        if self.host_unknown > 0 {
            // The device's count settles how many transactions the stream
            // damage cost: `missing`, in the record above (none if 0). The
            // earlier unknown-count records stay in the stream to mark
            // where the damage was, but are not "more" lost transactions.
            self.unknown = self.unknown.saturating_sub(self.host_unknown);
            if self.damage.len() < MAX_DAMAGE_NOTES + 1 {
                self.damage.push(format!(
                    "the device's Finished count settles the loss: {missing} transactions did not arrive, including those at the earlier damage points"
                ));
            }
            self.host_unknown = 0;
        }
        let end = match f.reason {
            FinishReason::LIMIT => CaptureEnd::Complete(StopReason::MaxTransactions),
            FinishReason::DURATION => CaptureEnd::Complete(StopReason::MaxDuration),
            FinishReason::SELF_TEST_DONE => CaptureEnd::Complete(StopReason::EndOfSource),
            FinishReason::TRIGGER_TIMEOUT if missing == 0 && !self.triggered => {
                CaptureEnd::TriggerTimeout
            }
            FinishReason::TRIGGER_TIMEOUT => CaptureEnd::Truncated {
                detail: "the device reported a trigger timeout after recording data".into(),
            },
            FinishReason::ABORTED => CaptureEnd::Aborted,
            FinishReason::ERROR => CaptureEnd::Truncated {
                detail: format!(
                    "device error: {}",
                    self.device_error.as_deref().unwrap_or("not reported")
                ),
            },
            FinishReason(n) => CaptureEnd::Truncated {
                detail: format!("unknown finish reason {n}"),
            },
        };
        self.end = Some(end);
    }
}

/// Whether `r` is a possible reply to a command of type `cmd`.
fn answers(cmd: u8, r: &Reply) -> bool {
    match r {
        Reply::Error(_) => true,
        Reply::Info(_) | Reply::Incompatible { .. } => cmd == host_type::GET_INFO,
        Reply::Status(_) => cmd == host_type::GET_STATUS,
        Reply::Ack => cmd == host_type::ABORT || cmd == host_type::SET_POWER,
        Reply::Armed(_) => cmd == host_type::ARM || cmd == host_type::SELF_TEST,
    }
}

/// Everything except the transport and the frame decoder, so frames that
/// borrow the decoder can be handled with `&mut State`.
#[derive(Debug)]
struct State {
    replies: VecDeque<(u16, Reply)>,
    rx_seq: SeqTracker,
    assembler: RecordAssembler,
    body: Vec<u8>,
    /// Set while opening: damage then is expected (a stale stream).
    opening: bool,
    saw_finished: bool,
    run: Option<Run>,
    last_rx: Duration,
    /// The outstanding liveness `GetStatus`: its `seq` and when it was
    /// sent.
    poll: Option<(u16, Duration)>,
    unanswered: u32,
    /// Set once the transport failed; every later call fails with it.
    dead: Option<String>,
}

impl State {
    fn reply(&mut self, to_seq: u16, r: Reply) {
        if self.replies.len() >= MAX_REPLIES {
            self.replies.pop_front();
        }
        self.replies.push_back((to_seq, r));
    }

    /// Take the reply to the command of type `cmd` sent with `seq`. A
    /// message of the wrong kind that quotes the same `seq` (a stale reply
    /// from an earlier session) is not taken.
    fn take_reply(&mut self, seq: u16, cmd: u8) -> Option<Reply> {
        let i = self
            .replies
            .iter()
            .position(|(s, r)| *s == seq && answers(cmd, r))?;
        self.replies.remove(i).map(|(_, r)| r)
    }

    fn damage(&mut self, what: String) {
        self.assembler.reset();
        if self.opening {
            return;
        }
        if let Some(run) = self.run.as_mut() {
            run.damaged(what);
        }
    }

    fn frame(&mut self, frame: &Frame<'_>) {
        let seq = frame.header.seq;
        match self.rx_seq.observe(seq) {
            SeqEvent::InOrder => {}
            SeqEvent::Missed(n) => self.damage(format!("{n} frames lost (seq gap)")),
            SeqEvent::Behind(n) => self.damage(format!(
                "frame {n} behind the expected seq (duplicate or device restart)"
            )),
        }
        if frame.header.major != PROTOCOL_MAJOR {
            if frame.header.msg_type == device_type::DEVICE_INFO
                && let Ok(v) = VersionInfo::decode(frame.payload)
                && frame.payload.len() >= 2
            {
                let to_seq = u16::from_le_bytes([frame.payload[0], frame.payload[1]]);
                self.reply(
                    to_seq,
                    Reply::Incompatible {
                        major: v.proto_major,
                        minor: v.proto_minor,
                        firmware: v.firmware.as_str().to_string(),
                    },
                );
            } else {
                self.damage(format!(
                    "frame of protocol major {} (this host speaks {PROTOCOL_MAJOR})",
                    frame.header.major
                ));
            }
            return;
        }
        let msg = match DeviceMessage::from_frame(frame) {
            Ok(m) => m,
            Err(e) => return self.damage(format!("undecodable frame: {e}")),
        };
        if let DeviceMessage::RecordPart(part) = &msg {
            return self.part(seq, part);
        }
        if let Err(e) = self.assembler.check_other() {
            self.damage(e.to_string());
        }
        self.message(&msg);
    }

    fn part(&mut self, seq: u16, part: &proto::RecordPart<'_>) {
        let progress = match self.assembler.push(seq, part) {
            Ok(p) => p,
            Err(e) => {
                self.damage(e.to_string());
                // The assembler reset: a first part starts a new record.
                match self.assembler.push(seq, part) {
                    Ok(p) => p,
                    Err(_) => return,
                }
            }
        };
        if progress.first {
            self.body.clear();
        }
        if self.body.len() + part.chunk.len() > MAX_RECORD_BODY {
            self.assembler.reset();
            return self.damage("record body over the limit".into());
        }
        self.body.extend_from_slice(part.chunk);
        if progress.last {
            let body = std::mem::take(&mut self.body);
            match RecordRef::decode(part.prefix.kind, &body) {
                Ok(r) => self.record(&r),
                Err(e) => self.damage(format!("undecodable record: {e}")),
            }
            self.body = body;
            self.body.clear();
        }
    }

    fn record(&mut self, r: &RecordRef<'_>) {
        let Some(run) = self.run.as_mut().filter(|r| r.active()) else {
            return;
        };
        let rec = match r {
            RecordRef::Transaction { header, out, inp } => Record::Transaction(Transaction {
                timestamp_ns: header.timestamp_ns,
                clock_hz: header.clock_hz,
                cs: header.cs,
                flags: header.flags,
                out: out.to_vec(),
                inp: inp.to_vec(),
            }),
            RecordRef::Overflow(o) => Record::Overflow(*o),
            RecordRef::Edge(e) => Record::Edge(*e),
            other => {
                let mut body = vec![0u8; other.body_len()];
                let n = other.copy_body(0, &mut body);
                body.truncate(n);
                Record::Unknown {
                    kind: other.kind().0,
                    body,
                }
            }
        };
        run.record(rec);
    }

    fn message(&mut self, msg: &DeviceMessage<'_>) {
        match msg {
            DeviceMessage::Ack { to_seq } => self.reply(*to_seq, Reply::Ack),
            DeviceMessage::Error(e) => match e.to_seq {
                Some(s) => self.reply(s, Reply::Error(e.kind)),
                None => {
                    if let Some(run) = self.run.as_mut().filter(|r| r.active()) {
                        run.device_error = Some(error_text(&e.kind));
                    }
                }
            },
            DeviceMessage::Info(i) => {
                self.reply(i.to_seq, Reply::Info(Box::new(InfoOwned::from_proto(i))))
            }
            DeviceMessage::Status(s) => {
                if let Some((seq, _)) = self.poll
                    && seq == s.to_seq
                {
                    self.poll = None;
                    self.unanswered = 0;
                    if s.state == DeviceState::IDLE
                        && let Some(run) = self.run.as_mut().filter(|r| r.active())
                    {
                        // The device sends Finished before it goes idle,
                        // so this Finished was lost.
                        run.end = Some(CaptureEnd::Truncated {
                            detail: "the device is idle but its Finished message never arrived"
                                .into(),
                        });
                    }
                }
                self.reply(s.to_seq, Reply::Status(*s));
            }
            DeviceMessage::Armed(a) => {
                if let Some(run) = self.run.as_mut()
                    && run.cmd_seq == a.to_seq
                {
                    run.armed_dev_ns = Some(a.device_time_ns);
                }
                self.reply(a.to_seq, Reply::Armed(*a));
            }
            DeviceMessage::Triggered(t) => {
                if let Some(run) = self.run.as_mut().filter(|r| r.active()) {
                    run.triggered = true;
                    run.trigger_dev_ns = Some(t.device_time_ns);
                }
            }
            DeviceMessage::Finished(f) => {
                self.saw_finished = true;
                if let Some(run) = self.run.as_mut() {
                    run.finished(f);
                }
            }
            DeviceMessage::Record(r) => self.record(r),
            // Handled in `frame`.
            DeviceMessage::RecordPart(_) => {}
            DeviceMessage::Unknown { .. } => {}
        }
    }
}

/// The analyzer over a [`Transport`]. See the module docs.
pub struct UsbDevice<T: Transport> {
    t: T,
    decoder: Box<FrameDecoder<MAX_MESSAGE_LEN>>,
    rx: Vec<u8>,
    tx_seq: u16,
    /// The last write timed out: start the next one with a delimiter.
    resync: bool,
    st: State,
    info: InfoOwned,
    core_info: DeviceInfo,
    /// Unix time in nanoseconds at device time 0, from `GetStatus` at open.
    device_epoch_unix_ns: Option<i128>,
}

impl<T: Transport> std::fmt::Debug for UsbDevice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbDevice")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// A `seq` to start from: anything works, and starting away from 0 makes a
/// stale reply from an earlier session less likely to match.
fn initial_seq() -> u16 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x5150, |d| (d.subsec_nanos() >> 8) as u16)
}

fn unix_ns_now() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

impl<T: Transport> UsbDevice<T> {
    /// Open the device behind `t`: the open sequence of
    /// `docs/usb-protocol.md`. Fails, within a bounded time, if the device
    /// does not answer, speaks another major version, or cannot stop a
    /// capture left running.
    pub fn open(t: T) -> Result<Self, String> {
        Self::open_with_seq(t, initial_seq())
    }

    /// [`UsbDevice::open`] with a given first `seq`, for tests.
    pub fn open_with_seq(t: T, first_seq: u16) -> Result<Self, String> {
        let mut dev = UsbDevice {
            t,
            decoder: Box::new(FrameDecoder::new()),
            rx: vec![0u8; MAX_FRAME_LEN * 2],
            tx_seq: first_seq,
            resync: false,
            st: State {
                replies: VecDeque::new(),
                rx_seq: SeqTracker::new(),
                assembler: RecordAssembler::new(),
                body: Vec::new(),
                opening: true,
                saw_finished: false,
                run: None,
                last_rx: Duration::ZERO,
                poll: None,
                unanswered: 0,
                dead: None,
            },
            info: InfoOwned::default(),
            core_info: InfoOwned::default().to_core(),
            device_epoch_unix_ns: None,
        };
        dev.open_sequence()?;
        dev.st.opening = false;
        Ok(dev)
    }

    fn open_sequence(&mut self) -> Result<(), String> {
        // 1. A lone delimiter, so the device's decoder starts clean.
        self.t
            .write(&[proto::DELIMITER], WRITE_TIMEOUT)
            .map_err(|e| format!("cannot write to the analyzer: {e}"))?;
        self.decoder.reset();
        self.st.rx_seq.reset();
        self.st.assembler.reset();

        // 2. GetInfo, dropping everything until the matching DeviceInfo.
        let mut info = None;
        for _ in 0..INFO_ATTEMPTS {
            let get = HostMessage::GetInfo(proto::GetInfo::default());
            match self
                .request(&get, REPLY_TIMEOUT)
                .map_err(|e| e.to_string())?
            {
                Some(Reply::Info(i)) => {
                    info = Some(i);
                    break;
                }
                Some(Reply::Incompatible {
                    major,
                    minor,
                    firmware,
                }) => {
                    return Err(format!(
                        "firmware {firmware:?} speaks protocol {major}.{minor}; this sp1der speaks {PROTOCOL_MAJOR}.x (protocol {PROTOCOL_MAJOR}.{PROTOCOL_MINOR}); update the firmware or sp1der"
                    ));
                }
                Some(Reply::Error(k)) => {
                    return Err(format!("the analyzer refused GetInfo: {}", error_text(&k)));
                }
                Some(other) => {
                    return Err(format!("unexpected reply to GetInfo: {other:?}"));
                }
                None => {}
            }
        }
        let Some(info) = info else {
            return Err(format!(
                "the analyzer did not answer GetInfo ({INFO_ATTEMPTS} attempts, {} each); unplug and replug it, or check the firmware",
                duration_text(REPLY_TIMEOUT)
            ));
        };
        self.info = *info;
        self.core_info = self.info.to_core();

        // 3. GetStatus: map the device clock, and stop a running capture.
        // A Finished seen from here on ends the earlier capture.
        self.st.saw_finished = false;
        let status = match self.map_clock().map_err(|e| e.to_string())? {
            Some(s) => s,
            None => return Err("the analyzer did not answer GetStatus".to_string()),
        };
        if status.state != DeviceState::IDLE {
            match self
                .request(&HostMessage::Abort, REPLY_TIMEOUT)
                .map_err(|e| e.to_string())?
            {
                Some(Reply::Ack) => {
                    let deadline = self.t.now() + OPEN_ABORT_TIMEOUT;
                    while !self.st.saw_finished {
                        let now = self.t.now();
                        if now >= deadline {
                            return Err(format!(
                                "the analyzer did not stop the capture left running by an earlier session within {}",
                                duration_text(OPEN_ABORT_TIMEOUT)
                            ));
                        }
                        self.pump(deadline - now).map_err(|e| e.to_string())?;
                    }
                }
                // It finished on its own meanwhile.
                Some(Reply::Error(ErrorKind::NotActive)) => {}
                Some(Reply::Error(k)) => {
                    return Err(format!(
                        "the analyzer refused to stop its earlier capture: {}",
                        error_text(&k)
                    ));
                }
                _ => {
                    return Err(
                        "the analyzer did not answer Abort for its earlier capture".to_string()
                    );
                }
            }
        }
        Ok(())
    }

    /// Send `GetStatus` and map the device clock to wall-clock time from
    /// its reply: the reply's device time is taken as read halfway through
    /// the round trip. Returns the status, or `None` if no reply came.
    fn map_clock(&mut self) -> Result<Option<proto::Status>, DeviceError> {
        let wall0 = unix_ns_now();
        let t0 = self.t.now();
        let Some(Reply::Status(status)) = self.request(&HostMessage::GetStatus, REPLY_TIMEOUT)?
        else {
            return Ok(None);
        };
        let rtt = self.t.now().saturating_sub(t0);
        let mid = wall0 + (rtt.as_nanos() / 2) as i128;
        self.device_epoch_unix_ns = Some(mid - i128::from(status.device_time_ns));
        Ok(Some(status))
    }

    /// The analyzer's system clock in hertz, from its `DeviceInfo`.
    pub fn sys_clock_hz(&self) -> u32 {
        self.info.sys_clock_hz
    }

    /// Whether the device has every capability bit in `bits`.
    pub fn has(&self, bits: u32) -> bool {
        self.info.has(bits)
    }

    /// The transport, for tests.
    #[cfg(test)]
    pub fn transport(&self) -> &T {
        &self.t
    }

    /// The transport, for tests.
    #[cfg(test)]
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.t
    }

    fn check_alive(&self) -> Result<(), DeviceError> {
        match &self.st.dead {
            Some(e) => Err(DeviceError::Disconnected(e.clone())),
            None => Ok(()),
        }
    }

    fn send(&mut self, msg: &HostMessage) -> Result<u16, DeviceError> {
        self.check_alive()?;
        let seq = self.tx_seq;
        self.tx_seq = self.tx_seq.wrapping_add(1);
        // One spare byte in front, for a resynchronizing delimiter.
        let mut wire = [0u8; MAX_FRAME_LEN + 1];
        let n = encode_frame(seq, msg, &mut wire[1..])
            .map_err(|e| DeviceError::InvalidRequest(format!("cannot encode the command: {e}")))?;
        // After a write timeout, part of that frame may have reached the
        // device; a lone delimiter first keeps it from merging with this one.
        let start = if self.resync { 0 } else { 1 };
        if let Err(e) = self.t.write(&wire[start..=n], WRITE_TIMEOUT) {
            if e == TransportError::WriteTimeout {
                self.resync = true;
            }
            let e = transport_error(e);
            if let DeviceError::Disconnected(msg) = &e {
                self.st.dead = Some(msg.clone());
                if let Some(run) = self.st.run.as_mut().filter(|r| r.active()) {
                    run.end = Some(CaptureEnd::Truncated {
                        detail: msg.clone(),
                    });
                }
            }
            return Err(e);
        }
        self.resync = false;
        Ok(seq)
    }

    /// Read once, waiting at most `timeout`, and handle what arrived.
    /// Returns the number of bytes read.
    fn pump(&mut self, timeout: Duration) -> Result<usize, DeviceError> {
        self.check_alive()?;
        let n = match self.t.read(&mut self.rx, timeout) {
            Ok(n) => n,
            Err(e) => {
                let msg = e.to_string();
                self.st.dead = Some(msg.clone());
                if let Some(run) = self.st.run.as_mut().filter(|r| r.active()) {
                    run.end = Some(CaptureEnd::Truncated {
                        detail: msg.clone(),
                    });
                }
                return Err(DeviceError::Disconnected(msg));
            }
        };
        if n == 0 {
            return Ok(0);
        }
        self.st.last_rx = self.t.now();
        self.st.unanswered = 0;
        let mut input = &self.rx[..n];
        while !input.is_empty() {
            let (used, event) = self.decoder.feed(input);
            input = &input[used..];
            match event {
                Some(Ok(frame)) => self.st.frame(&frame),
                Some(Err(e)) => self.st.damage(e.to_string()),
                None => {}
            }
        }
        Ok(n)
    }

    /// Send a command and wait up to `timeout` for its reply. `None` on
    /// timeout. Other messages that arrive meanwhile are handled as usual.
    fn request(
        &mut self,
        msg: &HostMessage,
        timeout: Duration,
    ) -> Result<Option<Reply>, DeviceError> {
        let seq = self.send(msg)?;
        self.wait_reply(seq, msg.msg_type(), timeout)
    }

    fn wait_reply(
        &mut self,
        seq: u16,
        cmd: u8,
        timeout: Duration,
    ) -> Result<Option<Reply>, DeviceError> {
        let deadline = self.t.now() + timeout;
        loop {
            if let Some(r) = self.st.take_reply(seq, cmd) {
                return Ok(Some(r));
            }
            let now = self.t.now();
            if now >= deadline {
                return Ok(None);
            }
            self.pump(deadline - now)?;
        }
    }

    /// Send a command that starts a run, and wait for `Armed`. A reply that
    /// never comes is checked with `GetStatus`: a busy device got the
    /// command and only the reply was lost.
    fn start(
        &mut self,
        msg: &HostMessage,
        kind: RunKind,
        timeout: Duration,
    ) -> Result<(), StartError> {
        self.check_alive().map_err(StartError::Device)?;
        if self.st.run.as_ref().is_some_and(Run::active) {
            return Err(StartError::Device(DeviceError::Busy));
        }
        // Re-map the device clock for this run's trigger time: the device's
        // crystal drifts against the host's (tens of ppm) over a long
        // session. Without a reply, the mapping from open stands.
        self.map_clock().map_err(StartError::Device)?;
        let started = self.t.now();
        let seq = self.send(msg).map_err(StartError::Device)?;
        self.st.run = Some(Run::new(kind, seq, started));
        self.st.poll = None;
        self.st.unanswered = 0;
        self.st.last_rx = started;
        let reply = match self.wait_reply(seq, msg.msg_type(), timeout) {
            Ok(r) => r,
            Err(e) => {
                self.st.run = None;
                return Err(StartError::Device(e));
            }
        };
        match reply {
            Some(Reply::Armed(_)) => Ok(()),
            Some(Reply::Error(k)) => {
                self.st.run = None;
                Err(StartError::Refused(k))
            }
            Some(other) => {
                self.st.run = None;
                Err(StartError::Device(DeviceError::Rejected(format!(
                    "unexpected reply {other:?}"
                ))))
            }
            // Stream messages of the run arrived: the command did too.
            None if self
                .st
                .run
                .as_ref()
                .is_some_and(|r| r.triggered || r.end.is_some() || !r.buffer.is_empty()) =>
            {
                Ok(())
            }
            None => {
                let status = self
                    .request(&HostMessage::GetStatus, REPLY_TIMEOUT)
                    .map_err(StartError::Device)?;
                match status {
                    Some(Reply::Status(s)) if s.state != DeviceState::IDLE => Ok(()),
                    _ => {
                        self.st.run = None;
                        Err(StartError::Device(DeviceError::Timeout(format!(
                            "no reply to the command within {}",
                            duration_text(timeout)
                        ))))
                    }
                }
            }
        }
    }

    /// Run the loopback self-test. On success the run is armed: follow it
    /// with [`Device::wait`] and [`Device::take_records`] like a capture.
    ///
    /// The caller must have had the operator confirm the bench setup first
    /// (hard rule 1, [`sp1der_core::device::self_test_action`]).
    pub fn self_test(&mut self, cfg: SelfTestConfig) -> Result<(), SelfTestError> {
        if !self.has(capability::SELF_TEST) {
            return Err(SelfTestError::Device(DeviceError::Unsupported(
                "this firmware has no self-test generator".into(),
            )));
        }
        if let Err(f) = cfg.validate() {
            return Err(SelfTestError::Device(DeviceError::InvalidRequest(format!(
                "{} is invalid",
                field_name(f)
            ))));
        }
        let kind = RunKind::SelfTest {
            clock_hz: cfg.clock_hz,
        };
        match self.start(&HostMessage::SelfTest(cfg), kind, SELF_TEST_REPLY_TIMEOUT) {
            Ok(()) => Ok(()),
            Err(StartError::Refused(ErrorKind::SelfTestRefused { reason, detail })) => {
                Err(SelfTestError::Refused { reason, detail })
            }
            Err(StartError::Refused(k)) => Err(SelfTestError::Device(device_error(&k))),
            Err(StartError::Device(e)) => Err(SelfTestError::Device(e)),
        }
    }

    fn progress(&self) -> Result<Progress, DeviceError> {
        let run = self.st.run.as_ref().ok_or(DeviceError::NotArmed)?;
        let state = match &run.end {
            Some(end) => CaptureState::Finished(end.clone()),
            None if run.triggered => CaptureState::Capturing,
            None => CaptureState::WaitingForTrigger,
        };
        let triggered_after = match (run.armed_dev_ns, run.trigger_dev_ns) {
            (Some(a), Some(t)) => Some(Duration::from_nanos(t.saturating_sub(a))),
            _ => None,
        };
        Ok(Progress {
            state,
            elapsed: self.t.now().saturating_sub(run.started),
            triggered_after,
            transactions: run.transactions,
            overflows: run.overflows,
            lost_transactions: run.lost,
            overflows_unknown_count: run.unknown,
            pending_records: run.buffer.len() as u64,
        })
    }

    /// Stream damage notes of the current run (at most a few), for a
    /// summary.
    pub fn damage_notes(&self) -> &[String] {
        self.st.run.as_ref().map_or(&[], |r| &r.damage)
    }

    /// Poll `GetStatus` when nothing has arrived for a while, and end the
    /// run when the device stops answering.
    ///
    /// `may_send` is false for a non-blocking poll (`wait(0)`), which must
    /// not spend a write timeout on a status request.
    fn liveness(&mut self, may_send: bool) -> Result<(), DeviceError> {
        let now = self.t.now();
        if let Some((_, sent)) = self.st.poll {
            if now.saturating_sub(sent) < REPLY_TIMEOUT {
                return Ok(());
            }
            self.st.poll = None;
            self.st.unanswered += 1;
            if self.st.unanswered >= LIVENESS_ATTEMPTS
                && let Some(run) = self.st.run.as_mut().filter(|r| r.active())
            {
                run.end = Some(CaptureEnd::Truncated {
                    detail: format!(
                        "the device stopped answering ({LIVENESS_ATTEMPTS} status requests unanswered)"
                    ),
                });
                return Ok(());
            }
        }
        if may_send && now.saturating_sub(self.st.last_rx) >= LIVENESS_IDLE {
            // A poll whose write fails still counts as sent: it gets no
            // reply, so it counts as unanswered.
            let seq = self.tx_seq;
            self.st.poll = Some((seq, now));
            // Count the poll as activity, so the next one waits again.
            self.st.last_rx = now;
            self.send(&HostMessage::GetStatus)?;
        }
        Ok(())
    }
}

enum StartError {
    Refused(ErrorKind),
    Device(DeviceError),
}

impl<T: Transport> Device for UsbDevice<T> {
    fn info(&self) -> DeviceInfo {
        self.core_info.clone()
    }

    fn arm(&mut self, req: &CaptureRequest) -> Result<Armed, DeviceError> {
        self.check_alive()?;
        if self.st.run.as_ref().is_some_and(Run::active) {
            return Err(DeviceError::Busy);
        }
        validate_request(req)?;
        if !self.has(capability::PROTOCOL_CAPTURE) {
            return Err(DeviceError::Unsupported(
                "this firmware has no protocol capture".into(),
            ));
        }
        let need = |bit: u32, what: &str| {
            if self.has(bit) {
                Ok(())
            } else {
                Err(DeviceError::Unsupported(format!(
                    "this firmware has no {what} trigger"
                )))
            }
        };
        let trigger = match &req.trigger {
            Trigger::Immediate => proto::Trigger::Immediate,
            Trigger::CsFall(cs) => {
                need(capability::TRIGGER_CS_FALLING, "chip select")?;
                proto::Trigger::CsFalling {
                    cs: cs.unwrap_or(ChipSelect::NONE),
                }
            }
            Trigger::Pattern { bytes, within } => {
                need(capability::TRIGGER_PATTERN, "byte pattern")?;
                let within = u16::try_from(*within).unwrap_or(u16::MAX);
                let p = BytePattern::exact(ChipSelect::NONE, Direction::Out, within, bytes)
                    .ok_or_else(|| {
                        DeviceError::Unsupported(format!(
                            "trigger patterns are 1 to {} bytes",
                            proto::MAX_PATTERN_LEN
                        ))
                    })?;
                proto::Trigger::Pattern(p)
            }
            Trigger::IntEdge => {
                need(capability::TRIGGER_INT_EDGE, "INT edge")?;
                proto::Trigger::IntEdge {
                    edge: EdgeSelect::Either,
                }
            }
        };
        let cfg = ArmConfig {
            trigger_timeout_ms: ms_ceil(req.trigger_timeout),
            max_duration_ms: req.limits.max_duration.map_or(u32::MAX, ms_ceil),
            trigger,
            mode: proto::CaptureMode::Protocol(ProtocolLimits {
                max_transactions: u32::try_from(req.limits.max_transactions).unwrap_or(u32::MAX),
                ..ProtocolLimits::default()
            }),
        };
        if let Err(f) = cfg.validate() {
            return Err(DeviceError::InvalidRequest(format!(
                "{} is invalid",
                field_name(f)
            )));
        }
        match self.start(&HostMessage::Arm(cfg), RunKind::Capture, REPLY_TIMEOUT) {
            Ok(()) => Ok(Armed {
                operator_action: OperatorAction::for_request(req, false),
            }),
            Err(StartError::Refused(k)) => Err(device_error(&k)),
            Err(StartError::Device(e)) => Err(e),
        }
    }

    fn wait(&mut self, timeout: Duration) -> Result<Progress, DeviceError> {
        let active = self.st.run.as_ref().ok_or(DeviceError::NotArmed)?.active();
        if active {
            let deadline = self.t.now() + timeout;
            let mut read = 0usize;
            loop {
                if self.st.dead.is_some() {
                    break;
                }
                match self.liveness(!timeout.is_zero()) {
                    // A poll that could not be written counts as
                    // unanswered; a lost device ended the run.
                    Ok(()) | Err(DeviceError::Timeout(_)) => {}
                    Err(DeviceError::Disconnected(_)) => break,
                    Err(e) => return Err(e),
                }
                if !self.st.run.as_ref().is_some_and(Run::active) || read >= WAIT_MAX_BYTES {
                    break;
                }
                // Wake at least every reply timeout to run the liveness
                // check. Always read once, so `wait(0)` is a poll.
                let slice = deadline.saturating_sub(self.t.now()).min(REPLY_TIMEOUT);
                match self.pump(slice) {
                    Ok(n) => read += n,
                    // The run was ended as truncated; report that.
                    Err(DeviceError::Disconnected(_)) => break,
                    Err(e) => return Err(e),
                }
                if self.t.now() >= deadline {
                    break;
                }
            }
        }
        self.progress()
    }

    fn take_records(&mut self, max: usize) -> Vec<Record> {
        let Some(run) = self.st.run.as_mut() else {
            return Vec::new();
        };
        let n = max.min(run.buffer.len());
        run.buffer.drain(..n).collect()
    }

    fn capture_header(&self) -> Option<Header> {
        let run = self.st.run.as_ref()?;
        if !run.triggered {
            return None;
        }
        let start_time_unix_ns = match (self.device_epoch_unix_ns, run.trigger_dev_ns) {
            (Some(epoch), Some(t)) => i64::try_from(epoch + i128::from(t)).ok(),
            _ => None,
        };
        let mut source = format!("sp1der-fw over USB, {}", self.core_info.display_name());
        if let Some(s) = &self.core_info.serial {
            source.push_str(&format!(", serial {s}"));
        }
        if let RunKind::SelfTest { clock_hz } = run.kind {
            source.push_str(&format!(", self-test at {}", hz_text(clock_hz)));
        }
        Some(Header {
            start_time_unix_ns,
            nominal_clock_hz: match run.kind {
                RunKind::SelfTest { clock_hz } => Some(clock_hz),
                RunKind::Capture => None,
            },
            source: Some(source.chars().take(200).collect()),
            firmware: Some(self.info.firmware.clone()),
            pin_map: Some(self.info.pins.clone()),
            ..Header::default()
        })
    }

    fn abort(&mut self, timeout: Duration) -> Result<Progress, DeviceError> {
        let run = self.st.run.as_ref().ok_or(DeviceError::NotArmed)?;
        if !run.active() {
            return self.progress();
        }
        let deadline = self.t.now() + timeout;
        let seq = self.send(&HostMessage::Abort)?;
        match self.wait_reply(seq, host_type::ABORT, timeout)? {
            Some(Reply::Ack) => {}
            Some(Reply::Error(ErrorKind::NotActive)) => {
                // The device is idle. Its Finished may still be on the
                // way; if it never comes, it was lost.
                let grace = deadline.min(self.t.now() + REPLY_TIMEOUT);
                while self.st.run.as_ref().is_some_and(Run::active) {
                    let now = self.t.now();
                    if now >= grace {
                        if let Some(run) = self.st.run.as_mut() {
                            run.end = Some(CaptureEnd::Truncated {
                                detail: "the device was already idle and its Finished message never arrived".into(),
                            });
                        }
                        break;
                    }
                    self.pump(grace - now)?;
                }
                return self.progress();
            }
            Some(Reply::Error(k)) => return Err(device_error(&k)),
            Some(other) => {
                return Err(DeviceError::Rejected(format!(
                    "unexpected reply to Abort: {other:?}"
                )));
            }
            None => {
                return Err(DeviceError::Timeout(format!(
                    "the device did not acknowledge Abort within {}",
                    duration_text(timeout)
                )));
            }
        }
        while self.st.run.as_ref().is_some_and(Run::active) {
            let now = self.t.now();
            if now >= deadline {
                return Err(DeviceError::Timeout(format!(
                    "the device acknowledged Abort but did not finish within {}",
                    duration_text(timeout)
                )));
            }
            self.pump(deadline - now)?;
        }
        self.progress()
    }
}
