//! The USB backend against the mock firmware: framing, the open sequence,
//! `seq` gaps and other damage, timeouts, and the self-test.

use std::time::Duration;

use sp1der_core::device::{
    CaptureEnd, CaptureRequest, CaptureState, Device, DeviceError, Progress, StopReason,
    Transport as Link, Trigger,
};
use sp1der_core::model::{OverflowRecord, Record};
use sp1der_proto::{
    self as proto, DutSafety, FinishReason, HostMessage, Refusal, SelfTestConfig, encode_frame,
    host_type,
};

use super::backend::{
    INFO_ATTEMPTS, LIVENESS_IDLE, REPLY_TIMEOUT, SelfTestError, UsbDevice, refusal_name,
};
use super::mock::{self, Config, MockFirmware, SelfTestFaults, Step};
use super::transport::Transport as _;
use crate::selftest::Comparator;

const FIRST_SEQ: u16 = 0x1200;

fn open(cfg: Config) -> UsbDevice<MockFirmware> {
    UsbDevice::open_with_seq(MockFirmware::new(cfg), FIRST_SEQ).unwrap()
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Wait in 1 s slices until finished, as the CLI does; bounded.
fn run_to_end(dev: &mut UsbDevice<MockFirmware>) -> (Progress, Vec<Record>) {
    let mut records = Vec::new();
    for _ in 0..200 {
        let p = dev.wait(secs(1)).unwrap();
        records.extend(dev.take_records(usize::MAX));
        if p.is_finished() {
            return (p, records);
        }
    }
    panic!("never finished");
}

fn capture(cfg: Config, trigger: Trigger) -> (UsbDevice<MockFirmware>, Progress, Vec<Record>) {
    let mut dev = open(cfg);
    dev.arm(&CaptureRequest::new(trigger, secs(5))).unwrap();
    let (p, records) = run_to_end(&mut dev);
    (dev, p, records)
}

fn txs(records: &[Record]) -> Vec<(u64, Vec<u8>)> {
    records
        .iter()
        .filter_map(|r| match r {
            Record::Transaction(t) => Some((t.timestamp_ns, t.out.clone())),
            _ => None,
        })
        .collect()
}

fn stream(steps: impl IntoIterator<Item = Vec<Step>>) -> Vec<Step> {
    steps.into_iter().flatten().collect()
}

#[test]
fn open_reads_and_caches_info() {
    let dev = open(Config::default());
    let info = dev.info();
    assert_eq!(info.name, "SP1der analyzer (pico2)");
    assert_eq!(info.transport, Link::Usb);
    assert_eq!(info.firmware.as_deref(), Some("0.0.0"));
    assert_eq!(info.serial.as_deref(), Some("E661A4D41F2B3C2D"));
    assert_eq!(info.pin_map.len(), 4);
    assert!(info.detail.unwrap().contains("system clock 150MHz"));
    let fw = dev.transport();
    // Lone delimiter first, then GetInfo with the first seq, then
    // GetStatus; the device was idle, so no Abort.
    assert_eq!(fw.received[0].0, FIRST_SEQ);
    assert!(matches!(fw.received[0].1, HostMessage::GetInfo(_)));
    assert_eq!(fw.received[1].1, HostMessage::GetStatus);
    assert_eq!(fw.count(host_type::ABORT), 0);
    // info() never touches the transport.
    let n = dev.transport().received.len();
    let _ = dev.info();
    assert_eq!(dev.transport().received.len(), n);
}

#[test]
fn frames_split_into_single_bytes_still_decode() {
    let mut cfg = Config {
        chunk: 1,
        ..Config::default()
    };
    let big = vec![0xA5u8; 5000];
    cfg.capture = stream([
        vec![mock::triggered(6_000_000_000)],
        mock::tx(0, &[1, 2, 3], &[4]),
        mock::tx(10, &big, &[]),
        mock::end(FinishReason::LIMIT, 2),
    ]);
    let (_, p, records) = capture(cfg, Trigger::Immediate);
    assert_eq!(
        p.state,
        CaptureState::Finished(CaptureEnd::Complete(StopReason::MaxTransactions))
    );
    assert_eq!(txs(&records), vec![(0, vec![1, 2, 3]), (10, big)]);
    assert_eq!(p.overflows, 0);
}

#[test]
fn open_skips_garbage_and_stale_replies() {
    // Garbage, a torn frame, and a stale Ack that happens to quote the
    // same seq: all dropped until the DeviceInfo that matches.
    let mut stale = vec![0x13, 0x37, 0x42];
    let mut wire = [0u8; proto::MAX_FRAME_LEN];
    let msg = proto::DeviceMessage::Ack { to_seq: FIRST_SEQ };
    let n = encode_frame(7, &msg, &mut wire).unwrap();
    stale.extend_from_slice(&wire[3..n]);
    stale.extend_from_slice(&wire[..n]);
    let cfg = Config {
        stale,
        ..Config::default()
    };
    let dev = open(cfg);
    assert_eq!(dev.info().name, "SP1der analyzer (pico2)");
}

#[test]
fn open_stops_a_capture_left_running() {
    let mut cfg = Config {
        start_busy: true,
        ..Config::default()
    };
    // The earlier session's stream is still flowing.
    let mut stale = Vec::new();
    for s in mock::tx(0, &[9; 40], &[]) {
        if let Step::Msg(t, p) = s {
            let mut wire = vec![0u8; proto::MAX_FRAME_LEN];
            let h = proto::FrameHeader {
                major: proto::PROTOCOL_MAJOR,
                msg_type: t,
                seq: 3,
            };
            let n = proto::encode_raw_frame(h, &p, &mut wire).unwrap();
            stale.extend_from_slice(&wire[..n]);
        }
    }
    cfg.stale = stale;
    let mut dev = open(cfg);
    assert_eq!(dev.transport().count(host_type::ABORT), 1);
    // The device is idle now and can be armed.
    dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(1)))
        .unwrap();
}

