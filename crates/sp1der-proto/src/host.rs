//! Host-to-device messages: the command set.
//!
//! Every command that reaches the device gets exactly one reply that
//! quotes its frame `seq` in a `to_seq` field:
//! [`Ack`](crate::DeviceMessage::Ack), [`Armed`](crate::DeviceMessage::Armed),
//! [`Info`](crate::DeviceMessage::Info), [`Status`](crate::DeviceMessage::Status)
//! or [`Error`](crate::DeviceMessage::Error).

use crate::bytes::{Reader, Writer};
use crate::error::{DecodeError, EncodeError};
use crate::frame::{Frame, Message, PROTOCOL_MAJOR, PROTOCOL_MINOR};
use crate::record::ChipSelect;

/// Host-to-device message type bytes (`0x01..=0x7F`).
pub mod host_type {
    /// [`HostMessage::GetInfo`](super::HostMessage::GetInfo). Version-stable.
    pub const GET_INFO: u8 = 0x01;
    /// [`HostMessage::Arm`](super::HostMessage::Arm).
    pub const ARM: u8 = 0x02;
    /// [`HostMessage::Abort`](super::HostMessage::Abort).
    pub const ABORT: u8 = 0x03;
    /// [`HostMessage::SelfTest`](super::HostMessage::SelfTest).
    pub const SELF_TEST: u8 = 0x04;
    /// [`HostMessage::SetPower`](super::HostMessage::SetPower).
    pub const SET_POWER: u8 = 0x05;
    /// [`HostMessage::GetStatus`](super::HostMessage::GetStatus).
    pub const GET_STATUS: u8 = 0x06;
}

/// Identifies a command argument in an
/// [`ErrorKind::InvalidArgument`](crate::ErrorKind::InvalidArgument) reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArgField(pub u8);

impl ArgField {
    /// [`ArmConfig::trigger_timeout_ms`] is 0.
    pub const TRIGGER_TIMEOUT: ArgField = ArgField(1);
    /// The trigger is not usable in this mode, or not supported.
    pub const TRIGGER: ArgField = ArgField(2);
    /// The byte pattern is invalid (empty, too long, or longer than its
    /// search window).
    pub const PATTERN: ArgField = ArgField(3);
    /// The raw sample rate is 0 or above the device maximum.
    pub const SAMPLE_RATE: ArgField = ArgField(4);
    /// The raw sample count is 0 or larger than the buffer.
    pub const SAMPLES: ArgField = ArgField(5);
    /// The pre-trigger sample count exceeds the sample count.
    pub const PRETRIGGER: ArgField = ArgField(6);
    /// The raw channel mask is empty.
    pub const CHANNELS: ArgField = ArgField(7);
    /// The self-test clock is 0 or not supported.
    pub const CLOCK: ArgField = ArgField(8);
    /// The power sampling period is not supported.
    pub const POWER_PERIOD: ArgField = ArgField(9);
    /// The self-test transaction count is 0.
    pub const TRANSACTIONS: ArgField = ArgField(10);
    /// [`ArmConfig::max_duration_ms`] is 0 in protocol mode, which would
    /// let the capture run forever.
    pub const MAX_DURATION: ArgField = ArgField(11);
}

/// First message a host sends: asks for [`DeviceInfo`](crate::DeviceInfo)
/// and states the host's protocol version.
///
/// Its layout is version-stable: devices answer it whatever the frame's
/// major version, so a host can always learn what it is talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetInfo {
    /// Host protocol major version.
    pub host_major: u8,
    /// Host protocol minor version.
    pub host_minor: u8,
}

impl Default for GetInfo {
    fn default() -> Self {
        GetInfo {
            host_major: PROTOCOL_MAJOR,
            host_minor: PROTOCOL_MINOR,
        }
    }
}

/// Which data line a byte pattern is matched against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// DO: bytes sent by the console.
    Out = 0,
    /// DI: bytes sent by the device.
    In = 1,
}

/// Which edge of a signal triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdgeSelect {
    /// High to low.
    Falling = 0,
    /// Low to high.
    Rising = 1,
    /// Either.
    Either = 2,
}

/// Longest byte pattern a trigger can match.
pub const MAX_PATTERN_LEN: usize = 8;

