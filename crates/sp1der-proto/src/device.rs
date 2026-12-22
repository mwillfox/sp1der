//! Device-to-host messages: replies, status events and the capture stream.

use crate::bytes::{Reader, Writer};
use crate::error::{DecodeError, EncodeError};
use crate::frame::{
    Frame, MAX_FRAME_LEN, MAX_PAYLOAD_LEN, Message, PROTOCOL_MAJOR, encode_frame_in_place,
};
use crate::host::{ArgField, ModeKind};
use crate::info::{FirmwareVersion, PinAssignment, PinMap};
use crate::record::{RecordPrefix, RecordRef};

/// Device-to-host message type bytes (`0x80..=0xFF`).
pub mod device_type {
    /// [`DeviceMessage::Ack`](super::DeviceMessage::Ack).
    pub const ACK: u8 = 0x80;
    /// [`DeviceMessage::Error`](super::DeviceMessage::Error).
    pub const ERROR: u8 = 0x81;
    /// [`DeviceMessage::Info`](super::DeviceMessage::Info). Its first fields
    /// are version-stable.
    pub const DEVICE_INFO: u8 = 0x82;
    /// [`DeviceMessage::Status`](super::DeviceMessage::Status).
    pub const STATUS: u8 = 0x83;
    /// [`DeviceMessage::Armed`](super::DeviceMessage::Armed).
    pub const ARMED: u8 = 0x84;
    /// [`DeviceMessage::Triggered`](super::DeviceMessage::Triggered).
    pub const TRIGGERED: u8 = 0x85;
    /// [`DeviceMessage::Finished`](super::DeviceMessage::Finished).
    pub const FINISHED: u8 = 0x86;
    /// [`DeviceMessage::Record`](super::DeviceMessage::Record).
    pub const RECORD: u8 = 0x90;
    /// [`DeviceMessage::RecordPart`](super::DeviceMessage::RecordPart).
    pub const RECORD_PART: u8 = 0x91;
}

/// Largest record body that fits in one [`DeviceMessage::Record`]. Larger
/// records are sent as [`DeviceMessage::RecordPart`]s.
pub const MAX_RECORD_BODY_IN_MESSAGE: usize = MAX_PAYLOAD_LEN - RecordPrefix::LEN;

/// Largest chunk in one [`RecordPart`].
pub const MAX_PART_CHUNK: usize = MAX_PAYLOAD_LEN - RecordPart::HEADER_LEN;

/// Largest record body the USB stream carries: 1 MiB. Devices never send a
/// larger record (they truncate transactions and split raw sample blocks to
/// fit), and hosts reject a record part that claims more, so a host can
/// size its reassembly buffer from the first part safely.
pub const MAX_RECORD_BODY: usize = 1 << 20;

/// The device's state, as reported in [`Status`] and
/// [`ErrorKind::Busy`]. Unknown values are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceState(pub u8);

impl DeviceState {
    /// Nothing running.
    pub const IDLE: DeviceState = DeviceState(0);
    /// Armed, waiting for the trigger.
    pub const ARMED: DeviceState = DeviceState(1);
    /// Triggered, recording.
    pub const CAPTURING: DeviceState = DeviceState(2);
    /// Running the self-test generator.
    pub const SELF_TEST: DeviceState = DeviceState(3);
}

/// Why the device refused to start the self-test. Unknown values are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Refusal(pub u8);

impl Refusal {
    /// EXI clock activity was seen on CLK, so the board may be in a running
    /// console. Detail: clock edges counted during the check.
    pub const CLOCK_ACTIVITY: Refusal = Refusal(1);
    /// The DUT supply is powered and the DUT is not held in reset. Detail:
    /// DUT supply voltage in millivolts.
    pub const DUT_NOT_IN_RESET: Refusal = Refusal(2);
    /// Holding the DUT in reset was requested, but the device cannot drive
    /// or confirm the DUT RESET line. Detail: 0.
    pub const DUT_RESET_UNAVAILABLE: Refusal = Refusal(3);
    /// SP1's 3.3 V supply is powered, so the board is in a console that is
    /// on, even if its bus is idle. Detail: the sensed voltage in
    /// millivolts. Reserved: needs SP1 3.3 V sensing on the board.
    pub const CONSOLE_POWERED: Refusal = Refusal(4);
}

