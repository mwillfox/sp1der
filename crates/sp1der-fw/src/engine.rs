//! The capture engine: runs `Arm` and `SelfTest` commands to completion.

use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Duration, Instant, Ticker};
use sp1der_proto::{
    Armed, CaptureMode, DeviceMessage, DeviceState, ErrorKind, FinishReason, Finished, ModeKind,
    OverflowRecord, ProtocolLimits, RecordRef, SelfTestConfig, Trigger, Triggered, host_type,
};

use crate::capture::{Capture, Loss};
use crate::parser::{Out, Parser, Poll, TriggerMode};
use crate::pins::CaptureInputs;
use crate::selftest::{self, Generator, Pattern};
use crate::state::{self, Command};
use crate::usb::SharedTx;
use crate::{exi, state::ABORT};

/// How often the capture loop wakes to drain the ring and the events.
const POLL: Duration = Duration::from_micros(100);

/// After the generator has sent everything, wait at least this long for
/// the last windows to reach the parser before finishing a self-test.
const SELF_TEST_SETTLE: Duration = Duration::from_millis(5);

/// Everything the engine owns.
pub struct Engine {
    /// Protocol capture hardware.
    pub capture: Capture,
    /// Self-test generator.
    pub generator: Generator,
    /// Capture inputs (CLK for the self-test's clock check).
    pub inputs: CaptureInputs,
    /// The parser and its transaction buffers.
    pub parser: &'static mut Parser,
    /// The capture interface's sender.
    pub tx: &'static SharedTx,
    /// System clock.
    pub sys_hz: u32,
}

/// What a capture run needs to know.
struct Run {
    to_seq: u16,
    trigger: TriggerMode,
    trigger_timeout: Option<Duration>,
    max_duration: Duration,
    limits: ProtocolLimits,
    self_test: Option<(u32, Pattern)>,
}

/// Run commands forever.
#[embassy_executor::task]
pub async fn task(mut engine: Engine) -> ! {
    loop {
        let cmd = state::COMMANDS.receive().await;
        match cmd {
            Command::Arm(seq, cfg) => engine.arm(seq, cfg).await,
            Command::SelfTest(seq, cfg) => engine.self_test(seq, cfg).await,
        }
        state::set(DeviceState::IDLE);
    }
}

impl Engine {
    async fn arm(&mut self, seq: u16, cfg: sp1der_proto::ArmConfig) {
        if let Err(field) = cfg.validate() {
            return self.refuse(seq, ErrorKind::InvalidArgument { field }).await;
        }
        let CaptureMode::Protocol(limits) = cfg.mode else {
            // Raw timing mode is not written yet (capability bit clear).
            let kind = ErrorKind::Unsupported {
                msg_type: host_type::ARM,
            };
            return self.refuse(seq, kind).await;
        };
        let trigger = match cfg.trigger {
            Trigger::Immediate => TriggerMode::Immediate,
            // SP1's chip select is the only one the analyzer sees.
            Trigger::CsFalling { cs } if cs == exi::SP1_CS || cs.device().is_none() => {
                TriggerMode::CsAssert
            }
            _ => {
                let field = sp1der_proto::ArgField::TRIGGER;
                return self.refuse(seq, ErrorKind::InvalidArgument { field }).await;
            }
        };
        let run = Run {
            to_seq: seq,
            trigger,
            trigger_timeout: Some(Duration::from_millis(u64::from(cfg.trigger_timeout_ms))),
            max_duration: Duration::from_millis(u64::from(cfg.max_duration_ms)),
            limits,
            self_test: None,
        };
        self.run(run).await;
    }

    async fn self_test(&mut self, seq: u16, cfg: SelfTestConfig) {
        if let Err(field) = cfg
            .validate()
            .and_then(|()| self.generator.check_clock(cfg.clock_hz))
        {
            return self.refuse(seq, ErrorKind::InvalidArgument { field }).await;
        }
        // Hard rule 1: no line is driven unless every check passes.
        if let Err(kind) = selftest::check_safe(&cfg, self.inputs.clk()).await {
            defmt::warn!("self-test refused: {}", defmt::Debug2Format(&kind));
            return self.refuse(seq, kind).await;
        }
        // A generous bound: 64 bits plus the gap per transaction, at the
        // requested clock, plus a second.
        let bits = u64::from(cfg.transactions) * 96;
        let max_duration = Duration::from_millis(1000 + bits * 1000 / u64::from(cfg.clock_hz));
        let run = Run {
            to_seq: seq,
            trigger: TriggerMode::Immediate,
            trigger_timeout: None,
            max_duration,
            limits: ProtocolLimits {
                max_transactions: cfg.transactions,
                ..ProtocolLimits::default()
            },
            self_test: Some((cfg.clock_hz, Pattern::new(cfg.seed, cfg.transactions))),
        };
        self.run(run).await;
    }

