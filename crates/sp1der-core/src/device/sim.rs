//! A simulated SP1der device.
//!
//! [`SimDevice`] implements [`Device`] by playing back either synthetic
//! traffic ([`crate::synth::Traffic`]) or the records of an existing
//! capture. It runs on a **virtual clock**: [`Device::wait`] advances
//! simulated time by up to its timeout and returns at once, so tests are
//! fast and fully deterministic, and nothing here reads the system clock
//! (this crate stays OS-free).
//!
//! Source timestamps are placed on the virtual clock at
//! [`SimConfig::operator_delay`] after arming, standing in for the time a
//! human takes to power on the console. Records that arrive before the
//! trigger fires are discarded, like pre-trigger traffic on real hardware.
//! Captured timestamps count from the trigger; with an immediate trigger
//! and no delay they equal the source's, so a replay is record-for-record
//! identical.
//!
//! [`SimFaults`] injects the failures the real board can have: a trigger
//! that never fires, an overflow, and a stream that breaks off.

use std::collections::VecDeque;
use std::vec;

use core::time::Duration;

use super::{
    Armed, CaptureEnd, CaptureMode, CaptureRequest, CaptureState, Device, DeviceError, DeviceInfo,
    OperatorAction, Progress, StopReason, Transport, Trigger, TriggerKind, validate_request,
};
use crate::decode::format_cs;
use crate::model::{OverflowRecord, Record};
use crate::sp1cap::{Capture, Header};
use crate::synth::{Traffic, TrafficConfig};
use crate::text;

/// What the simulator plays back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimSource {
    /// Synthetic traffic, generated afresh on every arm.
    Synthetic(TrafficConfig),
    /// The records of an existing capture.
    Replay {
        /// The capture's header.
        header: Header,
        /// The records that could be read.
        records: Vec<Record>,
        /// Set when reading the capture stopped on an error: the replay
        /// then ends as a broken stream ([`CaptureEnd::Truncated`]) with
        /// this detail.
        error: Option<String>,
    },
}

impl SimSource {
    /// Replay a fully read capture.
    pub fn replay(capture: Capture) -> Self {
        SimSource::Replay {
            header: capture.header,
            records: capture.records,
            error: None,
        }
    }
}

/// Failures to inject. All default to off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimFaults {
    /// The trigger never fires, so every capture ends in
    /// [`CaptureEnd::TriggerTimeout`].
    pub no_trigger: bool,
    /// After this many captured transactions, drop
    /// [`SimFaults::overflow_lost`] transactions and report them in an
    /// overflow record.
    pub overflow_at: Option<u64>,
    /// Transactions dropped by the injected overflow. 0 drops one and
    /// reports the count as unknown.
    pub overflow_lost: u64,
    /// After this many captured records, the stream breaks off
    /// ([`CaptureEnd::Truncated`]).
    pub truncate_after: Option<u64>,
}

/// Simulator settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimConfig {
    /// What to play back.
    pub source: SimSource,
    /// Virtual time from arming until the source's first timestamp.
    pub operator_delay: Duration,
    /// Failures to inject.
    pub faults: SimFaults,
}

impl SimConfig {
    /// Synthetic traffic with no delay and no faults.
    pub fn synthetic(traffic: TrafficConfig) -> Self {
        SimConfig {
            source: SimSource::Synthetic(traffic),
            operator_delay: Duration::ZERO,
            faults: SimFaults::default(),
        }
    }
}

/// Maximum length of the `source` header string the simulator writes.
const SOURCE_MAX_CHARS: usize = 200;

/// The simulated device. See the module docs.
#[derive(Debug)]
pub struct SimDevice {
    cfg: SimConfig,
    run: Option<Run>,
}

impl SimDevice {
    /// Create a simulator.
    pub fn new(cfg: SimConfig) -> Self {
        SimDevice { cfg, run: None }
    }

    fn source_header(&self) -> Header {
        match &self.cfg.source {
            SimSource::Synthetic(t) => Traffic::new(t.clone()).header(),
            SimSource::Replay { header, .. } => header.clone(),
        }
    }