/// What went wrong, in an [`ErrorReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The device does not know this message type.
    UnknownMessage {
        /// The message type it received.
        msg_type: u8,
    },
    /// The command payload could not be decoded.
    Malformed,
    /// A command argument is out of range.
    InvalidArgument {
        /// Which argument.
        field: ArgField,
    },
    /// The command conflicts with what the device is doing.
    Busy {
        /// The current state.
        state: DeviceState,
    },
    /// Abort was sent with nothing running.
    NotActive,
    /// The command's frame has another major version.
    IncompatibleVersion {
        /// The device's protocol major version.
        device_major: u8,
    },
    /// The self-test was refused for safety. The generator never started.
    SelfTestRefused {
        /// Why.
        reason: Refusal,
        /// Reason-specific detail; see [`Refusal`].
        detail: u32,
    },
    /// The device knows the command but lacks the hardware or feature (for
    /// example no power monitor fitted).
    Unsupported {
        /// The message type.
        msg_type: u8,
    },
    /// A firmware fault.
    Internal {
        /// Firmware-specific code.
        code: u32,
    },
    /// An error code this version does not define.
    Other {
        /// The code byte.
        code: u8,
        /// The reason byte.
        reason: u8,
        /// The argument.
        arg: u32,
    },
}

mod error_code {
    pub const UNKNOWN_MESSAGE: u8 = 1;
    pub const MALFORMED: u8 = 2;
    pub const INVALID_ARGUMENT: u8 = 3;
    pub const BUSY: u8 = 4;
    pub const NOT_ACTIVE: u8 = 5;
    pub const INCOMPATIBLE_VERSION: u8 = 6;
    pub const SELF_TEST_REFUSED: u8 = 7;
    pub const UNSUPPORTED: u8 = 8;
    pub const INTERNAL: u8 = 9;
}

impl ErrorKind {
    fn to_parts(self) -> (u8, u8, u32) {
        use error_code::*;
        match self {
            ErrorKind::UnknownMessage { msg_type } => (UNKNOWN_MESSAGE, msg_type, 0),
            ErrorKind::Malformed => (MALFORMED, 0, 0),
            ErrorKind::InvalidArgument { field } => (INVALID_ARGUMENT, field.0, 0),
            ErrorKind::Busy { state } => (BUSY, state.0, 0),
            ErrorKind::NotActive => (NOT_ACTIVE, 0, 0),
            ErrorKind::IncompatibleVersion { device_major } => {
                (INCOMPATIBLE_VERSION, device_major, 0)
            }
            ErrorKind::SelfTestRefused { reason, detail } => (SELF_TEST_REFUSED, reason.0, detail),
            ErrorKind::Unsupported { msg_type } => (UNSUPPORTED, msg_type, 0),
            ErrorKind::Internal { code } => (INTERNAL, 0, code),
            ErrorKind::Other { code, reason, arg } => (code, reason, arg),
        }
    }

    fn from_parts(code: u8, reason: u8, arg: u32) -> Self {
        use error_code::*;
        match code {
            UNKNOWN_MESSAGE => ErrorKind::UnknownMessage { msg_type: reason },
            MALFORMED => ErrorKind::Malformed,
            INVALID_ARGUMENT => ErrorKind::InvalidArgument {
                field: ArgField(reason),
            },
            BUSY => ErrorKind::Busy {
                state: DeviceState(reason),
            },
            NOT_ACTIVE => ErrorKind::NotActive,
            INCOMPATIBLE_VERSION => ErrorKind::IncompatibleVersion {
                device_major: reason,
            },
            SELF_TEST_REFUSED => ErrorKind::SelfTestRefused {
                reason: Refusal(reason),
                detail: arg,
            },
            UNSUPPORTED => ErrorKind::Unsupported { msg_type: reason },
            INTERNAL => ErrorKind::Internal { code: arg },
            code => ErrorKind::Other { code, reason, arg },
        }
    }
}

/// An error reply or asynchronous error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorReport {
    /// The `seq` of the command this answers, or `None` for an error not
    /// caused by a command.
    pub to_seq: Option<u16>,
    /// What went wrong.
    pub kind: ErrorKind,
}

/// Device capability bits in [`DeviceInfo::capabilities`].
pub mod capability {
    /// Protocol-mode capture.
    pub const PROTOCOL_CAPTURE: u32 = 1 << 0;
    /// Raw timing capture.
    pub const RAW_TIMING: u32 = 1 << 1;
    /// Loopback self-test generator.
    pub const SELF_TEST: u32 = 1 << 2;
    /// DUT power monitor.
    pub const POWER_MONITOR: u32 = 1 << 3;
    /// Can hold the DUT in reset (for [`DutSafety::HoldDutInReset`](crate::DutSafety::HoldDutInReset)).
    pub const DUT_RESET: u32 = 1 << 4;
    /// Chip select falling edge trigger
    /// ([`Trigger::CsFalling`](crate::Trigger::CsFalling)).
    pub const TRIGGER_CS_FALLING: u32 = 1 << 5;
    /// Byte pattern trigger ([`Trigger::Pattern`](crate::Trigger::Pattern)).
    pub const TRIGGER_PATTERN: u32 = 1 << 6;
    /// INT edge trigger ([`Trigger::IntEdge`](crate::Trigger::IntEdge)).
    pub const TRIGGER_INT_EDGE: u32 = 1 << 7;
}