    async fn refuse(&mut self, seq: u16, kind: ErrorKind) {
        self.tx.lock().await.error(seq, kind).await;
    }

    async fn run(&mut self, mut run: Run) {
        state::reset_counters();
        self.parser
            .start(self.sys_hz, run.trigger, run.limits.max_tx_bytes);
        let started = self.capture.start();
        let start_ns = state::device_time_ns(started);
        self.tx
            .lock()
            .await
            .send(&DeviceMessage::Armed(Armed {
                to_seq: run.to_seq,
                mode: ModeKind::Protocol,
                device_time_ns: start_ns,
            }))
            .await;
        let mut triggered_at = None;
        if run.trigger == TriggerMode::Immediate {
            triggered_at = Some(started);
            self.send_triggered(start_ns).await;
        }
        state::set(if run.self_test.is_some() {
            DeviceState::SELF_TEST
        } else if triggered_at.is_some() {
            DeviceState::CAPTURING
        } else {
            DeviceState::ARMED
        });
        if let Some((clock_hz, _)) = run.self_test {
            self.generator.enable(clock_hz);
        }

        let mut totals = Totals::default();
        let mut generator_done_at = None;
        // Long enough for the last windows to reach the parser: a fixed
        // margin plus 128 bit times at the generator clock.
        let settle = SELF_TEST_SETTLE
            + run
                .self_test
                .as_ref()
                .map_or(Duration::from_ticks(0), |(hz, _)| {
                    Duration::from_micros(128_000_000 / u64::from(*hz))
                });
        let mut ticker = Ticker::every(POLL);
        let reason = loop {
            if ABORT.try_take().is_some() {
                break FinishReason::ABORTED;
            }
            let now = Instant::now();
            match triggered_at {
                None if run.trigger_timeout.is_some_and(|t| now - started >= t) => {
                    break FinishReason::TRIGGER_TIMEOUT;
                }
                Some(t) if now - t >= run.max_duration => break FinishReason::DURATION,
                _ => {}
            }
            if let Some((_, pattern)) = &mut run.self_test {
                while let Some(word) = pattern.peek() {
                    if !self.generator.try_push(word) {
                        break;
                    }
                    pattern.advance();
                }
                // Done once the generator has sat stalled on an empty FIFO
                // for the settle time. The stall flag is sticky until read,
                // so one stale reading cannot end the test early.
                if pattern.peek().is_none() && self.generator.idle() {
                    let done = *generator_done_at.get_or_insert(now);
                    if now - done >= settle {
                        break FinishReason::SELF_TEST_DONE;
                    }
                } else {
                    generator_done_at = None;
                }
            }

            if let Some(t) = self.drain(&mut totals, &run.limits).await
                && triggered_at.is_none()
            {
                triggered_at = Some(started + Duration::from_micros(t / 1000));
                state::set(DeviceState::CAPTURING);
            }
            if totals.limit_reached(&run.limits) {
                // A self-test ends when every generated transaction arrived.
                break if run.self_test.is_some() {
                    FinishReason::SELF_TEST_DONE
                } else {
                    FinishReason::LIMIT
                };
            }
            ticker.next().await;
        };

        if run.self_test.is_some() {
            self.generator.disable();
        }
        self.capture.stop();
        self.drain(&mut totals, &run.limits).await;
        self.parser.finish();
        self.drain(&mut totals, &run.limits).await;
        let c = self.parser.counters;
        defmt::info!("capture finished: {}", defmt::Debug2Format(&c));
        self.tx
            .lock()
            .await
            .send(&DeviceMessage::Finished(Finished {
                reason,
                transactions: totals.transactions,
                bytes: totals.bytes,
                lost: totals.lost,
                overflows: totals.overflows,
            }))
            .await;
    }