    fn detail(&self) -> String {
        let mut s = match &self.cfg.source {
            SimSource::Synthetic(t) => {
                let devices: Vec<String> = t.devices.iter().map(|&c| format_cs(c)).collect();
                format!(
                    "synthetic traffic seed={} tx={} {} {} gap={}-{}",
                    t.seed,
                    t.transactions,
                    devices.join(","),
                    text::hz(t.clock_hz),
                    super::duration_text(Duration::from_nanos(t.gap_ns.0)),
                    super::duration_text(Duration::from_nanos(t.gap_ns.1)),
                )
            }
            SimSource::Replay {
                header,
                records,
                error,
            } => format!(
                "replay of {:?}, {} records{}",
                text::bounded(header.source.as_deref().unwrap_or("-"), 48),
                records.len(),
                if error.is_some() { " (truncated)" } else { "" }
            ),
        };
        if !self.cfg.operator_delay.is_zero() {
            s.push_str(&format!(
                " delay={}",
                super::duration_text(self.cfg.operator_delay)
            ));
        }
        let f = &self.cfg.faults;
        if f.no_trigger {
            s.push_str(" fault=no-trigger");
        }
        if let Some(n) = f.overflow_at {
            s.push_str(&format!(" fault=overflow@{n}"));
        }
        if let Some(n) = f.truncate_after {
            s.push_str(&format!(" fault=truncate@{n}"));
        }
        s
    }
}

#[derive(Debug)]
enum SourceIter {
    Synthetic(Traffic),
    Replay(vec::IntoIter<Record>),
}

impl Iterator for SourceIter {
    type Item = Record;
    fn next(&mut self) -> Option<Record> {
        match self {
            SourceIter::Synthetic(t) => t.next(),
            SourceIter::Replay(r) => r.next(),
        }
    }
}

/// One armed capture.
#[derive(Debug)]
struct Run {
    req: CaptureRequest,
    faults: SimFaults,
    source: SourceIter,
    source_error: Option<String>,
    source_header: Header,
    delay_ns: u64,
    /// Next source record and its arrival time on the virtual clock.
    peeked: Option<(u64, Record)>,
    last_arrival_ns: u64,
    now_ns: u64,
    state: CaptureState,
    trigger_at_ns: Option<u64>,
    buffer: VecDeque<Record>,
    records_captured: u64,
    transactions: u64,
    overflows: u64,
    lost_transactions: u64,
    overflows_unknown_count: u64,
    overflow_injected: bool,
}

fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

impl Run {
    fn peek_arrival(&mut self) -> Option<u64> {
        if self.peeked.is_none() {
            let record = self.source.next()?;
            let arrival = match record.timestamp_ns() {
                Some(ts) => self.delay_ns.saturating_add(ts),
                None => self.last_arrival_ns,
            };
            // Keep the virtual clock monotonic even if a replayed file's
            // timestamps go backwards.
            let arrival = arrival.max(self.last_arrival_ns);
            self.last_arrival_ns = arrival;
            self.peeked = Some((arrival, record));
        }
        self.peeked.as_ref().map(|(a, _)| *a)
    }

    fn take(&mut self) -> Option<(u64, Record)> {
        self.peek_arrival()?;
        let taken = self.peeked.take();
        if let Some((a, _)) = &taken {
            self.now_ns = self.now_ns.max(*a);
        }
        taken
    }

    fn finish(&mut self, end: CaptureEnd) {
        self.state = CaptureState::Finished(end);
    }

    fn rebase(&self, arrival: u64) -> u64 {
        arrival.saturating_sub(self.trigger_at_ns.unwrap_or(0))
    }

    fn push(&mut self, record: Record) {
        match &record {
            Record::Transaction(_) => self.transactions += 1,
            Record::Overflow(o) => {
                self.overflows += 1;
                if o.lost == 0 {
                    self.overflows_unknown_count += 1;
                } else {
                    self.lost_transactions += u64::from(o.lost);
                }
            }
            Record::Unknown { .. } => {}
        }
        self.records_captured += 1;
        self.buffer.push_back(record);
    }