/// The version-stable start of [`DeviceInfo`]: readable from a device of
/// any protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionInfo<'a> {
    /// Device protocol major version.
    pub proto_major: u8,
    /// Device protocol minor version.
    pub proto_minor: u8,
    /// Analyzer firmware version.
    pub firmware: FirmwareVersion<'a>,
}

impl<'a> VersionInfo<'a> {
    /// Decode the version-stable prefix of a `DEVICE_INFO` payload of any
    /// major version (it starts with `to_seq`, which this skips).
    pub fn decode(payload: &'a [u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(payload);
        r.u16()?;
        Self::read(&mut r)
    }

    fn read(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        let proto_major = r.u8()?;
        let proto_minor = r.u8()?;
        let fw_len = usize::from(r.u8()?);
        Ok(VersionInfo {
            proto_major,
            proto_minor,
            firmware: FirmwareVersion::decode(r.bytes(fw_len)?)?,
        })
    }

    /// Whether a host of this build can talk to the device: the majors
    /// must match. Minor differences are fine.
    pub fn is_compatible(&self) -> bool {
        self.proto_major == PROTOCOL_MAJOR
    }
}

/// Device description, the reply to [`HostMessage::GetInfo`](crate::HostMessage::GetInfo).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo<'a> {
    /// The `seq` of the GetInfo command this answers (version-stable).
    pub to_seq: u16,
    /// Protocol and firmware version (version-stable layout).
    pub version: VersionInfo<'a>,
    /// Board serial number (UTF-8, for example the RP2350's unique ID in
    /// hex), the same string as the USB serial number descriptor. Lets a
    /// host tell several analyzers apart. May be empty.
    pub serial: &'a str,
    /// Hardware the firmware runs on (UTF-8), for example a board name and
    /// revision such as `sp1der-v1.0`, or `pico2` for a bare Pico 2 bench
    /// setup. May be empty.
    pub hardware: &'a str,
    /// Analyzer system clock in hertz.
    pub sys_clock_hz: u32,
    /// Capture ring buffer size in bytes.
    pub buffer_bytes: u32,
    /// Largest decoded frame the device accepts and sends.
    pub max_message_len: u16,
    /// Bits from [`capability`].
    pub capabilities: u32,
    /// Highest raw timing sample rate in hertz (0 if raw timing is not
    /// supported).
    pub max_raw_rate_hz: u32,
    /// Which GPIO samples which signal.
    pub pin_map: PinMap<'a>,
}

impl DeviceInfo<'_> {
    /// Largest number of pin map entries the message can carry.
    pub const MAX_PINS: usize = 255;
    /// Longest firmware version the message can carry, in bytes.
    pub const MAX_FIRMWARE_LEN: usize = 255;
    /// Longest serial number the message can carry, in bytes.
    pub const MAX_SERIAL_LEN: usize = 255;
    /// Longest hardware description the message can carry, in bytes.
    pub const MAX_HARDWARE_LEN: usize = 255;

    /// Whether the device has every capability bit in `bits`.
    pub fn has(&self, bits: u32) -> bool {
        self.capabilities & bits == bits
    }
}

/// Snapshot of the device state, the reply to
/// [`HostMessage::GetStatus`](crate::HostMessage::GetStatus).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// The `seq` of the GetStatus command this answers. Hosts match it, so
    /// a late reply to an earlier GetStatus never skews a clock mapping.
    pub to_seq: u16,
    /// What the device is doing.
    pub state: DeviceState,
    /// Whether DUT power sampling is on.
    pub power_enabled: bool,
    /// Current time on the device clock: nanoseconds since the device
    /// powered on. Hosts use it to map device time to wall-clock time.
    pub device_time_ns: u64,
    /// Capture buffer bytes waiting to be sent.
    pub buffer_used: u32,
    /// Transactions recorded since the last arm.
    pub transactions: u32,
    /// Transactions lost to overflow since the last arm.
    pub lost: u32,
    /// Overflow records sent since the last arm.
    pub overflows: u32,
}

/// A capture or self-test was armed and is waiting for its trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Armed {
    /// The `seq` of the Arm or SelfTest command.
    pub to_seq: u16,
    /// The capture mode.
    pub mode: ModeKind,
    /// When it was armed, on the device clock (nanoseconds since the device
    /// powered on).
    pub device_time_ns: u64,
}

/// The trigger fired. This instant is time 0 of the capture: every record
/// timestamp after this message, up to [`Finished`], counts nanoseconds
/// from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Triggered {
    /// When the trigger fired, on the device clock (nanoseconds since the
    /// device powered on). Subtract [`Armed::device_time_ns`] for the wait;
    /// map it to wall-clock time for the `.sp1cap` start time.
    pub device_time_ns: u64,
}