#[test]
fn a_lost_get_info_is_retried_with_a_new_seq() {
    let cfg = Config {
        ignore: vec![(host_type::GET_INFO, 1)],
        ..Config::default()
    };
    let dev = open(cfg);
    let fw = dev.transport();
    let seqs: Vec<u16> = fw
        .received
        .iter()
        .filter(|(_, m)| matches!(m, HostMessage::GetInfo(_)))
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(seqs, vec![FIRST_SEQ, FIRST_SEQ + 1]);
    assert!(fw.now() >= REPLY_TIMEOUT);
}

#[test]
fn a_silent_device_fails_to_open_in_bounded_time() {
    let cfg = Config {
        ignore: vec![(host_type::GET_INFO, 100)],
        ..Config::default()
    };
    let fw = MockFirmware::new(cfg);
    let err = UsbDevice::open_with_seq(fw, FIRST_SEQ).unwrap_err();
    assert!(err.contains("did not answer GetInfo"), "{err}");
    assert!(err.contains(&format!("{INFO_ATTEMPTS} attempts")), "{err}");
}

#[test]
fn a_device_that_never_stops_fails_to_open() {
    let cfg = Config {
        start_busy: true,
        ignore: vec![(host_type::ABORT, 1)],
        ..Config::default()
    };
    let err = UsbDevice::open_with_seq(MockFirmware::new(cfg), FIRST_SEQ).unwrap_err();
    assert!(err.contains("did not answer Abort"), "{err}");
}

#[test]
fn another_major_version_is_reported_with_both_versions() {
    let cfg = Config {
        major: 2,
        ..Config::default()
    };
    let err = UsbDevice::open_with_seq(MockFirmware::new(cfg), FIRST_SEQ).unwrap_err();
    assert!(
        err.contains("firmware \"0.0.0\" speaks protocol 2.0; this sp1der speaks 1.x"),
        "{err}"
    );
}