    fn capture(&mut self, arrival: u64, mut record: Record) {
        let ts = self.rebase(arrival);
        let is_tx = matches!(record, Record::Transaction(_));
        if is_tx
            && !self.overflow_injected
            && self
                .faults
                .overflow_at
                .is_some_and(|n| self.transactions >= n)
        {
            self.overflow_injected = true;
            let want = self.faults.overflow_lost.max(1);
            let mut dropped = 1;
            while dropped < want {
                match self.take() {
                    Some((_, Record::Transaction(_))) => dropped += 1,
                    Some(_) => {}
                    None => break,
                }
            }
            let lost = if self.faults.overflow_lost == 0 {
                0
            } else {
                u32::try_from(dropped).unwrap_or(u32::MAX)
            };
            self.push(Record::Overflow(OverflowRecord {
                timestamp_ns: ts,
                lost,
            }));
            return;
        }
        match &mut record {
            Record::Transaction(t) => t.timestamp_ns = ts,
            Record::Overflow(o) => o.timestamp_ns = ts,
            Record::Unknown { .. } => {}
        }
        self.push(record);
    }

    fn step(&mut self, timeout_ns: u64) {
        let deadline = self.now_ns.saturating_add(timeout_ns);
        let trigger_deadline = ns(self.req.trigger_timeout);
        loop {
            match self.state {
                CaptureState::WaitingForTrigger => {
                    let limit = deadline.min(trigger_deadline);
                    let next = self.peek_arrival();
                    if next.is_none()
                        && let Some(err) = self.source_error.clone()
                    {
                        self.finish(CaptureEnd::Truncated { detail: err });
                        return;
                    }
                    match next {
                        Some(a) if a <= limit => {
                            let Some((a, r)) = self.take() else { return };
                            if !self.faults.no_trigger && self.req.trigger.matches(&r) {
                                self.trigger_at_ns = Some(a);
                                self.state = CaptureState::Capturing;
                                self.capture(a, r);
                                if self.transactions >= self.req.limits.max_transactions {
                                    self.finish(CaptureEnd::Complete(StopReason::MaxTransactions));
                                    return;
                                }
                            }
                        }
                        _ => {
                            self.now_ns = self.now_ns.max(limit);
                            if limit >= trigger_deadline {
                                self.finish(CaptureEnd::TriggerTimeout);
                            }
                            return;
                        }
                    }
                }
                CaptureState::Capturing => {
                    if let Some(n) = self.faults.truncate_after
                        && self.records_captured >= n
                    {
                        self.finish(CaptureEnd::Truncated {
                            detail: format!("simulated stream break after {n} records"),
                        });
                        return;
                    }
                    let capture_deadline = match self.req.limits.max_duration {
                        Some(d) => self.trigger_at_ns.unwrap_or(0).saturating_add(ns(d)),
                        None => u64::MAX,
                    };
                    let limit = deadline.min(capture_deadline);
                    match self.peek_arrival() {
                        None => {
                            let end = match self.source_error.clone() {
                                Some(detail) => CaptureEnd::Truncated { detail },
                                None => CaptureEnd::Complete(StopReason::EndOfSource),
                            };
                            self.finish(end);
                            return;
                        }
                        Some(a) if a <= limit => {
                            let Some((a, r)) = self.take() else { return };
                            self.capture(a, r);
                            if self.transactions >= self.req.limits.max_transactions {
                                self.finish(CaptureEnd::Complete(StopReason::MaxTransactions));
                                return;
                            }
                        }
                        Some(_) => {
                            self.now_ns = self.now_ns.max(limit);
                            if limit >= capture_deadline {
                                self.finish(CaptureEnd::Complete(StopReason::MaxDuration));
                            }
                            return;
                        }
                    }
                }
                CaptureState::Idle | CaptureState::Finished(_) => return,
            }
        }
    }