/// Why a capture ended. Unknown values are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FinishReason(pub u8);

impl FinishReason {
    /// A protocol limit was reached, or all raw samples were taken.
    pub const LIMIT: FinishReason = FinishReason(0);
    /// The trigger did not fire within the trigger timeout. Nothing was
    /// recorded.
    pub const TRIGGER_TIMEOUT: FinishReason = FinishReason(1);
    /// The maximum duration elapsed.
    pub const DURATION: FinishReason = FinishReason(2);
    /// The host sent Abort.
    pub const ABORTED: FinishReason = FinishReason(3);
    /// The self-test generator sent all its transactions.
    pub const SELF_TEST_DONE: FinishReason = FinishReason(4);
    /// A device fault ended the capture; an [`ErrorReport`] precedes this.
    pub const ERROR: FinishReason = FinishReason(5);
}

/// The capture ended. Every record of the capture was sent before this
/// message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finished {
    /// Why.
    pub reason: FinishReason,
    /// Transactions recorded.
    pub transactions: u32,
    /// Payload bytes recorded (DO plus DI, or raw samples).
    pub bytes: u64,
    /// Transactions lost to overflow, where the device knew the count.
    /// Overflow records may carry an unknown count (0), so nothing was lost
    /// only when [`overflows`](Self::overflows) is also 0.
    pub lost: u32,
    /// Overflow records sent.
    pub overflows: u32,
}

/// One piece of a record too large for one message.
///
/// The parts of a record are sent in order, back to back, with no other
/// record in between. Concatenating their chunks gives the record body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordPart<'a> {
    /// The record's kind and full body length (the same in every part).
    pub prefix: RecordPrefix,
    /// Offset of this chunk in the body.
    pub offset: u32,
    /// The bytes. Never empty.
    pub chunk: &'a [u8],
}

impl<'a> RecordPart<'a> {
    /// Bytes before the chunk: prefix and offset.
    pub const HEADER_LEN: usize = RecordPrefix::LEN + 4;

    fn decode(payload: &'a [u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(payload);
        let prefix = RecordPrefix::decode(r.bytes(RecordPrefix::LEN)?)?;
        if prefix.body_len as usize > MAX_RECORD_BODY {
            return Err(DecodeError::TooLong {
                field: "record body",
                len: prefix.body_len as usize,
                max: MAX_RECORD_BODY,
            });
        }
        let offset = r.u32()?;
        let chunk = r.rest();
        if chunk.is_empty() {
            return Err(DecodeError::Truncated {
                needed: Self::HEADER_LEN + 1,
                available: payload.len(),
            });
        }
        let end = u64::from(offset) + chunk.len() as u64;
        if end > u64::from(prefix.body_len) {
            return Err(DecodeError::LengthMismatch {
                expected: prefix.body_len as usize,
                actual: usize::try_from(end).unwrap_or(usize::MAX),
            });
        }
        Ok(RecordPart {
            prefix,
            offset,
            chunk,
        })
    }

    /// Whether this is the first part of its record.
    pub fn is_first(&self) -> bool {
        self.offset == 0
    }

    /// Whether this is the last part of its record.
    pub fn is_last(&self) -> bool {
        u64::from(self.offset) + self.chunk.len() as u64 == u64::from(self.prefix.body_len)
    }
}

fn check_record_len(record: &RecordRef<'_>) -> Result<RecordPrefix, EncodeError> {
    let prefix = record.prefix()?;
    if prefix.body_len as usize > MAX_RECORD_BODY {
        return Err(EncodeError::TooLong {
            field: "record body",
            len: prefix.body_len as usize,
            max: MAX_RECORD_BODY,
        });
    }
    Ok(prefix)
}

