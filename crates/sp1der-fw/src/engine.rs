//! The capture engine: runs `Arm` and `SelfTest` commands to completion.
//!
//! Every wait is finite (hard rule 6), but some are long. The capture loop
//! wakes every [`POLL`]. A pass through the parser checks for an abort, the
//! capture's deadline and [`DRAIN_BUDGET`] only every 64 parser steps, and
//! the sends inside a pass are not counted against the budget: each frame
//! may take up to the USB write timeout (250 ms, see `usb::Tx`). With a
//! host that stops reading, one pass can therefore last seconds (up to
//! about 64 x 250 ms, more with multi-frame records), and an `Abort` waits
//! for it, because its `Ack` needs the sender lock. The final drain is
//! bounded the same way, not by [`FINAL_DRAIN_BUDGET`] alone.

use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Duration, Instant, Ticker};
use sp1der_capture::exi;
use sp1der_capture::parser::{Out, Parser, Poll, TriggerMode};
use sp1der_capture::pattern::{Feed, Pattern};
use sp1der_proto::{
    Armed, CaptureMode, DeviceMessage, DeviceState, ErrorKind, FinishReason, Finished, ModeKind,
    OverflowRecord, ProtocolLimits, RecordRef, SelfTestConfig, Trigger, Triggered, host_type,
};

use crate::capture::{Capture, Loss};
use crate::pins::CaptureInputs;
use crate::selftest::{self, Generator};
use crate::state::{self, ABORT, Command};
use crate::usb::SharedTx;

/// How often the capture loop wakes to drain the ring and the events.
const POLL: Duration = Duration::from_micros(100);

/// Time budget of a pass through the parser, checked every 64 parser
/// steps. Time spent sending is not bounded by it (see the module docs).
const DRAIN_BUDGET: Duration = Duration::from_millis(5);

/// After the capture stops, the budget for sending what is left in the
/// buffers before the rest is reported as lost. Checked like
/// [`DRAIN_BUDGET`], so slow sends can overrun it.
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
    /// The state machines are stopped: no restart on loss.
    stopped: bool,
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
    /// Stopped early: budget, deadline, abort, or (when stopped) loss.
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
        self.tx.lock().await.error(seq, kind).await;
    }

    async fn run(&mut self, mut run: Run) {
        state::reset_counters();
        self.parser
            .start(self.sys_hz, run.trigger, run.limits.max_tx_bytes);
        let started = self.capture.start();
        if let Some((clock_hz, _)) = run.self_test {
            // From here to `enable` there is no await: the last abort and
            // clock checks are current when the outputs turn on.
            if ABORT.signaled() {
                // Aborted during the clock watch: never enable. The loop
                // below finishes with reason Aborted.
            } else if let Err(kind) = selftest::recheck_quiet(self.inputs.clk()) {
                self.capture.stop();
                defmt::warn!("self-test refused: {}", defmt::Debug2Format(&kind));
                return self.refuse(run.to_seq, kind).await;
            } else {
                self.generator.enable(clock_hz);
            }
        }
        let start_ns = state::device_time_ns(started);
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
        self.capture.stop();
        cx.stopped = true;
        let end = Instant::now() + FINAL_DRAIN_BUDGET;
        if self.drain(&mut cx, end).await != Drained::CaughtUp {
            self.report_loss(&mut cx, Loss::Unread).await;
        }
        self.parser.finish();
        self.drain(&mut cx, Instant::now() + DRAIN_BUDGET).await;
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

    /// Run events and sampler words through the parser and send what it
    /// produces, until caught up, `end`, an abort, or (once stopped) data
    /// loss. Then close a window whose deassert is the last event.
    async fn drain(&mut self, cx: &mut Cx, end: Instant) -> Drained {
        let mut steps = 0u32;
        loop {
            // Checking the clock costs a timer read; every 64 steps is
            // well under a millisecond apart.
            steps = steps.wrapping_add(1);
            if steps.is_multiple_of(64) && (ABORT.signaled() || Instant::now() >= end) {
                return Drained::Early;
            }
            match self.parser.poll() {
                Poll::NeedWord => match self.capture.next_word() {
                    Ok(Some((word, read_ns))) => self.parser.feed(word, read_ns),
                    Ok(None) => break,
                    Err(loss) => {
                        if !self.stream_loss(cx, loss).await {
                            return Drained::Early;
                        }
                    }
                },
                Poll::NeedEvent => self.capture.pull_events(self.parser),
                Poll::Desync(d) => {
                    defmt::warn!("capture desync: {}", d);
                    if !self.stream_loss(cx, Loss::Desync).await {
                        return Drained::Early;
                    }
                }
                Poll::Out(out) => self.send(cx, out).await,
            }
        }
        if let Some(loss) = self.capture.check_loss() {
            self.stream_loss(cx, loss).await;
            return Drained::Early;
        }
        // A window whose deassert is the last event: flush the sampler so
        // its last samples reach the ring, parse them, and close it if no
        // newer event arrived meanwhile.
        if !self.window_ending() {
            return Drained::CaughtUp;
        }
        self.capture.flush_sampler();
        loop {
            match self.parser.poll() {
                Poll::NeedWord => match self.capture.next_word() {
                    Ok(Some((word, read_ns))) => self.parser.feed(word, read_ns),
                    Ok(None) => break,
                    Err(loss) => {
                        self.stream_loss(cx, loss).await;
                        return Drained::Early;
                    }
                },
                Poll::NeedEvent => self.capture.pull_events(self.parser),
                Poll::Desync(_) => {
                    self.stream_loss(cx, Loss::Desync).await;
                    return Drained::Early;
                }
                Poll::Out(out) => self.send(cx, out).await,
            }
        }
        if self.window_ending() {
            self.parser.close_window();
            while let Poll::Out(out) = self.parser.poll() {
                self.send(cx, out).await;
            }
        }
        Drained::CaughtUp
    }

    /// Whether the open window's deassert is the newest event anywhere.
    fn window_ending(&mut self) -> bool {
        self.capture.pull_events(self.parser);
        !self.capture.events_waiting() && self.parser.window_ending()
    }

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
            Out::Transaction(header) => {
                // Past a limit, further transactions are not recorded.
                if cx.limit_reached() {
                    return;
                }
                let tx = self.tx;
                let ok = tx
                    .lock()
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

    /// Send a message; a frame the host did not take counts as an overflow.
    async fn send_msg(&mut self, cx: &mut Cx, msg: &DeviceMessage<'_>) {
        if !self.tx.lock().await.send(msg).await {
            cx.count_overflow();
        }
    }

    async fn send_record(&mut self, cx: &mut Cx, record: &RecordRef<'_>) {
        if !self.tx.lock().await.send_record(record).await {
            cx.count_overflow();
        }
    }

    /// Data lost from the sampler or event streams. While capturing,
    /// restart both streams together and report it. Returns whether the
    /// caller may keep draining (not once the capture has stopped).
    async fn stream_loss(&mut self, cx: &mut Cx, loss: Loss) -> bool {
        if cx.stopped {
            self.report_loss(cx, loss).await;
            return false;
        }
        let base_ns = self.capture.restart();
        self.parser.resync(base_ns);
        self.report_loss(cx, loss).await;
        true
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
