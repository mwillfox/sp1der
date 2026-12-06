//! Round trips, framing and robustness tests for the USB protocol.

use sp1der_proto::*;

/// Deterministic xorshift64 generator, so failures reproduce.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn frame_bytes<M: Message + ?Sized>(seq: u16, msg: &M) -> Vec<u8> {
    let mut out = [0u8; MAX_FRAME_LEN];
    let n = encode_frame(seq, msg, &mut out).unwrap();
    assert_eq!(out[n - 1], DELIMITER);
    assert!(!out[..n - 1].contains(&0), "COBS output contains a zero");
    out[..n].to_vec()
}

/// Feed `wire` to a fresh decoder in one go and collect what comes out.
fn decode_all(wire: &[u8], mut each: impl FnMut(Result<Frame<'_>, FrameError>)) {
    let mut dec = FrameDecoder::<MAX_MESSAGE_LEN>::new();
    let mut input = wire;
    while !input.is_empty() {
        let (used, ev) = dec.feed(input);
        input = &input[used..];
        if let Some(ev) = ev {
            each(ev);
        }
    }
}

fn host_round_trip(msg: HostMessage) {
    let wire = frame_bytes(0x1234, &msg);
    let mut n = 0;
    decode_all(&wire, |ev| {
        let frame = ev.unwrap();
        assert_eq!(frame.header.major, PROTOCOL_MAJOR);
        assert_eq!(frame.header.seq, 0x1234);
        assert_eq!(HostMessage::from_frame(&frame).unwrap(), msg);
        n += 1;
    });
    assert_eq!(n, 1);
}

fn device_round_trip(msg: DeviceMessage<'_>) {
    let wire = frame_bytes(0xFFFF, &msg);
    let mut n = 0;
    decode_all(&wire, |ev| {
        let frame = ev.unwrap();
        assert_eq!(frame.header.seq, 0xFFFF);
        assert_eq!(DeviceMessage::from_frame(&frame).unwrap(), msg);
        n += 1;
    });
    assert_eq!(n, 1);
}

fn pattern() -> BytePattern {
    BytePattern {
        cs: ChipSelect(2),
        direction: Direction::In,
        within: 16,
        len: 3,
        value: [0x12, 0x34, 0x56, 0, 0, 0, 0, 0],
        mask: [0xFF, 0xF0, 0xFF, 0, 0, 0, 0, 0],
    }
}

fn all_triggers() -> Vec<Trigger> {
    vec![
        Trigger::Immediate,
        Trigger::CsFalling { cs: ChipSelect(2) },
        Trigger::CsFalling {
            cs: ChipSelect::NONE,
        },
        Trigger::Pattern(pattern()),
        Trigger::Pattern(BytePattern::exact(ChipSelect(0), Direction::Out, 8, &[1; 8]).unwrap()),
        Trigger::IntEdge {
            edge: EdgeSelect::Falling,
        },
        Trigger::IntEdge {
            edge: EdgeSelect::Rising,
        },
        Trigger::IntEdge {
            edge: EdgeSelect::Either,
        },
    ]
}

fn all_modes() -> Vec<CaptureMode> {
    vec![
        CaptureMode::Protocol(ProtocolLimits::default()),
        CaptureMode::Protocol(ProtocolLimits {
            max_transactions: 500,
            max_bytes: 1 << 20,
            max_tx_bytes: 4096,
        }),
        CaptureMode::Raw(RawParams {
            sample_rate_hz: 150_000_000,
            samples: 300_000,
            pretrigger_samples: 30_000,
            channels: 0x1F,
        }),
    ]
}

fn all_host_messages() -> Vec<HostMessage> {
    let mut v = vec![
        HostMessage::GetInfo(GetInfo::default()),
        HostMessage::GetInfo(GetInfo {
            host_major: 9,
            host_minor: 200,
        }),
        HostMessage::Abort,
        HostMessage::GetStatus,
        HostMessage::SelfTest(SelfTestConfig {
            clock_hz: 32_000_000,
            transactions: 1000,
            seed: 0xDEAD_BEEF,
            dut: DutSafety::NoDutFitted,
        }),
        HostMessage::SelfTest(SelfTestConfig {
            clock_hz: 1_000_000,
            transactions: 1,
            seed: 0,
            dut: DutSafety::HoldDutInReset,
        }),
        HostMessage::SetPower(PowerConfig {
            enabled: true,
            period_us: 500,
        }),
        HostMessage::SetPower(PowerConfig {
            enabled: false,
            period_us: 0,
        }),
    ];
    for trigger in all_triggers() {
        for mode in all_modes() {
            v.push(HostMessage::Arm(ArmConfig {
                trigger_timeout_ms: 30_000,
                max_duration_ms: 2,
                trigger,
                mode,
            }));
        }
    }
    v
}

const FW: &str = "0.1.0+g1a2b3c4";
const PINS: [u8; 10] = [0, 2, 1, 3, 2, 4, 3, 5, 4, 6];

fn tx_body() -> (TransactionHeader, Vec<u8>, Vec<u8>) {
    (
        TransactionHeader {
            timestamp_ns: 1_204_000,
            clock_hz: 27_000_000,
            cs: ChipSelect(2),
            flags: tx_flags::TRUNCATED | 0x80,
            out_len: 0,
            in_len: 0,
        },
        vec![0x00, 0x00, 0x00, 0x00],
        vec![0x04, 0x02, 0x02, 0x00],
    )
}

fn with_device_messages(mut f: impl FnMut(DeviceMessage<'_>)) {
    let (h, out, inp) = tx_body();
    let samples: Vec<u8> = (0..300).map(|i| i as u8).collect();
    let info = DeviceInfo {
        to_seq: 0xBEEF,
        version: VersionInfo {
            proto_major: PROTOCOL_MAJOR,
            proto_minor: PROTOCOL_MINOR,
            firmware: FirmwareVersion(FW),
        },
        serial: "e66038b7134a3a2f",
        hardware: "sp1der-v1.0",
        sys_clock_hz: 150_000_000,
        buffer_bytes: 400 * 1024,
        max_message_len: MAX_MESSAGE_LEN as u16,
        capabilities: capability::PROTOCOL_CAPTURE
            | capability::POWER_MONITOR
            | capability::TRIGGER_CS_FALLING,
        max_raw_rate_hz: 150_000_000,
        pin_map: PinMap::decode(&PINS).unwrap(),
    };
    let mut msgs = vec![
        DeviceMessage::Ack { to_seq: 3 },
        DeviceMessage::Info(info),
        DeviceMessage::Info(DeviceInfo {
            version: VersionInfo {
                firmware: FirmwareVersion(""),
                ..info.version
            },
            serial: "",
            hardware: "",
            pin_map: PinMap::default(),
            ..info
        }),
        DeviceMessage::Status(Status {
            to_seq: 65_535,
            state: DeviceState::CAPTURING,
            power_enabled: true,
            device_time_ns: u64::MAX,
            buffer_used: 1234,
            transactions: 56,
            lost: 7,
            overflows: 2,
        }),
        DeviceMessage::Status(Status {
            to_seq: 0,
            state: DeviceState(200),
            power_enabled: false,
            device_time_ns: 0,
            buffer_used: 0,
            transactions: 0,
            lost: 0,
            overflows: 0,
        }),
        DeviceMessage::Armed(Armed {
            to_seq: 9,
            mode: ModeKind::Protocol,
            device_time_ns: 1_000,
        }),
        DeviceMessage::Armed(Armed {
            to_seq: 10,
            mode: ModeKind::Raw,
            device_time_ns: u64::MAX,
        }),
        DeviceMessage::Triggered(Triggered { device_time_ns: 42 }),
        DeviceMessage::Finished(Finished {
            reason: FinishReason::TRIGGER_TIMEOUT,
            transactions: 0,
            bytes: 0,
            lost: 0,
            overflows: 0,
        }),
        DeviceMessage::Finished(Finished {
            reason: FinishReason(77),
            transactions: 9,
            bytes: 1 << 40,
            lost: 3,
            overflows: 1,
        }),
        DeviceMessage::Record(RecordRef::Transaction {
            header: TransactionHeader {
                out_len: 4,
                in_len: 4,
                ..h
            },
            out: &out,
            inp: &inp,
        }),
        DeviceMessage::Record(RecordRef::Transaction {
            header: TransactionHeader {
                out_len: 4,
                in_len: 0,
                ..h
            },
            out: &out,
            inp: &[],
        }),
        DeviceMessage::Record(RecordRef::Overflow(OverflowRecord {
            timestamp_ns: 5,
            lost: 0,
        })),
        DeviceMessage::Record(RecordRef::Edge(EdgeRecord {
            timestamp_ns: 77,
            signal: Signal::CS,
            edge: Edge::Falling,
        })),
        DeviceMessage::Record(RecordRef::Edge(EdgeRecord {
            timestamp_ns: 78,
            signal: Signal::INT,
            edge: Edge::Rising,
        })),
        DeviceMessage::Record(RecordRef::Power(PowerRecord {
            timestamp_ns: 1_000_000,
            current_ua: -12_345,
            bus_mv: 3_300,
            flags: power_flags::OVERRANGE,
        })),
        DeviceMessage::Record(RecordRef::Raw {
            header: RawHeader {
                first_sample: -17,
                sample_rate_hz: 125_000_000,
                channels: 0xFF,
            },
            samples: &samples,
        }),
        DeviceMessage::Record(RecordRef::Unknown {
            kind: RecordKind(0x42),
            body: &[1, 0, 2],
        }),
        DeviceMessage::RecordPart(RecordPart {
            prefix: RecordPrefix {
                kind: RecordKind::RAW,
                body_len: 10_000,
            },
            offset: 2_000,
            chunk: &samples,
        }),
        DeviceMessage::Unknown {
            msg_type: 0xF0,
            payload: &[0, 1, 2, 0],
        },
    ];
    let errors = [
        ErrorKind::UnknownMessage { msg_type: 0x55 },
        ErrorKind::Malformed,
        ErrorKind::InvalidArgument {
            field: ArgField::PATTERN,
        },
        ErrorKind::Busy {
            state: DeviceState::ARMED,
        },
        ErrorKind::NotActive,
        ErrorKind::IncompatibleVersion { device_major: 1 },
        ErrorKind::SelfTestRefused {
            reason: Refusal::CLOCK_ACTIVITY,
            detail: 4096,
        },
        ErrorKind::SelfTestRefused {
            reason: Refusal::DUT_NOT_IN_RESET,
            detail: 3_290,
        },
        ErrorKind::SelfTestRefused {
            reason: Refusal::DUT_RESET_UNAVAILABLE,
            detail: 0,
        },
        ErrorKind::Unsupported {
            msg_type: host_type::SET_POWER,
        },
        ErrorKind::Internal { code: 0xC0FFEE },
        ErrorKind::Other {
            code: 200,
            reason: 1,
            arg: 2,
        },
    ];
    for kind in errors {
        msgs.push(DeviceMessage::Error(ErrorReport {
            to_seq: Some(11),
            kind,
        }));
        msgs.push(DeviceMessage::Error(ErrorReport { to_seq: None, kind }));
    }
    for m in msgs {
        f(m);
    }
}

#[test]
fn every_host_message_round_trips() {
    let all = all_host_messages();
    assert!(all.len() > 20);
    for msg in all {
        host_round_trip(msg);
    }
}

#[test]
fn every_device_message_round_trips() {
    with_device_messages(device_round_trip);
}

#[test]
fn payloads_have_documented_sizes() {
    let size = |m: &dyn Message| {
        let mut b = [0u8; MAX_PAYLOAD_LEN];
        m.encode_payload(&mut b).unwrap()
    };
    assert_eq!(size(&HostMessage::GetInfo(GetInfo::default())), 2);
    assert_eq!(size(&HostMessage::Abort), 0);
    assert_eq!(size(&HostMessage::GetStatus), 0);
    assert_eq!(
        size(&HostMessage::SetPower(PowerConfig {
            enabled: true,
            period_us: 1
        })),
        5
    );
    assert_eq!(
        size(&HostMessage::SelfTest(SelfTestConfig {
            clock_hz: 1,
            transactions: 1,
            seed: 1,
            dut: DutSafety::NoDutFitted
        })),
        13
    );
    let arm = |trigger, mode| {
        size(&HostMessage::Arm(ArmConfig {
            trigger_timeout_ms: 1,
            max_duration_ms: 0,
            trigger,
            mode,
        }))
    };
    let proto = CaptureMode::Protocol(ProtocolLimits::default());
    assert_eq!(arm(Trigger::Immediate, proto), 10 + 12);
    assert_eq!(
        arm(Trigger::CsFalling { cs: ChipSelect(2) }, proto),
        11 + 12
    );
    assert_eq!(arm(Trigger::Pattern(pattern()), proto), 10 + 5 + 6 + 12);
    let raw = all_modes()[2];
    assert_eq!(arm(Trigger::Immediate, raw), 10 + 13);
    assert_eq!(size(&DeviceMessage::Ack { to_seq: 0 }), 2);
    assert_eq!(
        size(&DeviceMessage::Error(ErrorReport {
            to_seq: None,
            kind: ErrorKind::Malformed
        })),
        9
    );
    assert_eq!(
        size(&DeviceMessage::Triggered(Triggered { device_time_ns: 0 })),
        8
    );
    assert_eq!(
        size(&DeviceMessage::Armed(Armed {
            to_seq: 0,
            mode: ModeKind::Raw,
            device_time_ns: 0
        })),
        11
    );
    assert_eq!(
        size(&DeviceMessage::Status(Status {
            to_seq: 0,
            state: DeviceState::IDLE,
            power_enabled: false,
            device_time_ns: 0,
            buffer_used: 0,
            transactions: 0,
            lost: 0,
            overflows: 0
        })),
        28
    );
    assert_eq!(
        size(&DeviceMessage::Finished(Finished {
            reason: FinishReason::LIMIT,
            transactions: 0,
            bytes: 0,
            lost: 0,
            overflows: 0
        })),
        21
    );
}

/// The exact bytes of one frame, so the spec's worked example stays true.
#[test]
fn known_frame_bytes() {
    let wire = frame_bytes(1, &HostMessage::Abort);
    // Decoded: 01 03 01 00 | crc32(01 03 01 00) little-endian.
    let crc = crc32(&[0x01, 0x03, 0x01, 0x00]).to_le_bytes();
    let mut raw = vec![0x01, 0x03, 0x01, 0x00];
    raw.extend_from_slice(&crc);
    let mut expect = [0u8; 16];
    let n = cobs::encode(&raw, &mut expect).unwrap();
    assert_eq!(&wire[..wire.len() - 1], &expect[..n]);
    // 01 03 01 00 -> COBS block "04 01 03 01" then the zero starts a new block.
    assert_eq!(&wire[..4], &[0x04, 0x01, 0x03, 0x01]);
}

/// Every message, concatenated, fed in chunks of every size from 1 to 70
/// bytes and in random splits, comes out the same.
#[test]
fn framing_survives_any_split() {
    let mut wire = Vec::new();
    let mut expected = Vec::new();
    let mut seq = 0u16;
    for m in all_host_messages() {
        wire.extend(frame_bytes(seq, &m));
        expected.push((seq, m));
        seq = seq.wrapping_add(1);
    }
    let check = |splits: &mut dyn FnMut() -> usize| {
        let mut dec = FrameDecoder::<MAX_MESSAGE_LEN>::new();
        let mut got = Vec::new();
        let mut pos = 0;
        while pos < wire.len() {
            let end = (pos + splits()).min(wire.len());
            let mut chunk = &wire[pos..end];
            while !chunk.is_empty() {
                let (used, ev) = dec.feed(chunk);
                chunk = &chunk[used..];
                if let Some(ev) = ev {
                    let f = ev.unwrap();
                    got.push((f.header.seq, HostMessage::from_frame(&f).unwrap()));
                }
            }
            pos = end;
        }
        assert_eq!(got, expected);
    };
    for size in 1..=70 {
        check(&mut || size);
    }
    let mut rng = Rng(0x5EED_0001);
    for _ in 0..50 {
        check(&mut || 1 + rng.below(200));
    }
}

#[test]
fn decoder_resyncs_after_garbage_and_corruption() {
    let good = frame_bytes(5, &HostMessage::GetStatus);
    let next = frame_bytes(6, &HostMessage::Abort);

    // Joining mid-frame: the tail of a frame, then a good frame.
    let mut wire = good[3..].to_vec();
    wire.extend(&next);
    let mut events = Vec::new();
    decode_all(&wire, |ev| events.push(ev.map(|f| f.header.seq)));
    assert_eq!(events.len(), 2);
    assert!(events[0].is_err());
    assert_eq!(events[1], Ok(6));

    // A flipped byte fails the CRC (or COBS), then decoding continues.
    for i in 0..good.len() - 1 {
        for flip in [0x01u8, 0x80, 0xFF] {
            let mut bad = good.clone();
            bad[i] ^= flip;
            bad.extend(&next);
            let mut seqs = Vec::new();
            let mut errors = 0;
            decode_all(&bad, |ev| match ev {
                Ok(f) => seqs.push(f.header.seq),
                Err(_) => errors += 1,
            });
            assert!(seqs.ends_with(&[6]), "byte {i} flip {flip:#x}: {seqs:?}");
            assert!(!seqs.contains(&5), "corrupt frame accepted");
            assert!(errors >= 1);
        }
    }

    // Leading delimiters and empty frames are ignored silently.
    let mut wire = vec![0, 0, 0];
    wire.extend(&good);
    wire.push(0);
    let mut events = Vec::new();
    decode_all(&wire, |ev| events.push(ev.map(|f| f.header.seq)));
    assert_eq!(events, vec![Ok(5)]);

    // Too short to hold a header and CRC.
    let mut events = Vec::new();
    decode_all(&[0x02, 0x07, 0x00], |ev| events.push(ev.map(|_| ())));
    assert_eq!(events, vec![Err(FrameError::TooShort { len: 1 })]);

    // A frame that ends inside a COBS block.
    let mut events = Vec::new();
    decode_all(&[0x09, 0x07, 0x00], |ev| events.push(ev.map(|_| ())));
    assert_eq!(events, vec![Err(FrameError::Cobs)]);
}

#[test]
fn oversized_frames_are_dropped_and_decoding_continues() {
    // A decoder with a small buffer gets a frame too large for it.
    let big = frame_bytes(
        1,
        &DeviceMessage::Unknown {
            msg_type: 0xF1,
            payload: &[7; 100],
        },
    );
    let small = frame_bytes(2, &DeviceMessage::Ack { to_seq: 1 });
    let mut wire = big.clone();
    wire.extend(&small);
    let mut dec = FrameDecoder::<32>::new();
    let mut events = Vec::new();
    let mut input = &wire[..];
    while !input.is_empty() {
        let (used, ev) = dec.feed(input);
        input = &input[used..];
        if let Some(ev) = ev {
            events.push(ev.map(|f| f.header.seq));
        }
    }
    assert_eq!(events, vec![Err(FrameError::TooLong { max: 32 }), Ok(2)]);

    // A payload larger than the protocol allows cannot be encoded.
    let huge = vec![1u8; MAX_PAYLOAD_LEN + 1];
    let mut out = vec![0u8; 2 * MAX_FRAME_LEN];
    assert!(matches!(
        encode_frame(
            0,
            &DeviceMessage::Unknown {
                msg_type: 0xF1,
                payload: &huge
            },
            &mut out
        ),
        Err(EncodeError::TooLong { .. })
    ));
    // The largest payload fits in MAX_FRAME_LEN, even with no zero bytes.
    let max = vec![1u8; MAX_PAYLOAD_LEN];
    let mut out = [0u8; MAX_FRAME_LEN];
    let n = encode_frame(
        0,
        &DeviceMessage::Unknown {
            msg_type: 0xF1,
            payload: &max,
        },
        &mut out,
    )
    .unwrap();
    assert!(n <= MAX_FRAME_LEN);
    // A too-small output buffer is an error, not a panic.
    // GetStatus is 8 decoded bytes: at most 9 COBS bytes plus the delimiter.
    for len in 0..10 {
        let mut out = vec![0u8; len];
        assert!(encode_frame(0, &HostMessage::GetStatus, &mut out).is_err());
    }
}

#[test]
fn version_mismatch_is_rejected_cleanly() {
    // A device speaking a future major version.
    let mut info_payload = [0u8; 64];
    let info = DeviceMessage::Info(DeviceInfo {
        to_seq: 0,
        version: VersionInfo {
            proto_major: PROTOCOL_MAJOR + 1,
            proto_minor: 0,
            firmware: FirmwareVersion("9.0.0"),
        },
        serial: "",
        hardware: "",
        sys_clock_hz: 1,
        buffer_bytes: 1,
        max_message_len: 64,
        capabilities: 0,
        max_raw_rate_hz: 0,
        pin_map: PinMap::default(),
    });
    let n = info.encode_payload(&mut info_payload).unwrap();
    // Pretend the rest of the payload changed shape in that version.
    let mut future = info_payload[..2 + 3 + 5].to_vec();
    future.extend_from_slice(&[0xEE; 3]);
    let mut wire = [0u8; MAX_FRAME_LEN];
    let len = encode_raw_frame(
        FrameHeader {
            major: PROTOCOL_MAJOR + 1,
            msg_type: device_type::DEVICE_INFO,
            seq: 0,
        },
        &future,
        &mut wire,
    )
    .unwrap();
    assert!(n > future.len());
    let mut seen = false;
    decode_all(&wire[..len], |ev| {
        let frame = ev.unwrap();
        assert_eq!(
            DeviceMessage::from_frame(&frame),
            Err(DecodeError::IncompatibleVersion {
                major: PROTOCOL_MAJOR + 1
            })
        );
        let v = VersionInfo::decode(frame.payload).unwrap();
        assert!(!v.is_compatible());
        assert_eq!(v.firmware.as_str(), "9.0.0");
        seen = true;
    });
    assert!(seen);

    // A host speaking another major: GetInfo is still understood, other
    // commands are refused.
    for (msg_type, payload, ok) in [
        (host_type::GET_INFO, &[2u8, 0][..], true),
        (host_type::ABORT, &[][..], false),
    ] {
        let len = encode_raw_frame(
            FrameHeader {
                major: PROTOCOL_MAJOR + 1,
                msg_type,
                seq: 1,
            },
            payload,
            &mut wire,
        )
        .unwrap();
        decode_all(&wire[..len], |ev| {
            let r = HostMessage::from_frame(&ev.unwrap());
            assert_eq!(r.is_ok(), ok, "{r:?}");
        });
    }

    let current = VersionInfo {
        proto_major: PROTOCOL_MAJOR,
        proto_minor: PROTOCOL_MINOR + 3,
        firmware: FirmwareVersion("x"),
    };
    assert!(current.is_compatible());
}

#[test]
fn newer_minor_trailing_fields_are_ignored() {
    let mut payload = [0u8; 64];
    let msg = HostMessage::SetPower(PowerConfig {
        enabled: true,
        period_us: 250,
    });
    let n = msg.encode_payload(&mut payload).unwrap();
    assert_eq!(
        HostMessage::decode(host_type::SET_POWER, &payload[..n + 4]).unwrap(),
        msg
    );
    let ack = DeviceMessage::Ack { to_seq: 4 };
    assert_eq!(
        DeviceMessage::decode(device_type::ACK, &[4, 0, 9, 9]).unwrap(),
        ack
    );
}

#[test]
fn unknown_types_and_invalid_values() {
    assert_eq!(
        HostMessage::decode(0x7E, &[]),
        Err(DecodeError::UnknownMessage { msg_type: 0x7E })
    );
    assert!(matches!(
        DeviceMessage::decode(0xEE, &[1, 2]),
        Ok(DeviceMessage::Unknown { msg_type: 0xEE, .. })
    ));
    // Self-test DUT safety value 2 is undefined.
    let mut p = vec![0u8; 12];
    p.push(2);
    assert!(matches!(
        HostMessage::decode(host_type::SELF_TEST, &p),
        Err(DecodeError::InvalidValue { .. })
    ));
    // Power enable must be 0 or 1.
    assert!(matches!(
        HostMessage::decode(host_type::SET_POWER, &[2, 0, 0, 0, 0]),
        Err(DecodeError::InvalidValue { .. })
    ));
    // Pattern lengths 0, 9 and 255 decode, then fail validation with the
    // PATTERN field (an InvalidArgument reply, not Malformed).
    for len in [0u8, 9, 255] {
        let mut p = vec![0u8, 1, 0, 0, 0, 1, 0, 0, 0, 2, 2, 0, 8, 0, len];
        p.extend(vec![0u8; 2 * usize::from(len) + 12]);
        let Ok(HostMessage::Arm(a)) = HostMessage::decode(host_type::ARM, &p) else {
            panic!("pattern length {len} did not decode");
        };
        assert_eq!(a.validate(), Err(ArgField::PATTERN), "len {len}");
        // Cut short inside the pattern: truncated.
        let cut = 15 + usize::from(len);
        if len > 0 {
            assert!(HostMessage::decode(host_type::ARM, &p[..cut]).is_err());
        }
    }
    // Unknown mode and trigger.
    assert!(HostMessage::decode(host_type::ARM, &[2, 1, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    assert!(HostMessage::decode(host_type::ARM, &[0, 1, 0, 0, 0, 0, 0, 0, 0, 9]).is_err());
    // Edge record with an undefined edge value.
    let mut body = EdgeRecord {
        timestamp_ns: 1,
        signal: Signal::CS,
        edge: Edge::Rising,
    }
    .encode();
    body[9] = 2;
    assert!(EdgeRecord::decode(&body).is_err());
    // Raw record with a zero sample rate.
    let h = RawHeader {
        first_sample: -17,
        sample_rate_hz: 0,
        channels: 1,
    };
    assert!(RawHeader::split_body(&h.encode()).is_err());
    // A record message whose prefix disagrees with its length.
    let mut p = RecordPrefix {
        kind: RecordKind::OVERFLOW,
        body_len: 12,
    }
    .encode()
    .to_vec();
    p.extend([0u8; 11]);
    assert!(DeviceMessage::decode(device_type::RECORD, &p).is_err());
    p.extend([0u8; 2]);
    assert!(DeviceMessage::decode(device_type::RECORD, &p).is_err());
    // A record part past the end of its record, or empty.
    let mut p = RecordPrefix {
        kind: RecordKind::RAW,
        body_len: 10,
    }
    .encode()
    .to_vec();
    p.extend(8u32.to_le_bytes());
    assert!(DeviceMessage::decode(device_type::RECORD_PART, &p).is_err());
    p.extend([1, 2]);
    assert!(DeviceMessage::decode(device_type::RECORD_PART, &p).is_ok());
    p.push(3);
    assert!(DeviceMessage::decode(device_type::RECORD_PART, &p).is_err());
    // Device info pin count larger than what follows (to_seq, version 1.0,
    // empty firmware, serial and hardware).
    let mut p = vec![0, 0, 1, 0, 0, 0, 0];
    p.extend([0u8; 18]);
    p.push(3);
    p.extend([0u8; 5]);
    assert!(DeviceMessage::decode(device_type::DEVICE_INFO, &p).is_err());
    p.push(0);
    assert!(DeviceMessage::decode(device_type::DEVICE_INFO, &p).is_ok());
    // Serial number that is not UTF-8.
    p[5] = 1;
    p.insert(6, 0xFF);
    assert_eq!(
        DeviceMessage::decode(device_type::DEVICE_INFO, &p),
        Err(DecodeError::InvalidUtf8)
    );
    // Firmware version that is not UTF-8.
    assert_eq!(
        VersionInfo::decode(&[0, 0, 1, 0, 1, 0xFF]),
        Err(DecodeError::InvalidUtf8)
    );
}

#[test]
fn every_truncation_is_an_error() {
    for msg in all_host_messages() {
        let mut p = [0u8; MAX_PAYLOAD_LEN];
        let n = msg.encode_payload(&mut p).unwrap();
        for cut in 0..n {
            assert!(
                HostMessage::decode(msg.msg_type(), &p[..cut]).is_err(),
                "{msg:?} cut at {cut} decoded"
            );
        }
    }
    with_device_messages(|msg| {
        if matches!(msg, DeviceMessage::Unknown { .. }) {
            return;
        }
        let mut p = [0u8; MAX_PAYLOAD_LEN];
        let n = msg.encode_payload(&mut p).unwrap();
        for cut in 0..n {
            let r = DeviceMessage::decode(msg.msg_type(), &p[..cut]);
            // A record part cut inside its chunk is a shorter valid part.
            if let (DeviceMessage::RecordPart(_), Ok(DeviceMessage::RecordPart(_))) = (&msg, &r) {
                assert!(cut > RecordPart::HEADER_LEN);
                continue;
            }
            assert!(r.is_err(), "{msg:?} cut at {cut} decoded as {r:?}");
        }
    });
}

#[test]
fn random_payloads_never_panic() {
    let mut rng = Rng(0x5EED_0002);
    for _ in 0..20_000 {
        let len = rng.below(64);
        let payload = rng.bytes(len);
        let t = rng.next() as u8;
        let _ = HostMessage::decode(t, &payload);
        let _ = DeviceMessage::decode(t, &payload);
        let _ = DeviceMessage::decode(t | 0x80, &payload);
        let _ = HostMessage::decode(t & 0x07, &payload);
        let _ = DeviceMessage::decode(0x80 | (t & 0x07), &payload);
        let _ = DeviceMessage::decode(0x90 | (t & 0x01), &payload);
        let _ = VersionInfo::decode(&payload);
        let _ = RecordRef::decode(RecordKind(t & 0x07), &payload);
        let _ = RecordRef::decode_record(&payload);
        let _ = PinMap::decode(&payload);
    }
}

#[test]
fn random_streams_and_mutated_frames_never_panic() {
    let mut rng = Rng(0x5EED_0003);
    // Pure noise, with some zeros so frames end.
    let mut dec = FrameDecoder::<MAX_MESSAGE_LEN>::new();
    for _ in 0..2_000 {
        let len = 1 + rng.below(300);
        let mut chunk = rng.bytes(len);
        for b in chunk.iter_mut() {
            if rng.below(40) == 0 {
                *b = 0;
            }
        }
        let mut input = &chunk[..];
        while !input.is_empty() {
            let (used, ev) = dec.feed(input);
            assert!(used >= 1);
            input = &input[used..];
            if let Some(Ok(f)) = ev {
                let _ = HostMessage::from_frame(&f);
                let _ = DeviceMessage::from_frame(&f);
            }
        }
    }
    // Valid frames with random bytes changed, removed or inserted.
    let mut frames = Vec::new();
    for m in all_host_messages() {
        frames.push(frame_bytes(1, &m));
    }
    with_device_messages(|m| frames.push(frame_bytes(2, &m)));
    for _ in 0..20_000 {
        let mut f = frames[rng.below(frames.len())].clone();
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(f.len());
            match rng.below(3) {
                0 => f[i] = rng.next() as u8,
                1 => {
                    f.remove(i);
                }
                _ => f.insert(i, rng.next() as u8),
            }
            if f.is_empty() {
                break;
            }
        }
        let mut dec = FrameDecoder::<MAX_MESSAGE_LEN>::new();
        let mut input = &f[..];
        while !input.is_empty() {
            let (used, ev) = dec.feed(input);
            input = &input[used..];
            if let Some(Ok(frame)) = ev {
                let _ = HostMessage::from_frame(&frame);
                let _ = DeviceMessage::from_frame(&frame);
            }
        }
    }
}

#[test]
fn large_records_split_and_reassemble() {
    let out: Vec<u8> = (0..5_000u32).map(|i| (i * 7) as u8).collect();
    let inp: Vec<u8> = (0..3_333u32).map(|i| (i * 13) as u8).collect();
    let record = RecordRef::Transaction {
        header: TransactionHeader {
            timestamp_ns: 99,
            clock_hz: 16_000_000,
            cs: ChipSelect(2),
            flags: 0,
            out_len: 0,
            in_len: 0,
        },
        out: &out,
        inp: &inp,
    };
    let mut expected = vec![0u8; record.body_len()];
    assert_eq!(record.encode_body(&mut expected), Ok(expected.len()));

    // Sender side: frames on the wire.
    let mut wire = Vec::new();
    let mut seq = 0u16;
    send_record(&record, |m| -> Result<(), EncodeError> {
        let mut buf = [0u8; MAX_FRAME_LEN];
        let n = encode_frame(seq, m, &mut buf)?;
        wire.extend_from_slice(&buf[..n]);
        seq += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(seq as usize, expected.len().div_ceil(MAX_PART_CHUNK));

    // Receiver side.
    let mut asm = RecordAssembler::new();
    let mut body = Vec::new();
    let mut done = None;
    let mut tracker = SeqTracker::new();
    decode_all(&wire, |ev| {
        let frame = ev.unwrap();
        assert_eq!(tracker.observe(frame.header.seq), SeqEvent::InOrder);
        match DeviceMessage::from_frame(&frame).unwrap() {
            DeviceMessage::RecordPart(p) => {
                let progress = asm.push(frame.header.seq, &p).unwrap();
                if progress.first {
                    body.clear();
                }
                body.extend_from_slice(p.chunk);
                if progress.last {
                    done = Some(p.prefix);
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    });
    let prefix = done.unwrap();
    assert_eq!(prefix.kind, RecordKind::TRANSACTION);
    assert_eq!(body, expected);
    let RecordRef::Transaction { out: o, inp: i, .. } =
        RecordRef::decode(prefix.kind, &body).unwrap()
    else {
        panic!()
    };
    assert_eq!((o, i), (&out[..], &inp[..]));

    // A small record is one message.
    let small = RecordRef::Power(PowerRecord {
        timestamp_ns: 1,
        current_ua: 2,
        bus_mv: 3,
        flags: 0,
    });
    let mut count = 0;
    send_record(&small, |m| -> Result<(), EncodeError> {
        assert_eq!(*m, DeviceMessage::Record(small));
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn copy_body_matches_encode_body_at_every_offset() {
    let samples: Vec<u8> = (0..50).collect();
    let records = [
        RecordRef::Raw {
            header: RawHeader {
                first_sample: 3,
                sample_rate_hz: 10,
                channels: 3,
            },
            samples: &samples,
        },
        RecordRef::Transaction {
            header: tx_body().0,
            out: &samples[..7],
            inp: &samples[7..20],
        },
        RecordRef::Edge(EdgeRecord {
            timestamp_ns: 1,
            signal: Signal::CS,
            edge: Edge::Falling,
        }),
        RecordRef::Unknown {
            kind: RecordKind(0x77),
            body: &samples,
        },
    ];
    for r in records {
        let mut full = vec![0u8; r.body_len()];
        r.encode_body(&mut full).unwrap();
        for offset in 0..=full.len() + 2 {
            for size in [1, 3, 64] {
                let mut buf = vec![0u8; size];
                let n = r.copy_body(offset, &mut buf);
                let expect = &full[offset.min(full.len())..];
                assert_eq!(&buf[..n], &expect[..expect.len().min(size)]);
            }
        }
    }
}

#[test]
fn assembler_detects_lost_and_interrupted_parts() {
    let prefix = RecordPrefix {
        kind: RecordKind::RAW,
        body_len: 30,
    };
    let part = |offset: u32, len: usize| RecordPart {
        prefix,
        offset,
        chunk: &[1u8; 30][..len],
    };
    let mut asm = RecordAssembler::new();
    assert_eq!(
        asm.push(1, &part(0, 10)),
        Ok(PartProgress {
            first: true,
            last: false
        })
    );
    // Part at 10..20 lost.
    assert!(matches!(
        asm.push(3, &part(20, 10)),
        Err(AssemblyError::UnexpectedPart {
            expected: Some((_, 10)),
            offset: 20,
            ..
        })
    ));
    assert!(!asm.in_progress());
    // A continuation part with nothing in progress.
    assert!(asm.push(4, &part(20, 10)).is_err());
    // A new record starts cleanly after the error.
    assert!(asm.push(5, &part(0, 10)).unwrap().first);
    assert_eq!(
        asm.push(6, &part(10, 20)),
        Ok(PartProgress {
            first: false,
            last: true
        })
    );
    assert_eq!(asm.check_other(), Ok(()));
    // Another message in the middle of a record.
    asm.push(7, &part(0, 10)).unwrap();
    assert_eq!(
        asm.check_other(),
        Err(AssemblyError::Interrupted {
            prefix,
            received: 10
        })
    );
    // A different record in the middle of one.
    asm.push(65_535, &part(0, 10)).unwrap();
    let other = RecordPart {
        prefix: RecordPrefix {
            kind: RecordKind::TRANSACTION,
            body_len: 30,
        },
        offset: 10,
        chunk: &[0; 5],
    };
    assert!(asm.push(0, &other).is_err());
    // The offset fits, but frames were lost between the parts: the head of
    // one record and the tail of another of the same kind and size.
    asm.push(65_535, &part(0, 10)).unwrap();
    assert!(matches!(
        asm.push(1, &part(10, 20)),
        Err(AssemblyError::UnexpectedPart { .. })
    ));
    // Sequence numbers wrap within a record.
    asm.push(65_535, &part(0, 10)).unwrap();
    assert!(asm.push(0, &part(10, 20)).unwrap().last);
    // reset drops the record in progress.
    asm.push(9, &part(0, 10)).unwrap();
    assert_eq!(asm.reset(), Some((prefix, 10)));
    assert_eq!(asm.reset(), None);
    // A part claiming an oversized record is refused.
    let huge = RecordPart {
        prefix: RecordPrefix {
            kind: RecordKind::RAW,
            body_len: u32::MAX,
        },
        offset: 0,
        chunk: &[0; 5],
    };
    assert_eq!(
        asm.push(10, &huge),
        Err(AssemblyError::TooLong { body_len: u32::MAX })
    );
    let mut payload = huge.prefix.encode().to_vec();
    payload.extend(0u32.to_le_bytes());
    payload.push(1);
    assert!(matches!(
        DeviceMessage::decode(device_type::RECORD_PART, &payload),
        Err(DecodeError::TooLong { .. })
    ));
}

#[test]
fn seq_tracker_counts_gaps_and_wraps() {
    let mut t = SeqTracker::new();
    assert_eq!(t.observe(65_534), SeqEvent::InOrder);
    assert_eq!(t.observe(65_535), SeqEvent::InOrder);
    assert_eq!(t.observe(0), SeqEvent::InOrder);
    assert_eq!(t.observe(3), SeqEvent::Missed(2));
    // A duplicate is behind, not 65,535 frames lost.
    assert_eq!(t.observe(3), SeqEvent::Behind(1));
    assert_eq!(t.observe(4), SeqEvent::InOrder);
    // The largest gap counted as loss, and one more.
    assert_eq!(
        t.observe(4u16.wrapping_add(0x8001)),
        SeqEvent::Missed(0x8000)
    );
    t.reset();
    assert_eq!(t.observe(100), SeqEvent::InOrder);
    assert_eq!(
        t.observe(100u16.wrapping_add(0x8002)),
        SeqEvent::Behind(0x7FFF)
    );
    t.reset();
    assert_eq!(t.observe(100), SeqEvent::InOrder);
}

#[test]
fn validation_rejects_bad_arguments() {
    let base = ArmConfig {
        trigger_timeout_ms: 1000,
        max_duration_ms: 1,
        trigger: Trigger::Immediate,
        mode: CaptureMode::Protocol(ProtocolLimits::default()),
    };
    assert_eq!(base.validate(), Ok(()));
    let raw = all_modes()[2];
    let check = |c: ArmConfig, field| assert_eq!(c.validate(), Err(field), "{c:?}");
    // A protocol capture must have a time limit; a raw one ends by itself.
    check(
        ArmConfig {
            max_duration_ms: 0,
            ..base
        },
        ArgField::MAX_DURATION,
    );
    let raw_cs = ArmConfig {
        max_duration_ms: 0,
        trigger: Trigger::CsFalling { cs: ChipSelect(0) },
        mode: raw,
        ..base
    };
    assert_eq!(raw_cs.validate(), Ok(()));
    // Pre-trigger samples need a trigger that is not immediate.
    check(
        ArmConfig {
            trigger: Trigger::Immediate,
            ..raw_cs
        },
        ArgField::PRETRIGGER,
    );
    check(
        ArmConfig {
            trigger_timeout_ms: 0,
            ..base
        },
        ArgField::TRIGGER_TIMEOUT,
    );
    check(
        ArmConfig {
            trigger: Trigger::Pattern(pattern()),
            mode: raw,
            ..base
        },
        ArgField::TRIGGER,
    );
    let mut p = pattern();
    p.within = 2;
    check(
        ArmConfig {
            trigger: Trigger::Pattern(p),
            ..base
        },
        ArgField::PATTERN,
    );
    let CaptureMode::Raw(r) = raw else { panic!() };
    for (bad, field) in [
        (
            RawParams {
                sample_rate_hz: 0,
                ..r
            },
            ArgField::SAMPLE_RATE,
        ),
        (RawParams { samples: 0, ..r }, ArgField::SAMPLES),
        (
            RawParams {
                pretrigger_samples: r.samples + 1,
                ..r
            },
            ArgField::PRETRIGGER,
        ),
        (RawParams { channels: 0, ..r }, ArgField::CHANNELS),
    ] {
        check(
            ArmConfig {
                mode: CaptureMode::Raw(bad),
                ..raw_cs
            },
            field,
        );
    }
    let st = SelfTestConfig {
        clock_hz: 1,
        transactions: 1,
        seed: 0,
        dut: DutSafety::NoDutFitted,
    };
    assert_eq!(st.validate(), Ok(()));
    assert_eq!(
        SelfTestConfig { clock_hz: 0, ..st }.validate(),
        Err(ArgField::CLOCK)
    );
    assert_eq!(
        SelfTestConfig {
            transactions: 0,
            ..st
        }
        .validate(),
        Err(ArgField::TRANSACTIONS)
    );
}

#[test]
fn byte_pattern_matching() {
    let p = pattern(); // 12 3? 56 within 16 bytes
    assert!(p.matches(&[0x12, 0x3F, 0x56]));
    assert!(p.matches(&[0, 0, 0x12, 0x30, 0x56, 9]));
    assert!(!p.matches(&[0x12, 0x40, 0x56]));
    assert!(!p.matches(&[0x12, 0x34]));
    let mut late = vec![0u8; 14];
    late.extend([0x12, 0x34, 0x56]);
    assert!(
        !p.matches(&late),
        "match must end within the first 16 bytes"
    );
    late.remove(0);
    assert!(p.matches(&late));
    assert!(BytePattern::exact(ChipSelect(0), Direction::Out, 4, &[]).is_none());
    assert!(BytePattern::exact(ChipSelect(0), Direction::Out, 9, &[0; 9]).is_none());
}

#[test]
fn raw_sample_times_count_from_the_trigger() {
    let h = RawHeader {
        first_sample: -4,
        sample_rate_hz: 1_000_000,
        channels: 0x1F,
    };
    assert_eq!(h.sample_time_ns(0), -4_000);
    assert_eq!(h.sample_time_ns(4), 0);
    assert_eq!(h.sample_time_ns(5), 1_000);
    let far = RawHeader {
        first_sample: i64::MAX,
        sample_rate_hz: 1,
        channels: 1,
    };
    assert_eq!(
        far.sample_time_ns(u32::MAX),
        (i128::from(i64::MAX) + i128::from(u32::MAX)) * 1_000_000_000
    );
}

#[test]
fn capture_interface_is_distinct_from_cmsis_dap() {
    assert!(usb::is_capture_interface(0xFF, 0x53, 0x01));
    // CMSIS-DAP v2 is vendor class 0xFF with subclass and protocol 0.
    assert!(!usb::is_capture_interface(0xFF, 0x00, 0x00));
    assert!(!usb::CAPTURE_INTERFACE_NAME.contains("CMSIS-DAP"));
}

#[test]
fn device_info_capabilities() {
    let info = DeviceInfo {
        to_seq: 1,
        version: VersionInfo {
            proto_major: PROTOCOL_MAJOR,
            proto_minor: PROTOCOL_MINOR,
            firmware: FirmwareVersion("0.1.0"),
        },
        serial: "0001",
        hardware: "pico2",
        sys_clock_hz: 150_000_000,
        buffer_bytes: 400 * 1024,
        max_message_len: MAX_MESSAGE_LEN as u16,
        capabilities: capability::PROTOCOL_CAPTURE | capability::TRIGGER_PATTERN,
        max_raw_rate_hz: 0,
        pin_map: PinMap::default(),
    };
    assert!(info.has(capability::PROTOCOL_CAPTURE));
    assert!(info.has(capability::PROTOCOL_CAPTURE | capability::TRIGGER_PATTERN));
    assert!(!info.has(capability::TRIGGER_PATTERN | capability::RAW_TIMING));
    let msg = DeviceMessage::Info(info);
    let wire = frame_bytes(1, &msg);
    let mut seen = false;
    decode_all(&wire, |ev| {
        let frame = ev.unwrap();
        let DeviceMessage::Info(back) = DeviceMessage::from_frame(&frame).unwrap() else {
            panic!("not info");
        };
        assert_eq!(back.serial, "0001");
        assert_eq!(back.capabilities, info.capabilities);
        seen = true;
    });
    assert!(seen);
}

#[test]
fn in_place_encoding_matches_encode_frame() {
    let check = |seq: u16, m: &dyn Message| {
        let expect = frame_bytes(seq, m);
        let mut buf = [0u8; MAX_FRAME_LEN];
        let n = encode_frame_in_place(seq, m, &mut buf).unwrap();
        assert_eq!(&buf[..n], &expect[..]);
    };
    for (i, m) in all_host_messages().iter().enumerate() {
        check(i as u16, m);
    }
    let mut i = 0u16;
    with_device_messages(|m| {
        check(i, &m);
        i = i.wrapping_add(1);
    });
    // Worst-case COBS overhead: a full payload with no zero bytes.
    let body = vec![0xA5u8; MAX_RECORD_BODY_IN_MESSAGE - TransactionHeader::LEN];
    let full = DeviceMessage::Record(RecordRef::Transaction {
        header: TransactionHeader {
            timestamp_ns: u64::MAX,
            clock_hz: u32::MAX,
            cs: ChipSelect(1),
            flags: 0xFF,
            out_len: 0,
            in_len: 0,
        },
        out: &body,
        inp: &[],
    });
    check(0xFFFF, &full);
    // And random payloads.
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    for _ in 0..200 {
        let n = rng.below(MAX_PAYLOAD_LEN + 1);
        let payload = rng.bytes(n);
        let mut a = [0u8; MAX_FRAME_LEN];
        let mut b = [0u8; MAX_FRAME_LEN];
        let unknown = DeviceMessage::Unknown {
            msg_type: 0xEE,
            payload: &payload,
        };
        let na = encode_frame(1, &unknown, &mut a).unwrap();
        let nb = encode_frame_in_place(1, &unknown, &mut b).unwrap();
        assert_eq!(&a[..na], &b[..nb]);
    }
}

#[test]
fn cobs_in_place_matches_cobs_encode() {
    let mut rng = Rng(77);
    for len in [0usize, 1, 253, 254, 255, 508, 509, 2048] {
        for zeros in [false, true] {
            let input: Vec<u8> = (0..len)
                .map(|_| {
                    let b = rng.next() as u8;
                    if zeros || b != 0 { b } else { 1 }
                })
                .collect();
            let mut expect = vec![0u8; cobs::max_encoded_len(len)];
            let n = cobs::encode(&input, &mut expect).unwrap();
            let off = cobs::in_place_offset(len);
            let mut buf = vec![0u8; off + len];
            buf[off..].copy_from_slice(&input);
            assert_eq!(cobs::encode_in_place(&mut buf, off, len), Ok(n));
            assert_eq!(&buf[..n], &expect[..n]);
            if off > 0 && len > 0 {
                let mut short = vec![0u8; off - 1 + len];
                assert!(cobs::encode_in_place(&mut short, off - 1, len).is_err());
            }
        }
    }
}

#[test]
fn send_record_frames_matches_send_record() {
    let samples: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
    let records = [
        RecordRef::Raw {
            header: RawHeader {
                first_sample: -100,
                sample_rate_hz: 1_000_000,
                channels: 0x1F,
            },
            samples: &samples,
        },
        RecordRef::Raw {
            header: RawHeader {
                first_sample: 0,
                sample_rate_hz: 1,
                channels: 1,
            },
            samples: &samples[..MAX_RECORD_BODY_IN_MESSAGE - RawHeader::LEN],
        },
        RecordRef::Power(PowerRecord {
            timestamp_ns: 9,
            current_ua: 1,
            bus_mv: 2,
            flags: power_flags::DEVICE_CLOCK,
        }),
    ];
    for record in records {
        let mut expect = Vec::new();
        let mut seq = 65_534u16;
        send_record(&record, |m| -> Result<(), EncodeError> {
            expect.extend(frame_bytes(seq, m));
            seq = seq.wrapping_add(1);
            Ok(())
        })
        .unwrap();
        let mut got = Vec::new();
        let mut seq2 = 65_534u16;
        let mut buf = [0u8; MAX_FRAME_LEN];
        send_record_frames(
            &record,
            &mut seq2,
            &mut buf,
            |f| -> Result<(), EncodeError> {
                got.extend_from_slice(f);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(got, expect);
        assert_eq!(seq2, seq);
        // RecordFrames produces the same frames one call at a time.
        let mut stepped = Vec::new();
        let mut seq3 = 65_534u16;
        let mut frames = RecordFrames::new(&record).unwrap();
        while let Some(n) = frames.next_frame(&mut seq3, &mut buf).unwrap() {
            stepped.extend_from_slice(&buf[..n]);
        }
        assert_eq!(stepped, expect);
        assert_eq!(seq3, seq);
        // Once done, it stays done and leaves `seq` alone.
        assert_eq!(frames.next_frame(&mut seq3, &mut buf), Ok(None));
        assert_eq!(seq3, seq);
    }
    // Records over the limit are refused by both.
    let big = vec![0u8; MAX_RECORD_BODY];
    let too_big = RecordRef::Raw {
        header: RawHeader {
            first_sample: 0,
            sample_rate_hz: 1,
            channels: 1,
        },
        samples: &big,
    };
    assert!(send_record(&too_big, |_| -> Result<(), EncodeError> { Ok(()) }).is_err());
    let mut seq = 0;
    let mut buf = [0u8; MAX_FRAME_LEN];
    assert!(
        send_record_frames(
            &too_big,
            &mut seq,
            &mut buf,
            |_| -> Result<(), EncodeError> { Ok(()) }
        )
        .is_err()
    );
    assert!(RecordFrames::new(&too_big).is_err());
}