    fn progress(&self) -> Progress {
        Progress {
            state: self.state.clone(),
            elapsed: Duration::from_nanos(self.now_ns),
            triggered_after: self.trigger_at_ns.map(Duration::from_nanos),
            transactions: self.transactions,
            overflows: self.overflows,
            lost_transactions: self.lost_transactions,
            overflows_unknown_count: self.overflows_unknown_count,
            pending_records: self.buffer.len() as u64,
        }
    }
}

impl Device for SimDevice {
    fn info(&self) -> DeviceInfo {
        let header = self.source_header();
        DeviceInfo {
            name: "SP1der simulator".into(),
            transport: Transport::Simulated,
            firmware: None,
            serial: None,
            pin_map: header.pin_map.unwrap_or_default(),
            buffer_bytes: None,
            nominal_clock_hz: header.nominal_clock_hz,
            modes: vec![CaptureMode::Protocol],
            triggers: vec![
                TriggerKind::Immediate,
                TriggerKind::CsFall,
                TriggerKind::Pattern,
            ],
            detail: Some(self.detail()),
        }
    }

    fn arm(&mut self, req: &CaptureRequest) -> Result<Armed, DeviceError> {
        if let Some(run) = &self.run
            && matches!(
                run.state,
                CaptureState::WaitingForTrigger | CaptureState::Capturing
            )
        {
            return Err(DeviceError::Busy);
        }
        validate_request(req)?;
        if req.trigger == Trigger::IntEdge {
            return Err(DeviceError::Unsupported(
                "the simulator has no INT line; use now, cs, csN or pattern".into(),
            ));
        }
        let (source, source_error) = match &self.cfg.source {
            SimSource::Synthetic(t) => (SourceIter::Synthetic(Traffic::new(t.clone())), None),
            SimSource::Replay { records, error, .. } => (
                SourceIter::Replay(records.clone().into_iter()),
                error.clone(),
            ),
        };
        let mut run = Run {
            req: req.clone(),
            faults: self.cfg.faults.clone(),
            source,
            source_error,
            source_header: self.source_header(),
            delay_ns: ns(self.cfg.operator_delay),
            peeked: None,
            last_arrival_ns: 0,
            now_ns: 0,
            state: CaptureState::WaitingForTrigger,
            trigger_at_ns: None,
            buffer: VecDeque::new(),
            records_captured: 0,
            transactions: 0,
            overflows: 0,
            lost_transactions: 0,
            overflows_unknown_count: 0,
            overflow_injected: false,
        };
        if req.trigger == Trigger::Immediate && !run.faults.no_trigger {
            run.trigger_at_ns = Some(0);
            run.state = CaptureState::Capturing;
        }
        self.run = Some(run);
        Ok(Armed {
            operator_action: OperatorAction::for_request(req, true),
        })
    }

    fn wait(&mut self, timeout: Duration) -> Result<Progress, DeviceError> {
        let run = self.run.as_mut().ok_or(DeviceError::NotArmed)?;
        run.step(ns(timeout));
        Ok(run.progress())
    }

    fn take_records(&mut self, max: usize) -> Vec<Record> {
        let Some(run) = self.run.as_mut() else {
            return Vec::new();
        };
        let n = max.min(run.buffer.len());
        run.buffer.drain(..n).collect()
    }