#[test]
fn a_capture_round_trips() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![Step::Delay(secs(2)), mock::triggered(7_500_000_000)],
        mock::tx(0, &[0xA0, 0x00], &[0x04, 0x02]),
        mock::record(&proto::RecordRef::Edge(proto::EdgeRecord {
            timestamp_ns: 5,
            signal: proto::Signal::CS,
            edge: proto::Edge::Rising,
        })),
        mock::tx(800, &[0x20], &[]),
        mock::end(FinishReason::LIMIT, 2),
    ]);
    let mut dev = open(cfg);
    let mut req = CaptureRequest::new(Trigger::CsFall(None), secs(30));
    req.limits.max_transactions = 2;
    let armed = dev.arm(&req).unwrap();
    assert!(armed.operator_action.required);
    let p = dev.wait(secs(1)).unwrap();
    assert_eq!(p.state, CaptureState::WaitingForTrigger);
    assert!(dev.capture_header().is_none());
    let (p, records) = run_to_end(&mut dev);
    assert_eq!(
        p.state,
        CaptureState::Finished(CaptureEnd::Complete(StopReason::MaxTransactions))
    );
    assert_eq!(p.transactions, 2);
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[1],
        Record::Edge(proto::EdgeRecord {
            timestamp_ns: 5,
            signal: proto::Signal::CS,
            edge: proto::Edge::Rising,
        })
    );
    assert!(p.triggered_after.unwrap() >= Duration::from_millis(1_500));
    let h = dev.capture_header().unwrap();
    assert!(h.start_time_unix_ns.is_some());
    assert_eq!(h.firmware.as_deref(), Some("0.0.0"));
    assert_eq!(h.pin_map.unwrap().len(), 4);
    // Sent as a CS falling trigger on any chip select, with the limits.
    let arm = dev
        .transport()
        .received
        .iter()
        .find_map(|(_, m)| match m {
            HostMessage::Arm(a) => Some(*a),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        arm.trigger,
        proto::Trigger::CsFalling {
            cs: proto::ChipSelect::NONE
        }
    );
    assert_eq!(arm.trigger_timeout_ms, 30_000);
    // Finished stays finished.
    assert_eq!(dev.wait(secs(100)).unwrap().state, p.state);
}

#[test]
fn a_seq_gap_becomes_an_overflow_record_at_that_point() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![mock::triggered(1)],
        mock::tx(100, &[1], &[]),
        vec![Step::Lose(2)],
        mock::tx(300, &[3], &[]),
        mock::end(FinishReason::LIMIT, 2),
    ]);
    let (dev, p, records) = capture(cfg, Trigger::Immediate);
    assert_eq!(
        records[1],
        Record::Overflow(OverflowRecord {
            timestamp_ns: 100,
            lost: 0
        })
    );
    assert_eq!(txs(&records).len(), 2);
    // Finished counts 2 transactions and both arrived: the lost frames
    // held no transactions, so the loss is no longer of unknown size.
    assert_eq!(
        (p.overflows, p.overflows_unknown_count, p.lost_transactions),
        (1, 0, 0)
    );
    assert!(dev.damage_notes()[1].contains("0 transactions did not arrive"));
    // The capture still completed; the overflow says data was lost.
    assert!(p.state == CaptureState::Finished(CaptureEnd::Complete(StopReason::MaxTransactions)));
    assert!(dev.damage_notes()[0].contains("2 frames lost"));
}

#[test]
fn lost_transactions_are_counted_from_finished() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![mock::triggered(1)],
        mock::tx(100, &[1], &[]),
        // Two transactions lost on the way.
        vec![Step::Lose(2)],
        mock::tx(400, &[4], &[]),
        mock::end(FinishReason::LIMIT, 4),
    ]);
    let (dev, p, records) = capture(cfg, Trigger::Immediate);
    assert_eq!(p.overflows, 2);
    assert_eq!(p.lost_transactions, 2);
    // One loss: the unknown-count record at the gap is settled by the
    // count from Finished, so the summary does not read "2 plus more".
    assert_eq!(p.overflows_unknown_count, 0);
    assert!(
        dev.damage_notes().iter().any(|n| n.contains(
            "2 transactions did not arrive, including those at the earlier damage points"
        )),
        "{:?}",
        dev.damage_notes()
    );
    assert!(
        p.line().contains("OVERFLOW records=2 lost=2"),
        "{}",
        p.line()
    );
    assert!(!p.line().contains("unknown"), "{}", p.line());
    assert_eq!(
        records.last(),
        Some(&Record::Overflow(OverflowRecord {
            timestamp_ns: 400,
            lost: 2
        }))
    );
}