/// Send a record as one [`DeviceMessage::Record`], or as
/// [`DeviceMessage::RecordPart`]s if it is larger than
/// [`MAX_RECORD_BODY_IN_MESSAGE`]. `send` is called once per message, in
/// order. Records over [`MAX_RECORD_BODY`] are refused.
///
/// This copies each chunk into a stack buffer. The firmware should use
/// [`send_record_frames`], which needs only one frame buffer.
pub fn send_record<E: From<EncodeError>>(
    record: &RecordRef<'_>,
    mut send: impl FnMut(&DeviceMessage<'_>) -> Result<(), E>,
) -> Result<(), E> {
    let prefix = check_record_len(record)?;
    let total = record.body_len();
    if total <= MAX_RECORD_BODY_IN_MESSAGE {
        return send(&DeviceMessage::Record(*record));
    }
    let mut chunk = [0u8; MAX_PART_CHUNK];
    let mut offset = 0usize;
    while offset < total {
        let n = record.copy_body(offset, &mut chunk);
        send(&DeviceMessage::RecordPart(RecordPart {
            prefix,
            // `offset < total <= MAX_RECORD_BODY`.
            offset: offset as u32,
            chunk: &chunk[..n],
        }))?;
        offset += n;
    }
    Ok(())
}

/// A record part encoded straight from the record, with no chunk buffer.
struct PartOf<'r, 'a> {
    record: &'r RecordRef<'a>,
    prefix: RecordPrefix,
    offset: usize,
}

impl Message for PartOf<'_, '_> {
    fn msg_type(&self) -> u8 {
        device_type::RECORD_PART
    }

    fn encode_payload(&self, out: &mut [u8]) -> Result<usize, EncodeError> {
        let mut w = Writer::new(out);
        w.bytes(&self.prefix.encode())?;
        // `offset < body_len <= MAX_RECORD_BODY`.
        w.u32(self.offset as u32)?;
        let head = w.len();
        let room = out.len().saturating_sub(head).min(MAX_PART_CHUNK);
        let n = self
            .record
            .copy_body(self.offset, &mut out[head..head + room]);
        Ok(head + n)
    }
}

/// Encode a record as frames, one at a time, in `buf`, and hand each
/// encoded frame to `send` (delimiter included). Frames get consecutive
/// sequence numbers starting at `*seq`, which is advanced past them.
///
/// This is [`send_record`] for the firmware: it uses no buffer besides
/// `buf`, so a send costs one frame buffer of stack or static memory.
/// A sender that must wait between frames (an async USB write, for
/// example) uses [`RecordFrames`], which produces the same frames one call
/// at a time.
pub fn send_record_frames<E: From<EncodeError>>(
    record: &RecordRef<'_>,
    seq: &mut u16,
    buf: &mut [u8; MAX_FRAME_LEN],
    mut send: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    let mut frames = RecordFrames::new(record)?;
    while let Some(n) = frames.next_frame(seq, buf)? {
        send(&buf[..n])?;
    }
    Ok(())
}

/// The frames of one record, encoded one at a time into a caller's buffer:
/// [`send_record_frames`] for senders that cannot send from inside a
/// callback, such as async firmware tasks.
///
/// ```
/// use sp1der_proto::*;
///
/// let record = RecordRef::Overflow(OverflowRecord { timestamp_ns: 5, lost: 0 });
/// let mut frames = RecordFrames::new(&record).unwrap();
/// let mut buf = [0u8; MAX_FRAME_LEN];
/// let mut seq = 0u16;
/// while let Some(n) = frames.next_frame(&mut seq, &mut buf).unwrap() {
///     let _frame = &buf[..n]; // write it out, awaiting as needed
/// }
/// assert_eq!(seq, 1);
/// ```
#[derive(Debug, Clone)]
pub struct RecordFrames<'r, 'a> {
    record: &'r RecordRef<'a>,
    prefix: RecordPrefix,
    /// Body offset of the next part; `None` once every frame was produced.
    offset: Option<usize>,
}

impl<'r, 'a> RecordFrames<'r, 'a> {
    /// Prepare to send `record`. Records over [`MAX_RECORD_BODY`] are
    /// refused here, before any frame is produced.
    pub fn new(record: &'r RecordRef<'a>) -> Result<Self, EncodeError> {
        let prefix = check_record_len(record)?;
        Ok(RecordFrames {
            record,
            prefix,
            offset: Some(0),
        })
    }

    /// Encode the next frame into `buf` with sequence number `*seq`, and
    /// advance `*seq`. Returns the number of bytes to send (delimiter
    /// included), or `None` when the record is complete.
    pub fn next_frame(
        &mut self,
        seq: &mut u16,
        buf: &mut [u8; MAX_FRAME_LEN],
    ) -> Result<Option<usize>, EncodeError> {
        let Some(offset) = self.offset else {
            return Ok(None);
        };
        let total = self.record.body_len();
        let n = if total <= MAX_RECORD_BODY_IN_MESSAGE {
            self.offset = None;
            encode_frame_in_place(*seq, &DeviceMessage::Record(*self.record), buf)?
        } else {
            let part = PartOf {
                record: self.record,
                prefix: self.prefix,
                offset,
            };
            let next = offset + MAX_PART_CHUNK.min(total - offset);
            self.offset = (next < total).then_some(next);
            encode_frame_in_place(*seq, &part, buf)?
        };
        *seq = seq.wrapping_add(1);
        Ok(Some(n))
    }
}

/// What a [`RecordAssembler`] did with a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartProgress {
    /// The part started a record: clear the body buffer before appending.
    pub first: bool,
    /// The part completed the record: the body buffer now holds it.
    pub last: bool,
}

