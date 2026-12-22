//! A scripted analyzer firmware behind a [`Transport`], on virtual time.
//!
//! It decodes the host's frames with `sp1der-proto` and answers them like
//! `crates/sp1der-fw` does, from a script the test sets up. Faults are
//! script steps: lost frames (`seq` skipped), corrupt bytes, delays, and
//! replies that never come. Reads hand out at most `chunk` bytes, so
//! frames arrive split across reads.

use std::collections::VecDeque;
use std::time::Duration;

use sp1der_capture::exi::SP1_CS;
use sp1der_capture::pattern::Pattern;
use sp1der_proto::{
    self as proto, DeviceMessage, DeviceState, EdgeRecord, ErrorKind, ErrorReport, FinishReason,
    Finished, FrameDecoder, FrameHeader, HostMessage, MAX_FRAME_LEN, MAX_MESSAGE_LEN, Message,
    PROTOCOL_MAJOR, PROTOCOL_MINOR, PinAssignment, PinMap, RecordRef, Refusal, Signal,
    TransactionHeader, capability, encode_raw_frame, host_type,
};

use super::transport::{Transport, TransportError};

/// One step of what the device sends.
#[derive(Debug, Clone)]
pub enum Step {
    /// A message: type and payload.
    Msg(u8, Vec<u8>),
    /// Frames lost on the way: the device's `seq` skips this many.
    Lose(u16),
    /// Flip a byte in the middle of the next frame.
    CorruptNext,
    /// Wait this long before the next step.
    Delay(Duration),
    /// The run ends here (the device goes idle) without sending anything.
    GoIdle,
}

/// The payload of a message.
pub fn payload<M: Message + ?Sized>(m: &M) -> Step {
    let mut buf = vec![0u8; MAX_MESSAGE_LEN];
    let n = m.encode_payload(&mut buf).unwrap();
    buf.truncate(n);
    Step::Msg(m.msg_type(), buf)
}

/// The steps that send one record (as parts, if it is large).
pub fn record(r: &RecordRef<'_>) -> Vec<Step> {
    let mut steps = Vec::new();
    proto::send_record::<proto::EncodeError>(r, |m| {
        steps.push(payload(m));
        Ok(())
    })
    .unwrap();
    steps
}

/// A transaction record.
pub fn tx(ts: u64, out: &[u8], inp: &[u8]) -> Vec<Step> {
    record(&RecordRef::Transaction {
        header: TransactionHeader {
            timestamp_ns: ts,
            clock_hz: 0,
            cs: SP1_CS,
            flags: 0,
            out_len: 0,
            in_len: 0,
        },
        out,
        inp,
    })
}

/// `Triggered` at a device time.
pub fn triggered(t: u64) -> Step {
    payload(&DeviceMessage::Triggered(proto::Triggered {
        device_time_ns: t,
    }))
}

/// `Finished`.
pub fn finished(reason: FinishReason, transactions: u32) -> Step {
    payload(&DeviceMessage::Finished(Finished {
        reason,
        transactions,
        bytes: 0,
        lost: 0,
        overflows: 0,
    }))
}

/// `Finished`, then the device goes idle.
pub fn end(reason: FinishReason, transactions: u32) -> Vec<Step> {
    vec![finished(reason, transactions), Step::GoIdle]
}

/// How the mock self-test misbehaves.
#[derive(Debug, Clone, Default)]
pub struct SelfTestFaults {
    /// Refuse with this reason and detail.
    pub refuse: Option<(Refusal, u32)>,
    /// Flip the first DO bit of this transaction.
    pub flip_bit_in: Option<usize>,
    /// Lose the frame of this transaction.
    pub lose: Option<usize>,
}