    async fn send_triggered(&mut self, device_time_ns: u64) {
        self.tx
            .lock()
            .await
            .send(&DeviceMessage::Triggered(Triggered { device_time_ns }))
            .await;
    }

    /// Drain events and sampler words through the parser and send what it
    /// produces. Returns the trigger time (ns since the state machines
    /// started) if the CS trigger fired.
    async fn drain(&mut self, totals: &mut Totals, limits: &ProtocolLimits) -> Option<u64> {
        let mut fired = None;
        for pass in 0..2 {
            if let Some(loss) = self.capture.drain_events(self.parser) {
                self.overflow(totals, loss).await;
            }
            loop {
                match self.parser.poll() {
                    Poll::NeedWord => match self.capture.next_word() {
                        Some(word) => {
                            // Read events after the word: every marker in
                            // it had its assert event pushed earlier, and
                            // the event interrupt preempts this task, so
                            // the parser now has that event and every
                            // event before it.
                            if let Some(loss) = self.capture.drain_events(self.parser) {
                                self.overflow(totals, loss).await;
                            }
                            self.parser.feed(word);
                        }
                        None => break,
                    },
                    Poll::NeedEvent => {
                        if let Some(loss) = self.capture.drain_events(self.parser) {
                            self.overflow(totals, loss).await;
                        }
                        if !self.parser.has_events() {
                            break;
                        }
                    }
                    Poll::Out(out) => {
                        if let Some(t) = self.send(out, totals, limits).await {
                            fired = Some(t);
                        }
                    }
                }
            }
            if let Some(loss) = self.capture.check_loss() {
                self.overflow(totals, loss).await;
            }
            // A window whose deassert is the last event: flush the sampler
            // so its last samples arrive, and close it.
            if pass == 0 && self.parser.window_ending() {
                self.capture.flush_sampler();
                continue;
            }
            if pass == 1 && self.parser.window_ending() {
                self.parser.close_window();
                while let Poll::Out(out) = self.parser.poll() {
                    if let Some(t) = self.send(out, totals, limits).await {
                        fired = Some(t);
                    }
                }
            }
            break;
        }
        fired
    }

    async fn send(
        &mut self,
        out: Out,
        totals: &mut Totals,
        limits: &ProtocolLimits,
    ) -> Option<u64> {
        match out {
            Out::Triggered(t) => {
                let at = state::device_time_ns(self.capture.started()) + t;
                self.send_triggered(at).await;
                return Some(t);
            }
            Out::Edge(edge) => {
                self.tx
                    .lock()
                    .await
                    .send_record(&RecordRef::Edge(edge))
                    .await;
            }
            Out::Transaction(header) => {
                // Past a limit, further transactions are not recorded.
                if totals.limit_reached(limits) {
                    return None;
                }
                let record = self.parser.transaction(header);
                self.tx.lock().await.send_record(&record).await;
                totals.transactions += 1;
                totals.bytes += u64::from(header.out_len) + u64::from(header.in_len);
                state::TRANSACTIONS.store(totals.transactions, Relaxed);
            }
        }
        None
    }

    async fn overflow(&mut self, totals: &mut Totals, loss: Loss) {
        defmt::warn!("capture data lost: {}", loss);
        self.parser.resync();
        let since_start = self.capture.since_start_ns(Instant::now());
        let Some(timestamp_ns) = self.parser.capture_time_ns(since_start) else {
            // Before the trigger nothing is recorded, so nothing was lost.
            return;
        };
        totals.overflows += 1;
        state::OVERFLOWS.store(totals.overflows, Relaxed);
        let record = RecordRef::Overflow(OverflowRecord {
            timestamp_ns,
            // How many transactions were lost is not known.
            lost: 0,
        });
        self.tx.lock().await.send_record(&record).await;
    }
}

#[derive(Default)]
struct Totals {
    transactions: u32,
    bytes: u64,
    lost: u32,
    overflows: u32,
}

impl Totals {
    fn limit_reached(&self, limits: &ProtocolLimits) -> bool {
        (limits.max_transactions != 0 && self.transactions >= limits.max_transactions)
            || (limits.max_bytes != 0 && self.bytes >= u64::from(limits.max_bytes))
    }
}