/// A [`RecordPart`] arrived out of order: a part was lost, or a record was
/// left unfinished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssemblyError {
    /// A part arrived that does not continue the record in progress (or no
    /// record is in progress and the part is not a first part), or its
    /// frame does not directly follow the previous part's frame.
    UnexpectedPart {
        /// The record in progress and the offset expected next, if any.
        expected: Option<(RecordPrefix, u32)>,
        /// The part's prefix.
        prefix: RecordPrefix,
        /// The part's offset.
        offset: u32,
    },
    /// A record message arrived while a record was still being assembled.
    Interrupted {
        /// The unfinished record.
        prefix: RecordPrefix,
        /// Bytes of it received.
        received: u32,
    },
    /// The part claims a record body over [`MAX_RECORD_BODY`].
    TooLong {
        /// The claimed body length.
        body_len: u32,
    },
}

impl core::fmt::Display for AssemblyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            AssemblyError::UnexpectedPart { offset, .. } => {
                write!(
                    f,
                    "record part at offset {offset} does not continue a record"
                )
            }
            AssemblyError::Interrupted { prefix, received } => write!(
                f,
                "record of kind {:#04x} interrupted after {received} of {} bytes",
                prefix.kind.0, prefix.body_len
            ),
            AssemblyError::TooLong { body_len } => write!(
                f,
                "record part claims a {body_len}-byte body, limit is {MAX_RECORD_BODY}"
            ),
        }
    }
}

impl core::error::Error for AssemblyError {}

#[derive(Debug, Clone, Copy)]
struct InProgress {
    prefix: RecordPrefix,
    next_offset: u32,
    last_seq: u16,
}

/// Checks that [`RecordPart`]s arrive complete and in order. It stores no
/// data: the caller appends each chunk to its own buffer.
///
/// The parts of one record travel in consecutive frames, so the assembler
/// also checks the frame `seq`: a part from a later frame than expected
/// means parts were lost, even if its offset happens to fit (for example
/// the head of one record followed by the tail of another the same size).
///
/// On an error the assembler resets: drop the partial body, report the
/// loss (as an overflow), and offer the same part again with
/// [`push`](Self::push), which accepts it if it starts a new record. Call
/// [`reset`](Self::reset) on any other stream damage (a frame error, a
/// `seq` gap, an undecodable frame).
#[derive(Debug, Clone, Copy, Default)]
pub struct RecordAssembler {
    current: Option<InProgress>,
}

impl RecordAssembler {
    /// An idle assembler.
    pub const fn new() -> Self {
        RecordAssembler { current: None }
    }

    /// Whether a record is partly received.
    pub fn in_progress(&self) -> bool {
        self.current.is_some()
    }

    /// Drop the record in progress, if any. Returns its prefix and the
    /// bytes received, so the caller can report the loss.
    pub fn reset(&mut self) -> Option<(RecordPrefix, u32)> {
        self.current.take().map(|c| (c.prefix, c.next_offset))
    }

    /// Account for one part, received in the frame with sequence number
    /// `seq`.
    pub fn push(&mut self, seq: u16, part: &RecordPart<'_>) -> Result<PartProgress, AssemblyError> {
        if part.prefix.body_len as usize > MAX_RECORD_BODY {
            self.current = None;
            return Err(AssemblyError::TooLong {
                body_len: part.prefix.body_len,
            });
        }
        let first = match self.current {
            None if part.is_first() => true,
            Some(c)
                if c.prefix == part.prefix
                    && c.next_offset == part.offset
                    && c.last_seq.wrapping_add(1) == seq =>
            {
                false
            }
            current => {
                self.current = None;
                return Err(AssemblyError::UnexpectedPart {
                    expected: current.map(|c| (c.prefix, c.next_offset)),
                    prefix: part.prefix,
                    offset: part.offset,
                });
            }
        };
        let last = part.is_last();
        self.current = if last {
            None
        } else {
            Some(InProgress {
                prefix: part.prefix,
                // `is_last` is false, so the end is below `body_len: u32`.
                next_offset: part.offset + part.chunk.len() as u32,
                last_seq: seq,
            })
        };
        Ok(PartProgress { first, last })
    }

    /// Account for any message that is not a record part. Fails if it
    /// interrupts a record in progress (the assembler then resets).
    pub fn check_other(&mut self) -> Result<(), AssemblyError> {
        match self.reset() {
            None => Ok(()),
            Some((prefix, received)) => Err(AssemblyError::Interrupted { prefix, received }),
        }
    }
}