/// The mock's settings. Fields are public so tests can change them.
#[derive(Debug, Clone)]
pub struct Config {
    /// Protocol major the device speaks.
    pub major: u8,
    /// Capability bits.
    pub capabilities: u32,
    /// Bytes on the wire before the host opens the device.
    pub stale: Vec<u8>,
    /// The device's state at open: not idle means a capture is still
    /// running from an earlier session.
    pub start_busy: bool,
    /// Host message types whose next N commands get no reply.
    pub ignore: Vec<(u8, u32)>,
    /// What follows `Armed` after an `Arm`.
    pub capture: Vec<Step>,
    /// Self-test faults.
    pub self_test: SelfTestFaults,
    /// Most bytes one read returns.
    pub chunk: usize,
    /// Nothing is answered or sent any more, from this host time on.
    pub dead_after: Option<Duration>,
    /// The `Armed` reply to an `Arm` is lost (its `seq` is skipped).
    pub lose_armed: bool,
    /// The device's first frame `seq`.
    pub first_seq: u16,
    /// This write (counting from 0) times out after half its bytes.
    pub write_timeout_at: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            major: PROTOCOL_MAJOR,
            capabilities: capability::PROTOCOL_CAPTURE
                | capability::SELF_TEST
                | capability::TRIGGER_CS_FALLING,
            stale: Vec::new(),
            start_busy: false,
            ignore: Vec::new(),
            capture: Vec::new(),
            self_test: SelfTestFaults::default(),
            chunk: 64,
            dead_after: None,
            lose_armed: false,
            first_seq: 40,
            write_timeout_at: None,
        }
    }
}

/// The mock firmware. See the module docs.
pub struct MockFirmware {
    /// Settings.
    pub cfg: Config,
    /// Every host message received, in order, with its `seq`.
    pub received: Vec<(u16, HostMessage)>,
    now: Duration,
    /// Bytes to send, each with the time it becomes available.
    out: VecDeque<(Duration, u8)>,
    /// When the last queued byte becomes available.
    cursor: Duration,
    seq: u16,
    corrupt_next: bool,
    /// Replies to commands go out at once; script steps at the cursor.
    immediate: bool,
    decoder: FrameDecoder<MAX_MESSAGE_LEN>,
    /// While running: when the run ends (the device goes idle), if known.
    busy: Option<Option<Duration>>,
    writes: usize,
}

impl MockFirmware {
    /// A device with these settings.
    pub fn new(cfg: Config) -> Self {
        let mut m = MockFirmware {
            received: Vec::new(),
            now: Duration::ZERO,
            out: VecDeque::new(),
            cursor: Duration::ZERO,
            seq: cfg.first_seq,
            corrupt_next: false,
            immediate: false,
            decoder: FrameDecoder::new(),
            busy: cfg.start_busy.then_some(None),
            writes: 0,
            cfg,
        };
        let stale = m.cfg.stale.clone();
        m.queue_raw(&stale);
        m
    }

    /// Let time pass with nothing read.
    pub fn advance(&mut self, d: Duration) {
        self.now += d;
    }

    /// Host messages received of one type.
    pub fn count(&self, msg_type: u8) -> usize {
        self.received
            .iter()
            .filter(|(_, m)| m.msg_type() == msg_type)
            .count()
    }

    fn dead(&self) -> bool {
        self.cfg.dead_after.is_some_and(|t| self.now >= t)
    }

    fn state(&self) -> DeviceState {
        match self.busy {
            Some(None) => DeviceState::CAPTURING,
            Some(Some(t)) if self.now < t => DeviceState::CAPTURING,
            _ => DeviceState::IDLE,
        }
    }

    fn queue_raw(&mut self, bytes: &[u8]) {
        if self.immediate {
            // A reply goes out now, between the frames already due and the
            // ones the script schedules later, like the firmware's command
            // task interleaving with its capture engine.
            let i = self
                .out
                .iter()
                .position(|(at, _)| *at > self.now)
                .unwrap_or(self.out.len());
            for (k, &b) in bytes.iter().enumerate() {
                self.out.insert(i + k, (self.now, b));
            }
            return;
        }
        let at = self.cursor.max(self.now);
        self.cursor = at;
        self.out.extend(bytes.iter().map(|&b| (at, b)));
    }