#[test]
fn corrupt_frames_and_broken_parts_are_damage() {
    let big = vec![7u8; 4000];
    let mut parts = mock::tx(50, &big, &[]);
    assert!(parts.len() >= 2);
    // Keep only the first part: the record is interrupted.
    parts.truncate(1);
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![mock::triggered(1)],
        mock::tx(10, &[1], &[]),
        vec![Step::CorruptNext],
        mock::tx(20, &[2], &[]),
        mock::tx(30, &[3], &[]),
        parts,
        mock::tx(60, &[6], &[]),
        mock::end(FinishReason::LIMIT, 5),
    ]);
    let (_, p, records) = capture(cfg, Trigger::Immediate);
    let got: Vec<u64> = txs(&records).into_iter().map(|(t, _)| t).collect();
    assert_eq!(got, vec![10, 30, 60]);
    // CRC failure, interrupted record, then the 2 missing from Finished.
    assert!(matches!(
        records[1],
        Record::Overflow(OverflowRecord { lost: 0, .. })
    ));
    assert!(matches!(
        records[3],
        Record::Overflow(OverflowRecord { lost: 0, .. })
    ));
    assert_eq!(p.lost_transactions, 2);
    assert_eq!(p.overflows, 3);
}

#[test]
fn damage_before_a_lost_trigger_is_reported_once_records_arrive() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![Step::CorruptNext, mock::triggered(1)],
        mock::tx(10, &[1], &[]),
        mock::end(FinishReason::LIMIT, 1),
    ]);
    let (dev, p, records) = capture(cfg, Trigger::CsFall(None));
    assert!(matches!(records[0], Record::Overflow(_)));
    assert_eq!(txs(&records).len(), 1);
    assert_eq!(p.overflows, 1);
    // Triggered was lost, so the start time is unknown, but a file header
    // still exists.
    assert_eq!(dev.capture_header().unwrap().start_time_unix_ns, None);
}

#[test]
fn trigger_timeout_from_the_device() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![Step::Delay(secs(5))],
        mock::end(FinishReason::TRIGGER_TIMEOUT, 0),
    ]);
    let (dev, p, records) = capture(cfg, Trigger::CsFall(None));
    assert_eq!(p.state, CaptureState::Finished(CaptureEnd::TriggerTimeout));
    assert!(records.is_empty());
    assert!(dev.capture_header().is_none());
    // Liveness polls ran while the bus was quiet.
    assert!(dev.transport().count(host_type::GET_STATUS) >= 2);
}

#[test]
fn a_lost_finished_is_noticed_by_the_status_poll() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![mock::triggered(1)],
        mock::tx(10, &[1], &[]),
        vec![Step::Lose(1), Step::GoIdle],
    ]);
    let (dev, p, records) = capture(cfg, Trigger::Immediate);
    let CaptureState::Finished(CaptureEnd::Truncated { detail }) = p.state else {
        panic!("{:?}", p.state);
    };
    assert!(
        detail.contains("Finished message never arrived"),
        "{detail}"
    );
    assert_eq!(txs(&records).len(), 1);
    assert!(dev.transport().now() < LIVENESS_IDLE * 3);
}

#[test]
fn a_device_that_stops_answering_truncates_the_capture() {
    let mut cfg = Config::default();
    cfg.capture = stream([vec![mock::triggered(1)], mock::tx(10, &[1], &[])]);
    cfg.dead_after = Some(secs(1));
    let (dev, p, records) = capture(cfg, Trigger::Immediate);
    let CaptureState::Finished(CaptureEnd::Truncated { detail }) = p.state else {
        panic!("{:?}", p.state);
    };
    assert!(detail.contains("stopped answering"), "{detail}");
    assert_eq!(txs(&records).len(), 1);
    assert!(dev.transport().now() < secs(30));
}

#[test]
fn abort_and_its_timeout() {
    let mut dev = open(Config::default());
    dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(60)))
        .unwrap();
    assert_eq!(
        dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(1))),
        Err(DeviceError::Busy)
    );
    let p = dev.abort(secs(5)).unwrap();
    assert_eq!(p.state, CaptureState::Finished(CaptureEnd::Aborted));

    let cfg = Config {
        ignore: vec![(host_type::ABORT, 5)],
        ..Config::default()
    };
    let mut dev = open(cfg);
    dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(60)))
        .unwrap();
    let before = dev.transport().now();
    let err = dev.abort(secs(5)).unwrap_err();
    assert!(matches!(err, DeviceError::Timeout(_)), "{err}");
    assert!(dev.transport().now() - before <= secs(5));
}