/// A message from the device to the host. Variable-length parts borrow
/// from the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceMessage<'a> {
    /// The command with this `seq` succeeded.
    Ack {
        /// The command's `seq`.
        to_seq: u16,
    },
    /// An error.
    Error(ErrorReport),
    /// Device description.
    Info(DeviceInfo<'a>),
    /// State snapshot.
    Status(Status),
    /// A capture was armed and waits for its trigger.
    Armed(Armed),
    /// The trigger fired: time 0 of the capture.
    Triggered(Triggered),
    /// The capture ended.
    Finished(Finished),
    /// One whole capture record.
    Record(RecordRef<'a>),
    /// One piece of a large capture record.
    RecordPart(RecordPart<'a>),
    /// A message type this version does not define. Skip it.
    Unknown {
        /// The message type.
        msg_type: u8,
        /// The raw payload.
        payload: &'a [u8],
    },
}

/// A UTF-8 string with a 1-byte length prefix.
fn read_str<'a>(r: &mut Reader<'a>) -> Result<&'a str, DecodeError> {
    let len = usize::from(r.u8()?);
    core::str::from_utf8(r.bytes(len)?).map_err(|_| DecodeError::InvalidUtf8)
}

fn write_str(w: &mut Writer<'_>, field: &'static str, s: &str) -> Result<(), EncodeError> {
    let len = u8::try_from(s.len()).map_err(|_| EncodeError::TooLong {
        field,
        len: s.len(),
        max: 255,
    })?;
    w.u8(len)?;
    w.bytes(s.as_bytes())
}

fn bool_byte(field: &'static str, v: u8) -> Result<bool, DecodeError> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(DecodeError::InvalidValue {
            field,
            value: v.into(),
        }),
    }
}

impl<'a> DeviceMessage<'a> {
    /// Decode a payload of the given message type.
    ///
    /// Fixed-layout payloads may carry trailing bytes (fields appended by a
    /// newer minor version); they are ignored. Unknown message types decode
    /// as [`DeviceMessage::Unknown`].
    pub fn decode(msg_type: u8, payload: &'a [u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(payload);
        Ok(match msg_type {
            device_type::ACK => DeviceMessage::Ack { to_seq: r.u16()? },
            device_type::ERROR => {
                let seq = r.u16()?;
                let flags = r.u8()?;
                let code = r.u8()?;
                let reason = r.u8()?;
                let arg = r.u32()?;
                DeviceMessage::Error(ErrorReport {
                    to_seq: (flags & 1 != 0).then_some(seq),
                    kind: ErrorKind::from_parts(code, reason, arg),
                })
            }
            device_type::DEVICE_INFO => {
                let to_seq = r.u16()?;
                let version = VersionInfo::read(&mut r)?;
                let serial = read_str(&mut r)?;
                let hardware = read_str(&mut r)?;
                let sys_clock_hz = r.u32()?;
                let buffer_bytes = r.u32()?;
                let max_message_len = r.u16()?;
                let capabilities = r.u32()?;
                let max_raw_rate_hz = r.u32()?;
                let pins = usize::from(r.u8()?);
                let pin_map = PinMap::decode(r.bytes(pins * PinAssignment::LEN)?)?;
                DeviceMessage::Info(DeviceInfo {
                    to_seq,
                    version,
                    serial,
                    hardware,
                    sys_clock_hz,
                    buffer_bytes,
                    max_message_len,
                    capabilities,
                    max_raw_rate_hz,
                    pin_map,
                })
            }
            device_type::STATUS => DeviceMessage::Status(Status {
                to_seq: r.u16()?,
                state: DeviceState(r.u8()?),
                power_enabled: bool_byte("power enabled", r.u8()?)?,
                device_time_ns: r.u64()?,
                buffer_used: r.u32()?,
                transactions: r.u32()?,
                lost: r.u32()?,
                overflows: r.u32()?,
            }),
            device_type::ARMED => DeviceMessage::Armed(Armed {
                to_seq: r.u16()?,
                mode: ModeKind::decode(r.u8()?)?,
                device_time_ns: r.u64()?,
            }),
            device_type::TRIGGERED => DeviceMessage::Triggered(Triggered {
                device_time_ns: r.u64()?,
            }),
            device_type::FINISHED => DeviceMessage::Finished(Finished {
                reason: FinishReason(r.u8()?),
                transactions: r.u32()?,
                bytes: r.u64()?,
                lost: r.u32()?,
                overflows: r.u32()?,
            }),
            device_type::RECORD => DeviceMessage::Record(RecordRef::decode_record(payload)?),
            device_type::RECORD_PART => DeviceMessage::RecordPart(RecordPart::decode(payload)?),
            msg_type => DeviceMessage::Unknown { msg_type, payload },
        })
    }