    fn step(&mut self, s: &Step) {
        match s {
            Step::Msg(t, p) => {
                let mut wire = vec![0u8; MAX_FRAME_LEN];
                let header = FrameHeader {
                    major: self.cfg.major,
                    msg_type: *t,
                    seq: self.seq,
                };
                self.seq = self.seq.wrapping_add(1);
                let n = encode_raw_frame(header, p, &mut wire).unwrap();
                wire.truncate(n);
                if std::mem::take(&mut self.corrupt_next) {
                    let i = n / 2;
                    wire[i] = if wire[i] == 0x55 { 0x56 } else { 0x55 };
                }
                self.queue_raw(&wire);
            }
            Step::Lose(n) => self.seq = self.seq.wrapping_add(*n),
            Step::CorruptNext => self.corrupt_next = true,
            Step::Delay(d) => self.cursor = self.cursor.max(self.now) + *d,
            Step::GoIdle => self.busy = Some(Some(self.cursor.max(self.now))),
        }
    }

    fn send(&mut self, m: &DeviceMessage<'_>) {
        let s = payload(m);
        self.step(&s);
    }

    fn error(&mut self, seq: u16, kind: ErrorKind) {
        self.send(&DeviceMessage::Error(ErrorReport {
            to_seq: Some(seq),
            kind,
        }));
    }

    fn handle(&mut self, seq: u16, msg: HostMessage) {
        self.received.push((seq, msg));
        self.immediate = true;
        if self.dead() {
            return;
        }
        if let Some(entry) = self
            .cfg
            .ignore
            .iter_mut()
            .find(|(t, n)| *t == msg.msg_type() && *n > 0)
        {
            entry.1 -= 1;
            return;
        }
        match msg {
            HostMessage::GetInfo(_) => {
                let mut pins = [0u8; 8];
                let map = [
                    PinAssignment {
                        signal: Signal::CLK,
                        gpio: 2,
                    },
                    PinAssignment {
                        signal: Signal::DO,
                        gpio: 3,
                    },
                    PinAssignment {
                        signal: Signal::DI,
                        gpio: 4,
                    },
                    PinAssignment {
                        signal: Signal::CS,
                        gpio: 5,
                    },
                ];
                PinMap::encode(&map, &mut pins).unwrap();
                let info = proto::DeviceInfo {
                    to_seq: seq,
                    version: proto::VersionInfo {
                        proto_major: self.cfg.major,
                        proto_minor: PROTOCOL_MINOR,
                        firmware: proto::FirmwareVersion("0.0.0"),
                    },
                    serial: "E661A4D41F2B3C2D",
                    hardware: "pico2",
                    sys_clock_hz: 150_000_000,
                    buffer_bytes: 262_144,
                    max_message_len: MAX_MESSAGE_LEN as u16,
                    capabilities: self.cfg.capabilities,
                    max_raw_rate_hz: 0,
                    pin_map: PinMap::decode(&pins).unwrap(),
                };
                self.send(&DeviceMessage::Info(info));
            }
            HostMessage::GetStatus => {
                let status = proto::Status {
                    to_seq: seq,
                    state: self.state(),
                    power_enabled: false,
                    device_time_ns: 5_000_000_000 + self.now.as_nanos() as u64,
                    buffer_used: 0,
                    transactions: 0,
                    lost: 0,
                    overflows: 0,
                };
                self.send(&DeviceMessage::Status(status));
            }
            HostMessage::Abort => {
                if self.state() == DeviceState::IDLE {
                    return self.error(seq, ErrorKind::NotActive);
                }
                // Drop whatever was still to come, like a stopped capture.
                self.out.retain(|(at, _)| *at <= self.now);
                self.cursor = self.now;
                self.send(&DeviceMessage::Ack { to_seq: seq });
                let f = finished(FinishReason::ABORTED, 0);
                self.step(&f);
                self.busy = Some(Some(self.cursor));
            }
            HostMessage::Arm(_) => {
                if self.state() != DeviceState::IDLE {
                    return self.error(
                        seq,
                        ErrorKind::Busy {
                            state: DeviceState::CAPTURING,
                        },
                    );
                }
                self.busy = Some(None);
                if self.cfg.lose_armed {
                    self.step(&Step::Lose(1));
                } else {
                    self.armed(seq);
                }
                self.immediate = false;
                for s in self.cfg.capture.clone() {
                    self.step(&s);
                }
            }
            HostMessage::SelfTest(cfg) => {
                if let Some((reason, detail)) = self.cfg.self_test.refuse {
                    return self.error(seq, ErrorKind::SelfTestRefused { reason, detail });
                }
                self.busy = Some(None);
                self.immediate = false;
                // The clock watch.
                self.step(&Step::Delay(Duration::from_millis(100)));
                self.armed(seq);
                self.step(&triggered(6_000_000_000));
                let faults = self.cfg.self_test.clone();
                let mut ts = 0u64;
                for (i, t) in Pattern::new(cfg.seed, cfg.transactions).enumerate() {
                    let mut out = t.out;
                    if faults.flip_bit_in == Some(i) {
                        out[0] ^= 0x80;
                    }
                    let edge = |edge, ts| {
                        record(&RecordRef::Edge(EdgeRecord {
                            timestamp_ns: ts,
                            signal: Signal::CS,
                            edge,
                        }))
                    };
                    for s in edge(proto::Edge::Falling, ts) {
                        self.step(&s);
                    }
                    if faults.lose == Some(i) {
                        self.step(&Step::Lose(1));
                    } else {
                        for s in tx(ts, &out[..t.len], &t.inp[..t.len]) {
                            self.step(&s);
                        }
                    }
                    ts += 1_000;
                    for s in edge(proto::Edge::Rising, ts) {
                        self.step(&s);
                    }
                }
                let f = finished(FinishReason::SELF_TEST_DONE, cfg.transactions);
                self.step(&f);
                self.step(&Step::GoIdle);
            }
            HostMessage::SetPower(_) => self.error(
                seq,
                ErrorKind::Unsupported {
                    msg_type: host_type::SET_POWER,
                },
            ),
        }
    }