#[test]
fn a_lost_arm_reply_is_checked_with_get_status() {
    let mut cfg = Config {
        lose_armed: true,
        ..Config::default()
    };
    cfg.capture = stream([
        vec![mock::triggered(1)],
        mock::tx(10, &[1], &[]),
        vec![Step::Delay(secs(3))],
        mock::end(FinishReason::LIMIT, 1),
    ]);
    let mut dev = open(cfg);
    dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(5)))
        .unwrap();
    // The device was busy, so the host took the Arm as received.
    assert_eq!(dev.transport().count(host_type::ARM), 1);
    let (p, records) = run_to_end(&mut dev);
    assert!(p.is_finished());
    assert_eq!(txs(&records).len(), 1);
}

#[test]
fn device_refusals_map_to_errors() {
    let cfg = Config {
        capabilities: proto::capability::PROTOCOL_CAPTURE,
        ..Config::default()
    };
    let mut dev = open(cfg);
    let err = dev
        .arm(&CaptureRequest::new(Trigger::CsFall(None), secs(1)))
        .unwrap_err();
    assert!(matches!(err, DeviceError::Unsupported(_)), "{err}");
    let err = dev
        .self_test(SelfTestConfig {
            clock_hz: 1_000_000,
            transactions: 1,
            seed: 1,
            dut: DutSafety::NoDutFitted,
        })
        .unwrap_err();
    assert!(err.to_string().contains("no self-test"), "{err}");
}

fn self_test(cfg: Config, seed: u32, n: u32) -> (Progress, crate::selftest::Comparison) {
    let mut dev = open(cfg);
    dev.self_test(SelfTestConfig {
        clock_hz: 16_000_000,
        transactions: n,
        seed,
        dut: DutSafety::NoDutFitted,
    })
    .unwrap();
    let mut cmp = Comparator::new(seed, n, 5);
    let (p, records) = run_to_end(&mut dev);
    for r in &records {
        cmp.push(r);
    }
    assert_eq!(
        dev.capture_header().unwrap().nominal_clock_hz,
        Some(16_000_000)
    );
    (p, cmp.finish())
}

#[test]
fn self_test_passes_bit_for_bit() {
    let (p, c) = self_test(Config::default(), 42, 300);
    assert_eq!(
        p.state,
        CaptureState::Finished(CaptureEnd::Complete(StopReason::EndOfSource))
    );
    assert!(c.is_exact(), "{c:?}");
    assert_eq!(c.matched, 300);
}

#[test]
fn self_test_finds_a_flipped_bit() {
    let cfg = Config {
        self_test: SelfTestFaults {
            flip_bit_in: Some(17),
            ..SelfTestFaults::default()
        },
        ..Config::default()
    };
    let (_, c) = self_test(cfg, 42, 100);
    assert_eq!((c.matched, c.mismatched), (99, 1));
    assert_eq!(c.first[0].index, 17);
}

#[test]
fn self_test_reports_a_lost_transaction() {
    let cfg = Config {
        self_test: SelfTestFaults {
            lose: Some(30),
            ..SelfTestFaults::default()
        },
        ..Config::default()
    };
    let (p, c) = self_test(cfg, 42, 100);
    assert!(!c.is_exact());
    assert_eq!(c.matched, 30);
    assert!(c.overflows >= 1);
    assert!(p.lost_transactions >= 1);
}

#[test]
fn self_test_refusals_are_verbatim() {
    for (reason, detail, name, text) in [
        (
            Refusal::CLOCK_ACTIVITY,
            12,
            "ClockActivity",
            "12 clock edges",
        ),
        (
            Refusal::DUT_RESET_UNAVAILABLE,
            0,
            "DutResetUnavailable",
            "cannot hold",
        ),
        (Refusal::DUT_NOT_IN_RESET, 3300, "DutNotInReset", "3300 mV"),
        (Refusal(9), 1, "reason 9", "detail 1"),
    ] {
        let cfg = Config {
            self_test: SelfTestFaults {
                refuse: Some((reason, detail)),
                ..SelfTestFaults::default()
            },
            ..Config::default()
        };
        let mut dev = open(cfg);
        let err = dev
            .self_test(SelfTestConfig {
                clock_hz: 1_000_000,
                transactions: 10,
                seed: 1,
                dut: DutSafety::HoldDutInReset,
            })
            .unwrap_err();
        assert_eq!(err, SelfTestError::Refused { reason, detail });
        assert_eq!(refusal_name(reason), name);
        let s = err.to_string();
        assert!(s.contains(name) && s.contains(text), "{s}");
        // Nothing is armed after a refusal.
        assert_eq!(dev.wait(secs(1)), Err(DeviceError::NotArmed));
    }
}

