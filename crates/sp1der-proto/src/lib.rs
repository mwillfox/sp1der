//! Wire format shared by the SP1der analyzer firmware and the host.
//!
//! `no_std` and allocation-free. Every byte that crosses USB is defined here
//! and nowhere else (AGENTS.md, hard rule 2). The full specification is
//! `docs/usb-protocol.md`; this crate is its reference implementation.
//!
//! - [`record`]: capture records (transactions, overflow, edges, power
//!   samples, raw samples). The `.sp1cap` file and the USB stream carry the
//!   same record bytes.
//! - [`info`]: signals, pin map and firmware version encodings, shared by
//!   the device info message and the `.sp1cap` header.
//! - [`frame`]: COBS framing with a CRC-32 and a version byte, for the
//!   vendor bulk endpoints; a streaming [`FrameDecoder`] with a fixed
//!   buffer.
//! - [`host`]: host-to-device commands ([`HostMessage`]).
//! - [`device`]: device-to-host replies and the capture stream
//!   ([`DeviceMessage`]).
//! - [`usb`]: how a host finds the capture interface next to the
//!   CMSIS-DAP and UART interfaces.
//!
//! Decoders borrow from their input, never allocate, and never panic:
//! malformed input is a [`DecodeError`] or [`FrameError`].
//!
//! # Sending and receiving
//!
//! ```
//! use sp1der_proto::*;
//!
//! // Host: encode a command.
//! let mut wire = [0u8; MAX_FRAME_LEN];
//! let n = encode_frame(7, &HostMessage::GetInfo(GetInfo::default()), &mut wire).unwrap();
//!
//! // Device: feed received bytes (in any split) to a decoder.
//! let mut dec = FrameDecoder::<MAX_MESSAGE_LEN>::new();
//! let (_, event) = dec.feed(&wire[..n]);
//! let frame = event.unwrap().unwrap();
//! assert_eq!(frame.header.seq, 7);
//! assert!(matches!(HostMessage::from_frame(&frame), Ok(HostMessage::GetInfo(_))));
//! ```

#![no_std]

mod bytes;
pub mod cobs;
mod crc;
pub mod device;
mod error;
pub mod frame;
pub mod host;
pub mod info;
pub mod record;
pub mod usb;

pub use bytes::{read_u16, read_u32, read_u64};
pub use crc::crc32;
pub use device::{
    Armed, AssemblyError, DeviceInfo, DeviceMessage, DeviceState, ErrorKind, ErrorReport,
    FinishReason, Finished, MAX_PART_CHUNK, MAX_RECORD_BODY, MAX_RECORD_BODY_IN_MESSAGE,
    PartProgress, RecordAssembler, RecordFrames, RecordPart, Refusal, Status, Triggered,
    VersionInfo, capability, device_type, send_record, send_record_frames,
};
pub use error::{DecodeError, EncodeError};
pub use frame::{
    CRC_LEN, DELIMITER, FRAME_HEADER_LEN, Frame, FrameDecoder, FrameError, FrameHeader,
    MAX_FRAME_LEN, MAX_MESSAGE_LEN, MAX_PAYLOAD_LEN, Message, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    SeqEvent, SeqTracker, encode_frame, encode_frame_in_place, encode_raw_frame,
};
pub use host::{
    ArgField, ArmConfig, BytePattern, CaptureMode, Direction, DutSafety, EdgeSelect, GetInfo,
    HostMessage, MAX_PATTERN_LEN, ModeKind, PowerConfig, ProtocolLimits, RawParams,
    SELF_TEST_WATCH_MS, SelfTestConfig, Trigger, host_type,
};
pub use info::{FirmwareVersion, PinAssignment, PinMap, Signal};
pub use record::{
    ChipSelect, Edge, EdgeRecord, OverflowRecord, PowerRecord, RawHeader, RecordKind, RecordPrefix,
    RecordRef, TransactionHeader, power_flags, tx_flags,
};