    fn armed(&mut self, seq: u16) {
        let device_time_ns = 5_000_000_000 + self.now.as_nanos() as u64;
        self.send(&DeviceMessage::Armed(proto::Armed {
            to_seq: seq,
            mode: proto::ModeKind::Protocol,
            device_time_ns,
        }));
    }
}

impl Transport for MockFirmware {
    fn write(&mut self, bytes: &[u8], _timeout: Duration) -> Result<(), TransportError> {
        let n = self.writes;
        self.writes += 1;
        let (bytes, result) = if self.cfg.write_timeout_at == Some(n) {
            (&bytes[..bytes.len() / 2], Err(TransportError::WriteTimeout))
        } else {
            (bytes, Ok(()))
        };
        let mut input = bytes;
        while !input.is_empty() {
            let (used, event) = self.decoder.feed(input);
            input = &input[used..];
            if let Some(Ok(frame)) = event {
                let seq = frame.header.seq;
                if let Ok(msg) = HostMessage::from_frame(&frame) {
                    self.handle(seq, msg);
                }
            }
        }
        result
    }

    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        if self.dead() {
            self.out.clear();
        }
        let ready = |m: &Self| m.out.front().is_some_and(|(at, _)| *at <= m.now);
        if !ready(self) {
            let until = self.now + timeout;
            match self.out.front() {
                Some((at, _)) if *at <= until => self.now = *at,
                _ => {
                    self.now = until;
                    return Ok(0);
                }
            }
        }
        let max = buf.len().min(self.cfg.chunk);
        let mut n = 0;
        while n < max && ready(self) {
            buf[n] = self.out.pop_front().unwrap().1;
            n += 1;
        }
        Ok(n)
    }

    fn now(&self) -> Duration {
        self.now
    }
}
