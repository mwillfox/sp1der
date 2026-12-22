//! The capture engine: runs `Arm` and `SelfTest` commands to completion.
//!
//! **Bounded waits (hard rule 6).** The capture loop wakes every [`POLL`]
//! and runs one drain pass, which ends at [`DRAIN_BUDGET`] or the capture's
//! deadline, whichever is first. The pass checks the clock and the abort
//! flag every time [`Pump::next`] returns: after every send, and at least
//! every `sp1der_capture::stream::STEPS_PER_CALL` (256) parser steps, an
//! estimated fraction of a millisecond with no await (M1 measures it).
//! After each such run ([`Drain::Yield`]) the engine yields the executor, so
//! the command task and USB are never held off longer than that. So a
//! pass overruns its end by at most one send. One send is one message, or
//! one record with all its parts, and takes at most `usb::WRITE_TIMEOUT`
//! (250 ms) in all:
//!
//! - **Host reading:** a full 2 KiB frame leaves in about 2 ms at USB full
//!   speed, and the largest record (two 16 KiB directions, 17 frames) in
//!   about 30 ms. So a pass lasts 5 ms plus at most one send: a few ms
//!   usually, about 35 ms with the largest record.
//! - **Host stopped reading:** the first send to time out costs up to
//!   250 ms and marks the link stalled. From then on capture data is
//!   dropped at once, one overflow per send, except for one probe of at
//!   most `usb::PROBE_TIMEOUT` (2 ms) every `usb::PROBE_INTERVAL` (10 ms).
//!   So later passes last at most about 7 ms. The one-off messages
//!   (`Triggered`, `Finished`) are still tried, with up to 250 ms each.
//!   Parsing goes on while frames are dropped; the ring overruns only if
//!   the parser itself falls behind the bus.
//!
//! The final drain after the capture stops runs the same way with
//! [`FINAL_DRAIN_BUDGET`]: at most 2 s plus one send.
//!
//! **Abort.** The command task's `Ack` needs the sender lock. The engine
//! steps aside between sends when the command task waits for it
//! (`usb::lock_for_engine`), so the `Ack` waits for the engine's current
//! send at most: up to 250 ms, about 30 ms for the largest record with the
//! host reading, 2 ms or less while the link is stalled. The pass ends at
//! the next return from the pump after the abort.
//!
//! **Loss.** Every loss comes from [`Pump`], in stream order, before any
//! record it affects, and once (see `sp1der_capture::stream`). The engine
//! sends one overflow record for each. `overflows` in `Status` and
//! `Finished` counts those records and every send (message or record,
//! once however many frames) the device failed to send whole.

use core::sync::atomic::Ordering::Relaxed;

use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, Ticker};
use sp1der_capture::exi;
use sp1der_capture::parser::{Out, Parser, TriggerMode};
use sp1der_capture::pattern::{Feed, Pattern};
use sp1der_capture::stream::{Drain, Loss, Pump};
use sp1der_proto::{
    Armed, CaptureMode, DeviceMessage, DeviceState, ErrorKind, FinishReason, Finished, ModeKind,
    OverflowRecord, ProtocolLimits, RecordRef, SelfTestConfig, Trigger, Triggered, host_type,
};

use crate::capture::Capture;
use crate::pins::CaptureInputs;
use crate::selftest::{self, Generator};
use crate::state::{self, ABORT, Command};
use crate::usb::{SharedTx, Urgency, lock_for_engine};

/// How often the capture loop wakes to drain the ring and the events.
const POLL: Duration = Duration::from_micros(100);

/// Time budget of a drain pass, checked every time the pump returns
/// (see the module docs for the real bound).
const DRAIN_BUDGET: Duration = Duration::from_millis(5);

/// After the capture stops, the budget for sending what is left in the
/// buffers before the rest is reported as lost. Checked like
/// [`DRAIN_BUDGET`].
const FINAL_DRAIN_BUDGET: Duration = Duration::from_secs(2);

/// After the generator has sent everything, wait at least this long for
/// the last windows to reach the parser before finishing a self-test.
const SELF_TEST_SETTLE: Duration = Duration::from_millis(5);

/// Everything the engine owns.
pub struct Engine {
    /// Protocol capture hardware.
    pub capture: Capture,
    /// Self-test generator.
    pub generator: Generator,
    /// Capture inputs (CLK for the self-test's clock checks).
    pub inputs: CaptureInputs,
    /// The parser and its transaction buffers.
    pub parser: &'static mut Parser,
    /// The drain loop's state.
    pub pump: Pump,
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
    self_test: Option<(u32, Feed)>,
}

/// Running state of one capture.
#[derive(Default)]
struct Cx {
    limits: ProtocolLimits,
    transactions: u32,
    bytes: u64,
    lost: u32,
    overflows: u32,
    /// When the CS trigger fired, in ns since the capture started.
    fired: Option<u64>,
}