#[test]
fn an_unfinished_capture_keeps_unknown_counts() {
    let mut cfg = Config::default();
    cfg.capture = stream([
        vec![mock::triggered(1)],
        mock::tx(10, &[1], &[]),
        vec![Step::Lose(1)],
        mock::tx(20, &[2], &[]),
    ]);
    let mut dev = open(cfg);
    dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(5)))
        .unwrap();
    let p = dev.wait(Duration::from_millis(10)).unwrap();
    assert_eq!(p.state, CaptureState::Capturing);
    assert_eq!((p.overflows, p.overflows_unknown_count), (1, 1));
}

#[test]
fn sequence_numbers_wrap() {
    let mut steps = vec![mock::triggered(1)];
    for i in 0..40u64 {
        steps.extend(mock::tx(i * 10, &[i as u8], &[]));
    }
    steps.extend(mock::end(FinishReason::LIMIT, 40));
    let cfg = Config {
        first_seq: 0xFFF0,
        capture: steps,
        ..Config::default()
    };
    let mut dev = UsbDevice::open_with_seq(MockFirmware::new(cfg), 0xFFFE).unwrap();
    for _ in 0..3 {
        dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(5)))
            .unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert_eq!(txs(&records).len(), 40);
        assert_eq!(p.overflows, 0, "{:?}", dev.damage_notes());
    }
    // The host's seq wrapped too, and every reply still matched.
    assert!(dev.transport().received.iter().any(|(s, _)| *s < 0x10));
}

#[test]
fn a_zero_wait_never_blocks_on_a_status_poll() {
    let mut cfg = Config::default();
    cfg.capture = vec![mock::triggered(1)];
    let mut dev = open(cfg);
    dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(60)))
        .unwrap();
    dev.wait(secs(1)).unwrap();
    // Quiet for longer than the liveness interval, then polls only.
    let polls = dev.transport().count(host_type::GET_STATUS);
    dev.transport_mut().advance(LIVENESS_IDLE * 2);
    for _ in 0..10 {
        dev.wait(Duration::ZERO).unwrap();
    }
    assert_eq!(dev.transport().count(host_type::GET_STATUS), polls);
}

#[test]
fn a_write_timeout_resyncs_the_next_frame() {
    // Writes 0-2 are the open sequence; write 3 (the GetStatus before an
    // arm) times out half sent.
    let cfg = Config {
        write_timeout_at: Some(3),
        ..Config::default()
    };
    let mut dev = open(cfg);
    let err = dev
        .arm(&CaptureRequest::new(Trigger::CsFall(None), secs(5)))
        .unwrap_err();
    assert!(matches!(err, DeviceError::Timeout(_)), "{err}");
    dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(5)))
        .unwrap();
    // The GetStatus after the timeout did not merge with the torn frame.
    assert_eq!(dev.transport().count(host_type::GET_STATUS), 2);
}

#[test]
fn hz_text_never_prints_an_empty_fraction() {
    use super::backend::hz_text;
    assert_eq!(hz_text(27_000_000), "27MHz");
    assert_eq!(hz_text(27_000_100), "27MHz");
    assert_eq!(hz_text(1_500_000), "1.5MHz");
    assert_eq!(hz_text(1_234), "1.234kHz");
    assert_eq!(hz_text(999), "999Hz");
}

#[test]
fn take_records_never_reads_the_transport() {
    let mut cfg = Config::default();
    cfg.capture = stream([vec![mock::triggered(1)], mock::tx(10, &[1], &[])]);
    let mut dev = open(cfg);
    dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(5)))
        .unwrap();
    let now = dev.transport().now();
    let _ = dev.take_records(10);
    let _ = dev.capture_header();
    assert_eq!(dev.transport().now(), now);
}