/// A byte pattern trigger: fires on the first transaction whose bytes on
/// `direction` contain the pattern at some offset `k` with
/// `k + len <= within`, that is, inside the first `within` bytes.
///
/// Byte `i` of the pattern matches data byte `d` when
/// `d & mask[i] == value[i] & mask[i]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BytePattern {
    /// Only transactions on this chip select; [`ChipSelect::NONE`] means any.
    pub cs: ChipSelect,
    /// Which line to match.
    pub direction: Direction,
    /// Search window: the first `within` bytes of the transaction.
    pub within: u16,
    /// Pattern length, `1..=MAX_PATTERN_LEN`. A decoded command may carry
    /// another length; [`ArmConfig::validate`] rejects it.
    pub len: u8,
    /// Pattern bytes; only the first `len` are used.
    pub value: [u8; MAX_PATTERN_LEN],
    /// Mask bytes; only the first `len` are used.
    pub mask: [u8; MAX_PATTERN_LEN],
}

impl BytePattern {
    /// A pattern that matches `bytes` exactly. Returns `None` if `bytes` is
    /// empty or longer than [`MAX_PATTERN_LEN`].
    pub fn exact(cs: ChipSelect, direction: Direction, within: u16, bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_PATTERN_LEN {
            return None;
        }
        let mut value = [0u8; MAX_PATTERN_LEN];
        let mut mask = [0u8; MAX_PATTERN_LEN];
        value[..bytes.len()].copy_from_slice(bytes);
        mask[..bytes.len()].fill(0xFF);
        Some(BytePattern {
            cs,
            direction,
            within,
            len: bytes.len() as u8,
            value,
            mask,
        })
    }

    /// Whether `data` (one direction of a transaction) matches.
    pub fn matches(&self, data: &[u8]) -> bool {
        let len = usize::from(self.len);
        if len == 0 || len > MAX_PATTERN_LEN {
            return false;
        }
        let window = &data[..data.len().min(usize::from(self.within))];
        window.windows(len).any(|w| {
            w.iter()
                .zip(&self.value[..len])
                .zip(&self.mask[..len])
                .all(|((d, v), m)| d & m == v & m)
        })
    }
}

/// When a capture starts recording.
///
/// Nothing from before the trigger is recorded in protocol mode. A
/// transaction already in progress when the trigger fires (its chip select
/// fell, or its first clock edge came, before the trigger) is dropped: it
/// is not recorded and not counted as lost. The CS falling and byte
/// pattern triggers fire at the start of a transaction, so for them no
/// transaction is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// As soon as the capture is armed.
    Immediate,
    /// On a chip select falling edge. [`ChipSelect::NONE`] means any.
    CsFalling {
        /// Which chip select.
        cs: ChipSelect,
    },
    /// On a byte pattern in the first bytes of a transaction. Protocol mode
    /// only. The matching transaction is the first one recorded.
    Pattern(BytePattern),
    /// On an edge of the device interrupt line.
    IntEdge {
        /// Which edge.
        edge: EdgeSelect,
    },
}

/// Limits for a protocol-mode capture. 0 means no limit. The capture
/// finishes when any limit is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProtocolLimits {
    /// Stop after this many transactions.
    pub max_transactions: u32,
    /// Stop after this many payload bytes (DO plus DI).
    pub max_bytes: u32,
    /// Store at most this many bytes per direction of one transaction; the
    /// rest is dropped and the transaction gets the truncated flag.
    pub max_tx_bytes: u32,
}

/// Parameters for a raw timing capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawParams {
    /// Sample rate in hertz. The device may round down to a rate it can
    /// produce; raw records carry the actual rate.
    pub sample_rate_hz: u32,
    /// Total samples to take, pre-trigger samples included.
    pub samples: u32,
    /// Samples to keep from before the trigger.
    pub pretrigger_samples: u32,
    /// Bit mask of signals to sample (bit `n` is `Signal(n)`).
    pub channels: u8,
}

/// Capture mode and its parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Sample on each active clock edge and emit transaction records.
    Protocol(ProtocolLimits),
    /// Sample all pins at a fixed rate and emit raw records.
    Raw(RawParams),
}

/// Capture mode without its parameters, as reported in
/// [`Armed`](crate::Armed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModeKind {
    /// [`CaptureMode::Protocol`].
    Protocol = 0,
    /// [`CaptureMode::Raw`].
    Raw = 1,
}

impl ModeKind {
    pub(crate) fn decode(v: u8) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(ModeKind::Protocol),
            1 => Ok(ModeKind::Raw),
            _ => Err(DecodeError::InvalidValue {
                field: "mode",
                value: v.into(),
            }),
        }
    }
}

impl CaptureMode {
    /// The mode without parameters.
    pub fn kind(&self) -> ModeKind {
        match self {
            CaptureMode::Protocol(_) => ModeKind::Protocol,
            CaptureMode::Raw(_) => ModeKind::Raw,
        }
    }
}