impl Cx {
    fn limit_reached(&self) -> bool {
        (self.limits.max_transactions != 0 && self.transactions >= self.limits.max_transactions)
            || (self.limits.max_bytes != 0 && self.bytes >= u64::from(self.limits.max_bytes))
    }

    fn count_overflow(&mut self) {
        self.overflows += 1;
        state::OVERFLOWS.store(self.overflows, Relaxed);
    }
}

/// How a drain pass ended.
#[derive(PartialEq, Eq)]
enum Drained {
    /// Every word and event written so far was parsed.
    CaughtUp,
    /// Stopped early: budget, deadline or abort.
    Early,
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
        // Hard rule 1: no line is driven unless every check passes. `run`
        // checks CLK once more right before it enables the generator.
        if let Err(kind) = selftest::check_safe(&cfg, self.inputs.clk()).await {
            defmt::warn!("self-test refused: {}", defmt::Debug2Format(&kind));
            return self.refuse(seq, kind).await;
        }
        // A generous bound: 64 bits plus the gap per transaction at the
        // requested clock, one feed interval per transaction (the FIFO
        // holds just over one), plus a second.
        let bits = u64::from(cfg.transactions) * 96;
        let feed = u64::from(cfg.transactions) * POLL.as_micros() / 1000;
        let max_duration =
            Duration::from_millis(1000 + feed + bits * 1000 / u64::from(cfg.clock_hz));
        let run = Run {
            to_seq: seq,
            trigger: TriggerMode::Immediate,
            trigger_timeout: None,
            max_duration,
            limits: ProtocolLimits {
                max_transactions: cfg.transactions,
                ..ProtocolLimits::default()
            },
            self_test: Some((
                cfg.clock_hz,
                Feed::new(Pattern::new(cfg.seed, cfg.transactions)),
            )),
        };
        self.run(run).await;
    }

    async fn refuse(&mut self, seq: u16, kind: ErrorKind) {
        lock_for_engine(self.tx).await.error(seq, kind).await;
    }

    async fn run(&mut self, mut run: Run) {
        state::reset_counters();
        self.parser
            .start(self.sys_hz, run.trigger, run.limits.max_tx_bytes);
        self.pump = Pump::new();
        let started = self.capture.start();
        if let Some((clock_hz, _)) = run.self_test {
            // From here to `enable` there is no await: the last abort and
            // clock checks are current when the outputs turn on.
            if ABORT.signaled() {
                // Aborted during the clock watch: never enable. The loop
                // below finishes with reason Aborted.
            } else if let Err(kind) = selftest::recheck_quiet(self.inputs.clk()) {
                self.capture.stop();
                self.capture.release();
                defmt::warn!("self-test refused: {}", defmt::Debug2Format(&kind));
                return self.refuse(run.to_seq, kind).await;
            } else {
                self.generator.enable(clock_hz);
            }
        }
        let start_ns = state::device_time_ns(started);
        // A stall from an earlier capture does not carry over.
        lock_for_engine(self.tx).await.reset_link();
        let mut cx = Cx {
            limits: run.limits,
            ..Cx::default()
        };
        self.send_msg(
            &mut cx,
            &DeviceMessage::Armed(Armed {
                to_seq: run.to_seq,
                mode: ModeKind::Protocol,
                device_time_ns: start_ns,
            }),
        )
        .await;
        let mut triggered_at = None;
        if run.trigger == TriggerMode::Immediate {
            triggered_at = Some(started);
            let msg = DeviceMessage::Triggered(Triggered {
                device_time_ns: start_ns,
            });
            self.send_msg(&mut cx, &msg).await;
        }
        state::set(if run.self_test.is_some() {
            DeviceState::SELF_TEST
        } else if triggered_at.is_some() {
            DeviceState::CAPTURING
        } else {
            DeviceState::ARMED
        });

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
            let deadline = match triggered_at {
                None => match run.trigger_timeout {
                    Some(t) if now - started >= t => break FinishReason::TRIGGER_TIMEOUT,
                    Some(t) => started + t,
                    None => now + DRAIN_BUDGET,
                },
                Some(t) if now - t >= run.max_duration => break FinishReason::DURATION,
                Some(t) => t + run.max_duration,
            };
            if let Some((_, feed)) = &mut run.self_test {
                while let Some(word) = feed.peek() {
                    if !self.generator.try_push(word) {
                        break;
                    }
                    feed.advance();
                }
                // Done once the generator has sat stalled on an empty FIFO
                // for the settle time. The stall flag is sticky until read,
                // so one stale reading cannot end the test early.
                if feed.peek().is_none() && self.generator.idle() {
                    let done = *generator_done_at.get_or_insert(now);
                    if now - done >= settle {
                        break FinishReason::SELF_TEST_DONE;
                    }
                } else {
                    generator_done_at = None;
                }
            }

            self.drain(&mut cx, deadline.min(now + DRAIN_BUDGET)).await;
            if let Some(t) = cx.fired.take()
                && triggered_at.is_none()
            {
                triggered_at = Some(started + Duration::from_micros(t / 1000));
                state::set(DeviceState::CAPTURING);
            }
            if cx.limit_reached() {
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
        // From here a loss drops what is left instead of restarting, so it
        // is reported once. The abort that ended the loop was taken, so it
        // does not cut the final drain short.
        self.capture.stop();
        let end = Instant::now() + FINAL_DRAIN_BUDGET;
        if self.drain(&mut cx, end).await != Drained::CaughtUp
            && let Some(loss) = self.pump.abandon(self.parser, &mut self.capture)
        {
            self.report_loss(&mut cx, loss).await;
        }
        self.parser.finish();
        self.drain(&mut cx, Instant::now() + DRAIN_BUDGET).await;
        self.capture.release();
        let c = self.parser.counters;
        defmt::info!("capture finished: {}", c);
        let finished = DeviceMessage::Finished(Finished {
            reason,
            transactions: cx.transactions,
            bytes: cx.bytes,
            lost: cx.lost,
            overflows: cx.overflows,
        });
        self.send_msg(&mut cx, &finished).await;
    }

    /// Run sampler words and events through the parser and send what it
    /// produces and every loss, until caught up (and settled), `end` or an
    /// abort. The clock and the abort flag are checked after every return
    /// from the pump: every send, and at least every
    /// `stream::STEPS_PER_CALL` parser steps.
    async fn drain(&mut self, cx: &mut Cx, end: Instant) -> Drained {
        loop {
            match self.pump.next(self.parser, &mut self.capture) {
                Drain::CaughtUp => return Drained::CaughtUp,
                Drain::Loss(loss) => self.report_loss(cx, loss).await,
                Drain::Out(out) => self.send(cx, out).await,
                // Let the command task (an `Abort` `Ack`, `GetStatus`) and USB
                // run: a long backlog would otherwise hold the executor.
                Drain::Yield => yield_now().await,
            }
            if ABORT.signaled() || Instant::now() >= end {
                return Drained::Early;
            }
        }
    }

    /// Send what the parser produced.
    async fn send(&mut self, cx: &mut Cx, out: Out) {
        match out {
            Out::Triggered(t) => {
                let at = state::device_time_ns(self.capture.started()) + t;
                let msg = DeviceMessage::Triggered(Triggered { device_time_ns: at });
                self.send_msg(cx, &msg).await;
                cx.fired = Some(t);
            }
            Out::Edge(edge) => {
                self.send_record(cx, &RecordRef::Edge(edge)).await;
            }
            Out::Overflow(record) => {
                // A window the parser could not attribute (see
                // `sp1der_capture::parser`).
                cx.count_overflow();
                self.send_record(cx, &RecordRef::Overflow(record)).await;
            }
            Out::Transaction(header) => {
                // Past a limit, further transactions are not recorded.
                if cx.limit_reached() {
                    return;
                }
                let ok = lock_for_engine(self.tx)
                    .await
                    .send_record(&self.parser.transaction(header))
                    .await;
                if !ok {
                    cx.count_overflow();
                }
                cx.transactions += 1;
                cx.bytes += u64::from(header.out_len) + u64::from(header.in_len);
                state::TRANSACTIONS.store(cx.transactions, Relaxed);
            }
        }
    }

    /// Send a one-off message (`Armed`, `Triggered`, `Finished`). It is
    /// tried even on a stalled link (`Urgency::Urgent`), within
    /// `usb::WRITE_TIMEOUT`; a frame the host did not take counts as an
    /// overflow.
    async fn send_msg(&mut self, cx: &mut Cx, msg: &DeviceMessage<'_>) {
        if !lock_for_engine(self.tx)
            .await
            .send(msg, Urgency::Urgent)
            .await
        {
            cx.count_overflow();
        }
    }

    async fn send_record(&mut self, cx: &mut Cx, record: &RecordRef<'_>) {
        if !lock_for_engine(self.tx).await.send_record(record).await {
            cx.count_overflow();
        }
    }

    /// Send an overflow record for `loss`, unless it happened before the
    /// trigger (then nothing recordable was lost).
    async fn report_loss(&mut self, cx: &mut Cx, loss: Loss) {
        defmt::warn!("capture data lost: {}", loss);
        let since_start = self.capture.since_start_ns(Instant::now());
        let Some(timestamp_ns) = self.parser.capture_time_ns(since_start) else {
            return;
        };
        cx.count_overflow();
        let record = RecordRef::Overflow(OverflowRecord {
            timestamp_ns,
            // How many transactions were lost is not known.
            lost: 0,
        });
        self.send_record(cx, &record).await;
    }
}