    /// Decode a received frame.
    ///
    /// Frames of another major version are refused with
    /// [`DecodeError::IncompatibleVersion`]. A host that gets this for a
    /// `DEVICE_INFO` frame can still read the device's versions with
    /// [`VersionInfo::decode`] to tell the user what to update.
    pub fn from_frame(frame: &Frame<'a>) -> Result<Self, DecodeError> {
        if frame.header.major != PROTOCOL_MAJOR {
            return Err(DecodeError::IncompatibleVersion {
                major: frame.header.major,
            });
        }
        Self::decode(frame.header.msg_type, frame.payload)
    }
}

impl Message for DeviceMessage<'_> {
    fn msg_type(&self) -> u8 {
        match self {
            DeviceMessage::Ack { .. } => device_type::ACK,
            DeviceMessage::Error(_) => device_type::ERROR,
            DeviceMessage::Info(_) => device_type::DEVICE_INFO,
            DeviceMessage::Status(_) => device_type::STATUS,
            DeviceMessage::Armed(_) => device_type::ARMED,
            DeviceMessage::Triggered(_) => device_type::TRIGGERED,
            DeviceMessage::Finished(_) => device_type::FINISHED,
            DeviceMessage::Record(_) => device_type::RECORD,
            DeviceMessage::RecordPart(_) => device_type::RECORD_PART,
            DeviceMessage::Unknown { msg_type, .. } => *msg_type,
        }
    }

    fn encode_payload(&self, out: &mut [u8]) -> Result<usize, EncodeError> {
        let mut w = Writer::new(out);
        match self {
            DeviceMessage::Ack { to_seq } => w.u16(*to_seq)?,
            DeviceMessage::Error(e) => {
                let (code, reason, arg) = e.kind.to_parts();
                w.u16(e.to_seq.unwrap_or(0))?;
                w.u8(u8::from(e.to_seq.is_some()))?;
                w.u8(code)?;
                w.u8(reason)?;
                w.u32(arg)?;
            }
            DeviceMessage::Info(i) => {
                let fw = i.version.firmware.as_bytes();
                let fw_len = u8::try_from(fw.len()).map_err(|_| EncodeError::TooLong {
                    field: "firmware version",
                    len: fw.len(),
                    max: DeviceInfo::MAX_FIRMWARE_LEN,
                })?;
                let pins = u8::try_from(i.pin_map.len()).map_err(|_| EncodeError::TooLong {
                    field: "pin map",
                    len: i.pin_map.len(),
                    max: DeviceInfo::MAX_PINS,
                })?;
                w.u16(i.to_seq)?;
                w.u8(i.version.proto_major)?;
                w.u8(i.version.proto_minor)?;
                w.u8(fw_len)?;
                w.bytes(fw)?;
                write_str(&mut w, "serial number", i.serial)?;
                write_str(&mut w, "hardware", i.hardware)?;
                w.u32(i.sys_clock_hz)?;
                w.u32(i.buffer_bytes)?;
                w.u16(i.max_message_len)?;
                w.u32(i.capabilities)?;
                w.u32(i.max_raw_rate_hz)?;
                w.u8(pins)?;
                w.bytes(i.pin_map.as_bytes())?;
            }
            DeviceMessage::Status(s) => {
                w.u16(s.to_seq)?;
                w.u8(s.state.0)?;
                w.u8(u8::from(s.power_enabled))?;
                w.u64(s.device_time_ns)?;
                w.u32(s.buffer_used)?;
                w.u32(s.transactions)?;
                w.u32(s.lost)?;
                w.u32(s.overflows)?;
            }
            DeviceMessage::Armed(a) => {
                w.u16(a.to_seq)?;
                w.u8(a.mode as u8)?;
                w.u64(a.device_time_ns)?;
            }
            DeviceMessage::Triggered(t) => w.u64(t.device_time_ns)?,
            DeviceMessage::Finished(f) => {
                w.u8(f.reason.0)?;
                w.u32(f.transactions)?;
                w.u64(f.bytes)?;
                w.u32(f.lost)?;
                w.u32(f.overflows)?;
            }
            DeviceMessage::Record(rec) => {
                w.bytes(&rec.prefix()?.encode())?;
                rec.write_body(&mut w)?;
            }
            DeviceMessage::RecordPart(p) => {
                let end = u64::from(p.offset) + p.chunk.len() as u64;
                if p.chunk.is_empty() || end > u64::from(p.prefix.body_len) {
                    return Err(EncodeError::TooLong {
                        field: "record part",
                        len: usize::try_from(end).unwrap_or(usize::MAX),
                        max: p.prefix.body_len as usize,
                    });
                }
                w.bytes(&p.prefix.encode())?;
                w.u32(p.offset)?;
                w.bytes(p.chunk)?;
            }
            DeviceMessage::Unknown { payload, .. } => w.bytes(payload)?,
        }
        Ok(w.len())
    }
}