/// Parameters of an [`HostMessage::Arm`] command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmConfig {
    /// Give up if the trigger has not fired within this many milliseconds.
    /// Must be at least 1: every arm has a timeout.
    pub trigger_timeout_ms: u32,
    /// Stop recording this many milliseconds after the trigger. Must be at
    /// least 1 in protocol mode, so every capture ends; 0 means no time
    /// limit, allowed only in raw mode (which ends after its samples).
    pub max_duration_ms: u32,
    /// When to start recording.
    pub trigger: Trigger,
    /// What to record.
    pub mode: CaptureMode,
}

impl ArmConfig {
    /// Check the arguments that do not depend on the device's limits.
    /// The device runs this too and replies
    /// [`ErrorKind::InvalidArgument`](crate::ErrorKind::InvalidArgument)
    /// with the returned field.
    pub fn validate(&self) -> Result<(), ArgField> {
        if self.trigger_timeout_ms == 0 {
            return Err(ArgField::TRIGGER_TIMEOUT);
        }
        if matches!(self.mode, CaptureMode::Protocol(_)) && self.max_duration_ms == 0 {
            return Err(ArgField::MAX_DURATION);
        }
        if let Trigger::Pattern(p) = &self.trigger {
            if matches!(self.mode, CaptureMode::Raw(_)) {
                return Err(ArgField::TRIGGER);
            }
            if p.len == 0 || usize::from(p.len) > MAX_PATTERN_LEN || u16::from(p.len) > p.within {
                return Err(ArgField::PATTERN);
            }
        }
        if let CaptureMode::Raw(r) = &self.mode {
            if r.sample_rate_hz == 0 {
                return Err(ArgField::SAMPLE_RATE);
            }
            if r.samples == 0 {
                return Err(ArgField::SAMPLES);
            }
            // An immediate trigger fires on arming, so there is no "before"
            // to keep.
            if r.pretrigger_samples > r.samples
                || (r.pretrigger_samples > 0 && self.trigger == Trigger::Immediate)
            {
                return Err(ArgField::PRETRIGGER);
            }
            if r.channels == 0 {
                return Err(ArgField::CHANNELS);
            }
        }
        Ok(())
    }
}

/// How the self-test makes sure no DUT drives the bus while the generator
/// does (AGENTS.md, hard rule 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DutSafety {
    /// The operator says no DUT is fitted. The device refuses with
    /// [`Refusal::DUT_NOT_IN_RESET`](crate::Refusal::DUT_NOT_IN_RESET) if
    /// it sees the DUT supply powered.
    NoDutFitted = 0,
    /// The device holds the DUT's RESET line asserted for the whole test.
    /// It refuses with
    /// [`Refusal::DUT_RESET_UNAVAILABLE`](crate::Refusal::DUT_RESET_UNAVAILABLE)
    /// if it cannot.
    HoldDutInReset = 1,
}

/// Shortest time the device watches CLK for EXI clock activity before it
/// starts the self-test generator, in milliseconds.
pub const SELF_TEST_WATCH_MS: u32 = 100;

/// Parameters of a [`HostMessage::SelfTest`] command.
///
/// Before enabling the generator, the device watches CLK for EXI clock
/// activity for at least [`SELF_TEST_WATCH_MS`], checks SP1's 3.3 V supply
/// where the board can sense it, and checks the DUT condition in `dut`. If
/// any check fails it replies
/// [`ErrorKind::SelfTestRefused`](crate::ErrorKind::SelfTestRefused) with
/// the reason and never drives a line. The clock check cannot run once the
/// generator drives CLK itself, and an idle console that is on shows no
/// clock, so the host must also have the operator confirm the board is not
/// in a console (AGENTS.md, hard rule 1). Otherwise it arms a protocol
/// capture (trigger immediate), runs the generator, and streams the
/// captured records like any capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfTestConfig {
    /// Generator clock in hertz.
    pub clock_hz: u32,
    /// Number of generated transactions.
    pub transactions: u32,
    /// Seed of the generated traffic, so the host can predict it.
    pub seed: u32,
    /// How the device rules out a DUT driving the bus.
    pub dut: DutSafety,
}

impl SelfTestConfig {
    /// Check the arguments that do not depend on the device.
    pub fn validate(&self) -> Result<(), ArgField> {
        if self.clock_hz == 0 {
            return Err(ArgField::CLOCK);
        }
        if self.transactions == 0 {
            return Err(ArgField::TRANSACTIONS);
        }
        Ok(())
    }
}