    fn capture_header(&self) -> Option<Header> {
        let run = self.run.as_ref()?;
        let trigger_at = run.trigger_at_ns?;
        let src = &run.source_header;
        // Capture start = trigger time, expressed on the source's clock.
        let offset = i64::try_from(trigger_at)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(run.delay_ns).unwrap_or(i64::MAX));
        let source = format!("sp1der-sim {}", src.source.as_deref().unwrap_or("-"));
        Some(Header {
            start_time_unix_ns: src.start_time_unix_ns.map(|t| t.saturating_add(offset)),
            nominal_clock_hz: src.nominal_clock_hz,
            source: Some(text::bounded(&source, SOURCE_MAX_CHARS)),
            firmware: None,
            pin_map: src.pin_map.clone(),
            ..Header::default()
        })
    }

    fn abort(&mut self) -> Result<Progress, DeviceError> {
        let run = self.run.as_mut().ok_or(DeviceError::NotArmed)?;
        if !matches!(run.state, CaptureState::Finished(_)) {
            run.finish(CaptureEnd::Aborted);
        }
        Ok(run.progress())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChipSelect;
    use crate::synth;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Wait in 1 s slices until finished; a bounded loop, as callers do.
    fn run_to_end(dev: &mut SimDevice) -> (Progress, Vec<Record>) {
        let mut records = Vec::new();
        for _ in 0..1_000 {
            let p = dev.wait(secs(1)).unwrap();
            records.extend(dev.take_records(usize::MAX));
            if p.is_finished() {
                return (p, records);
            }
        }
        panic!("capture never finished");
    }

    fn synthetic(transactions: u64) -> SimConfig {
        SimConfig::synthetic(TrafficConfig {
            transactions,
            ..TrafficConfig::default()
        })
    }

    #[test]
    fn normal_completion_hits_max_transactions() {
        let mut dev = SimDevice::new(synthetic(500));
        let mut req = CaptureRequest::new(Trigger::CsFall(None), secs(5));
        req.limits.max_transactions = 100;
        let armed = dev.arm(&req).unwrap();
        assert!(!armed.operator_action.required);
        let (p, records) = run_to_end(&mut dev);
        assert_eq!(
            p.state,
            CaptureState::Finished(CaptureEnd::Complete(StopReason::MaxTransactions))
        );
        assert_eq!(records.len(), 100);
        assert_eq!(records[0].timestamp_ns(), Some(0));
        assert!(dev.capture_header().is_some());
        // Finished is sticky and answers at once.
        assert_eq!(dev.wait(secs(100)).unwrap().state, p.state);
    }

    #[test]
    fn end_of_source() {
        let mut dev = SimDevice::new(synthetic(20));
        dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(1)))
            .unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert_eq!(
            p.state,
            CaptureState::Finished(CaptureEnd::Complete(StopReason::EndOfSource))
        );
        assert_eq!(records.len(), 20);
    }

    #[test]
    fn trigger_never_fires_times_out() {
        let mut cfg = synthetic(50);
        cfg.faults.no_trigger = true;
        let mut dev = SimDevice::new(cfg);
        dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(3)))
            .unwrap();
        let p = dev.wait(secs(1)).unwrap();
        assert_eq!(p.state, CaptureState::WaitingForTrigger);
        assert_eq!(p.elapsed, secs(1));
        let (p, records) = run_to_end(&mut dev);
        assert_eq!(p.state, CaptureState::Finished(CaptureEnd::TriggerTimeout));
        assert_eq!(p.elapsed, secs(3));
        assert!(records.is_empty());
        assert!(dev.capture_header().is_none());
    }

    #[test]
    fn operator_delay_past_timeout_times_out() {
        let mut cfg = synthetic(50);
        cfg.operator_delay = secs(10);
        let mut dev = SimDevice::new(cfg);
        dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(2)))
            .unwrap();
        let (p, _) = run_to_end(&mut dev);
        assert_eq!(p.state, CaptureState::Finished(CaptureEnd::TriggerTimeout));
    }

    #[test]
    fn trigger_on_specific_cs_drops_pre_trigger_traffic() {
        let cfg = SimConfig {
            source: SimSource::replay(synth::generate(synth::FIXTURE_SEED)),
            operator_delay: secs(1),
            faults: SimFaults::default(),
        };
        let mut dev = SimDevice::new(cfg);
        dev.arm(&CaptureRequest::new(
            Trigger::CsFall(Some(ChipSelect(1))),
            secs(5),
        ))
        .unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert!(p.triggered_after.unwrap() > secs(1));
        match &records[0] {
            Record::Transaction(t) => {
                assert_eq!(t.cs, ChipSelect(1));
                assert_eq!(t.timestamp_ns, 0);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn injected_overflow_is_reported() {
        let mut cfg = synthetic(100);
        cfg.faults.overflow_at = Some(10);
        cfg.faults.overflow_lost = 7;
        let mut dev = SimDevice::new(cfg);
        dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(1)))
            .unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert!(p.state == CaptureState::Finished(CaptureEnd::Complete(StopReason::EndOfSource)));
        assert_eq!(p.overflows, 1);
        assert_eq!(p.lost_transactions, 7);
        assert_eq!(p.transactions, 93);
        assert!(matches!(
            records[10],
            Record::Overflow(OverflowRecord { lost: 7, .. })
        ));
    }

    #[test]
    fn injected_truncation_breaks_the_stream() {
        let mut cfg = synthetic(100);
        cfg.faults.truncate_after = Some(25);
        let mut dev = SimDevice::new(cfg);
        dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(1)))
            .unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert!(matches!(
            p.state,
            CaptureState::Finished(CaptureEnd::Truncated { .. })
        ));
        assert_eq!(records.len(), 25);
    }

    #[test]
    fn replay_is_record_for_record_identical() {
        let cap = synth::generate(synth::FIXTURE_SEED);
        let mut dev = SimDevice::new(SimConfig {
            source: SimSource::replay(cap.clone()),
            operator_delay: Duration::ZERO,
            faults: SimFaults::default(),
        });
        let mut req = CaptureRequest::new(Trigger::Immediate, secs(1));
        req.limits.max_transactions = u64::MAX;
        dev.arm(&req).unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert!(p.state == CaptureState::Finished(CaptureEnd::Complete(StopReason::EndOfSource)));
        assert_eq!(records, cap.records);
        let h = dev.capture_header().unwrap();
        assert_eq!(h.start_time_unix_ns, cap.header.start_time_unix_ns);
        assert_eq!(h.pin_map, cap.header.pin_map);
    }

    #[test]
    fn replay_of_a_truncated_file_reports_truncation() {
        let cap = synth::generate(synth::FIXTURE_SEED);
        let mut dev = SimDevice::new(SimConfig {
            source: SimSource::Replay {
                header: cap.header,
                records: cap.records[..10].to_vec(),
                error: Some("truncated record body at byte 999".into()),
            },
            operator_delay: Duration::ZERO,
            faults: SimFaults::default(),
        });
        dev.arm(&CaptureRequest::new(Trigger::Immediate, secs(1)))
            .unwrap();
        let (p, records) = run_to_end(&mut dev);
        assert_eq!(records.len(), 10);
        assert_eq!(
            p.state,
            CaptureState::Finished(CaptureEnd::Truncated {
                detail: "truncated record body at byte 999".into()
            })
        );
    }

    #[test]
    fn arm_rules_and_abort() {
        let mut dev = SimDevice::new(synthetic(10));
        assert_eq!(dev.wait(secs(1)), Err(DeviceError::NotArmed));
        assert!(matches!(
            dev.arm(&CaptureRequest::new(Trigger::IntEdge, secs(1))),
            Err(DeviceError::Unsupported(_))
        ));
        assert!(matches!(
            dev.arm(&CaptureRequest::new(Trigger::Immediate, Duration::ZERO)),
            Err(DeviceError::InvalidRequest(_))
        ));
        let mut cfg = synthetic(10);
        cfg.faults.no_trigger = true;
        let mut dev = SimDevice::new(cfg);
        let req = CaptureRequest::new(Trigger::CsFall(None), secs(10));
        dev.arm(&req).unwrap();
        assert_eq!(dev.arm(&req), Err(DeviceError::Busy));
        let p = dev.abort().unwrap();
        assert_eq!(p.state, CaptureState::Finished(CaptureEnd::Aborted));
        // A finished capture can be replaced.
        dev.arm(&req).unwrap();
    }

    #[test]
    fn deterministic() {
        let go = || {
            let mut dev = SimDevice::new(synthetic(300));
            dev.arm(&CaptureRequest::new(Trigger::CsFall(None), secs(1)))
                .unwrap();
            run_to_end(&mut dev).1
        };
        assert_eq!(go(), go());
    }
}