/// Parameters of a [`HostMessage::SetPower`] command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerConfig {
    /// Whether to stream DUT power records.
    pub enabled: bool,
    /// Sampling period in microseconds; 0 selects the device default.
    pub period_us: u32,
}

/// A message from the host to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMessage {
    /// Ask for device info. Reply: [`DeviceMessage::Info`](crate::DeviceMessage::Info).
    GetInfo(GetInfo),
    /// Arm a capture. Reply: [`DeviceMessage::Armed`](crate::DeviceMessage::Armed)
    /// or an error.
    Arm(ArmConfig),
    /// Stop the running capture or self-test. Reply:
    /// [`DeviceMessage::Ack`](crate::DeviceMessage::Ack), then a
    /// [`Finished`](crate::Finished) with reason
    /// [`ABORTED`](crate::FinishReason::ABORTED).
    Abort,
    /// Run the loopback self-test. Reply:
    /// [`DeviceMessage::Armed`](crate::DeviceMessage::Armed) or an error.
    SelfTest(SelfTestConfig),
    /// Start or stop DUT power sampling. Reply: [`DeviceMessage::Ack`](crate::DeviceMessage::Ack).
    SetPower(PowerConfig),
    /// Ask for the current state. Reply: [`DeviceMessage::Status`](crate::DeviceMessage::Status).
    GetStatus,
}

const TRIGGER_IMMEDIATE: u8 = 0;
const TRIGGER_CS_FALLING: u8 = 1;
const TRIGGER_PATTERN: u8 = 2;
const TRIGGER_INT_EDGE: u8 = 3;

fn invalid(field: &'static str, v: u8) -> DecodeError {
    DecodeError::InvalidValue {
        field,
        value: v.into(),
    }
}

impl HostMessage {
    /// Decode a payload of the given message type.
    ///
    /// Trailing bytes after the known fields are ignored: newer minor
    /// versions may append fields.
    pub fn decode(msg_type: u8, payload: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(payload);
        Ok(match msg_type {
            host_type::GET_INFO => HostMessage::GetInfo(GetInfo {
                host_major: r.u8()?,
                host_minor: r.u8()?,
            }),
            host_type::ARM => HostMessage::Arm(decode_arm(&mut r)?),
            host_type::ABORT => HostMessage::Abort,
            host_type::SELF_TEST => HostMessage::SelfTest(SelfTestConfig {
                clock_hz: r.u32()?,
                transactions: r.u32()?,
                seed: r.u32()?,
                dut: match r.u8()? {
                    0 => DutSafety::NoDutFitted,
                    1 => DutSafety::HoldDutInReset,
                    v => return Err(invalid("DUT safety", v)),
                },
            }),
            host_type::SET_POWER => HostMessage::SetPower(PowerConfig {
                enabled: match r.u8()? {
                    0 => false,
                    1 => true,
                    v => return Err(invalid("power enable", v)),
                },
                period_us: r.u32()?,
            }),
            host_type::GET_STATUS => HostMessage::GetStatus,
            msg_type => return Err(DecodeError::UnknownMessage { msg_type }),
        })
    }

    /// Decode a received frame.
    ///
    /// Frames of another major version are refused with
    /// [`DecodeError::IncompatibleVersion`], except [`host_type::GET_INFO`],
    /// whose layout is version-stable. A device must reply to that with its
    /// info, and to anything else from another major with
    /// [`ErrorKind::IncompatibleVersion`](crate::ErrorKind::IncompatibleVersion).
    pub fn from_frame(frame: &Frame<'_>) -> Result<Self, DecodeError> {
        if frame.header.major != PROTOCOL_MAJOR && frame.header.msg_type != host_type::GET_INFO {
            return Err(DecodeError::IncompatibleVersion {
                major: frame.header.major,
            });
        }
        Self::decode(frame.header.msg_type, frame.payload)
    }
}

fn decode_arm(r: &mut Reader<'_>) -> Result<ArmConfig, DecodeError> {
    let mode = ModeKind::decode(r.u8()?)?;
    let trigger_timeout_ms = r.u32()?;
    let max_duration_ms = r.u32()?;
    let trigger = match r.u8()? {
        TRIGGER_IMMEDIATE => Trigger::Immediate,
        TRIGGER_CS_FALLING => Trigger::CsFalling {
            cs: ChipSelect(r.u8()?),
        },
        TRIGGER_PATTERN => {
            let cs = ChipSelect(r.u8()?);
            let direction = match r.u8()? {
                0 => Direction::Out,
                1 => Direction::In,
                v => return Err(invalid("direction", v)),
            };
            let within = r.u16()?;
            // Any length decodes, so a bad one is reported as
            // `ArgField::PATTERN` by `validate`, not as a malformed message.
            let len = r.u8()?;
            let n = usize::from(len);
            let keep = n.min(MAX_PATTERN_LEN);
            let mut value = [0u8; MAX_PATTERN_LEN];
            let mut mask = [0u8; MAX_PATTERN_LEN];
            value[..keep].copy_from_slice(&r.bytes(n)?[..keep]);
            mask[..keep].copy_from_slice(&r.bytes(n)?[..keep]);
            Trigger::Pattern(BytePattern {
                cs,
                direction,
                within,
                len,
                value,
                mask,
            })
        }
        TRIGGER_INT_EDGE => Trigger::IntEdge {
            edge: match r.u8()? {
                0 => EdgeSelect::Falling,
                1 => EdgeSelect::Rising,
                2 => EdgeSelect::Either,
                v => return Err(invalid("edge", v)),
            },
        },
        v => return Err(invalid("trigger", v)),
    };
    let mode = match mode {
        ModeKind::Protocol => CaptureMode::Protocol(ProtocolLimits {
            max_transactions: r.u32()?,
            max_bytes: r.u32()?,
            max_tx_bytes: r.u32()?,
        }),
        ModeKind::Raw => CaptureMode::Raw(RawParams {
            sample_rate_hz: r.u32()?,
            samples: r.u32()?,
            pretrigger_samples: r.u32()?,
            channels: r.u8()?,
        }),
    };
    Ok(ArmConfig {
        trigger_timeout_ms,
        max_duration_ms,
        trigger,
        mode,
    })
}

fn encode_arm(a: &ArmConfig, w: &mut Writer<'_>) -> Result<(), EncodeError> {
    w.u8(a.mode.kind() as u8)?;
    w.u32(a.trigger_timeout_ms)?;
    w.u32(a.max_duration_ms)?;
    match &a.trigger {
        Trigger::Immediate => w.u8(TRIGGER_IMMEDIATE)?,
        Trigger::CsFalling { cs } => {
            w.u8(TRIGGER_CS_FALLING)?;
            w.u8(cs.0)?;
        }
        Trigger::Pattern(p) => {
            let n = usize::from(p.len);
            if n == 0 || n > MAX_PATTERN_LEN {
                return Err(EncodeError::TooLong {
                    field: "pattern",
                    len: n,
                    max: MAX_PATTERN_LEN,
                });
            }
            w.u8(TRIGGER_PATTERN)?;
            w.u8(p.cs.0)?;
            w.u8(p.direction as u8)?;
            w.u16(p.within)?;
            w.u8(p.len)?;
            w.bytes(&p.value[..n])?;
            w.bytes(&p.mask[..n])?;
        }
        Trigger::IntEdge { edge } => {
            w.u8(TRIGGER_INT_EDGE)?;
            w.u8(*edge as u8)?;
        }
    }
    match &a.mode {
        CaptureMode::Protocol(l) => {
            w.u32(l.max_transactions)?;
            w.u32(l.max_bytes)?;
            w.u32(l.max_tx_bytes)
        }
        CaptureMode::Raw(r) => {
            w.u32(r.sample_rate_hz)?;
            w.u32(r.samples)?;
            w.u32(r.pretrigger_samples)?;
            w.u8(r.channels)
        }
    }
}

impl Message for HostMessage {
    fn msg_type(&self) -> u8 {
        match self {
            HostMessage::GetInfo(_) => host_type::GET_INFO,
            HostMessage::Arm(_) => host_type::ARM,
            HostMessage::Abort => host_type::ABORT,
            HostMessage::SelfTest(_) => host_type::SELF_TEST,
            HostMessage::SetPower(_) => host_type::SET_POWER,
            HostMessage::GetStatus => host_type::GET_STATUS,
        }
    }

    fn encode_payload(&self, out: &mut [u8]) -> Result<usize, EncodeError> {
        let mut w = Writer::new(out);
        match self {
            HostMessage::GetInfo(g) => {
                w.u8(g.host_major)?;
                w.u8(g.host_minor)?;
            }
            HostMessage::Arm(a) => encode_arm(a, &mut w)?,
            HostMessage::Abort | HostMessage::GetStatus => {}
            HostMessage::SelfTest(s) => {
                w.u32(s.clock_hz)?;
                w.u32(s.transactions)?;
                w.u32(s.seed)?;
                w.u8(s.dut as u8)?;
            }
            HostMessage::SetPower(p) => {
                w.u8(u8::from(p.enabled))?;
                w.u32(p.period_us)?;
            }
        }
        Ok(w.len())
    }
}
