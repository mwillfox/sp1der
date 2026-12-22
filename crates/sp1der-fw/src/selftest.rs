//! Loopback self-test: the safety checks and the EXI generator on PIO1.
//!
//! **Hard rule 1.** The generator drives only its own GPIOs
//! ([`pins::GEN_CLK`] and friends), never a capture input. Those GPIOs are
//! high impedance except between [`Generator::enable`] and
//! [`Generator::disable`], and the engine enables them only after
//! [`check_safe`] passed and, with no await in between, [`recheck_quiet`]
//! found CLK still idle and no abort pending. They reach the capture inputs through the
//! self-test jumpers, which must never be fitted while the board is in a
//! console or a DUT is fitted and not held in reset.

use embassy_rp::gpio::{Input, Level, Pull};
use embassy_rp::peripherals::PIO1;
use embassy_rp::pio::{
    Common, Config, Direction, FifoJoin, Pin, ShiftConfig, ShiftDirection, StateMachine,
};
use embassy_time::{Duration, Instant, with_deadline};
use fixed::FixedU32;
use fixed::types::extra::U8;
use sp1der_proto::{ArgField, DutSafety, ErrorKind, Refusal, SELF_TEST_WATCH_MS, SelfTestConfig};

use sp1der_capture::{exi, programs};

use crate::pins;

/// How long the firmware watches CLK for EXI clock activity before it
/// enables the generator: the protocol's minimum, `SELF_TEST_WATCH_MS`.
pub const WATCH_MS: u32 = 100;

const _: () = assert!(WATCH_MS >= SELF_TEST_WATCH_MS);

/// The clock check stops counting here: any edge refuses the test, and
/// counting a fast clock edge by edge would only load the CPU. The count
/// is also a lower bound, since edges between interrupts are not seen.
const MAX_COUNTED_EDGES: u32 = 1000;

/// The safety checks of `docs/usb-protocol.md`, `SelfTest`, as far as this
/// hardware can make them. `Err` is the refusal to send; the generator
/// must not start.
///
/// - **Clock activity:** watches CLK for [`WATCH_MS`] and refuses on any
///   edge.
/// - **Console power:** not sensed on a bare Pico 2
///   ([`Refusal::CONSOLE_POWERED`] stays reserved), so the host must have
///   the operator confirm the board is not in a console.
/// - **DUT:** a bare Pico 2 cannot sense the DUT supply or hold a DUT in
///   reset. "No DUT fitted" is taken on the operator's word; "hold the DUT
///   in reset" is refused.
pub async fn check_safe(cfg: &SelfTestConfig, clk: &mut Input<'static>) -> Result<(), ErrorKind> {
    if cfg.dut == DutSafety::HoldDutInReset {
        return Err(ErrorKind::SelfTestRefused {
            reason: Refusal::DUT_RESET_UNAVAILABLE,
            detail: 0,
        });
    }
    let deadline = Instant::now() + Duration::from_millis(u64::from(WATCH_MS));
    let mut edges = 0u32;
    while edges < MAX_COUNTED_EDGES {
        match with_deadline(deadline, clk.wait_for_any_edge()).await {
            Ok(()) => edges += 1,
            Err(_) => break,
        }
    }
    if edges > 0 {
        return Err(ErrorKind::SelfTestRefused {
            reason: Refusal::CLOCK_ACTIVITY,
            detail: edges,
        });
    }
    Ok(())
}

/// How long [`recheck_quiet`] busy-waits on CLK.
const RECHECK_US: u64 = 2_000;

/// Watch CLK once more, synchronously, right before the generator is
/// enabled: the [`check_safe`] watch ended an unbounded time earlier (the
/// engine awaited in between). Polls the pin level in a busy loop for
/// [`RECHECK_US`] and refuses on any change. The caller enables the
/// generator right after, with no await in between.
pub fn recheck_quiet(clk: &Input<'static>) -> Result<(), ErrorKind> {
    let first = clk.is_high();
    let end = Instant::now() + Duration::from_micros(RECHECK_US);
    let mut changes = 0u32;
    let mut level = first;
    while Instant::now() < end && changes < MAX_COUNTED_EDGES {
        let now = clk.is_high();
        if now != level {
            changes += 1;
            level = now;
        }
    }
    if changes > 0 {
        return Err(ErrorKind::SelfTestRefused {
            reason: Refusal::CLOCK_ACTIVITY,
            detail: changes,
        });
    }
    Ok(())
}

/// The generator state machine (PIO1 SM0) and its pins.
pub struct Generator {
    _common: Common<'static, PIO1>,
    sm: StateMachine<'static, PIO1, 0>,
    cfg: Config<'static, PIO1>,
    pins: [Pin<'static, PIO1>; 4],
    sys_hz: u32,
}

impl Generator {
    /// Load the program and configure the state machine. The pins stay
    /// high impedance.
    pub fn new(
        mut common: Common<'static, PIO1>,
        mut sm: StateMachine<'static, PIO1, 0>,
        gen_pins: pins::GeneratorPins,
        sys_hz: u32,
    ) -> Self {
        let mut clk = common.make_pio_pin(gen_pins.clk);
        let dout = common.make_pio_pin(gen_pins.dout);
        let din = common.make_pio_pin(gen_pins.din);
        let mut cs = common.make_pio_pin(gen_pins.cs);
        // Polarity assumptions (sp1der_capture::exi) live in the pads, as
        // on the capture side.
        clk.set_output_inversion(exi::INVERT_CLK);
        cs.set_output_inversion(exi::INVERT_CS);
        // While high impedance, pull CLK to its idle level and CS to
        // deasserted. With the self-test jumpers fitted, a floating
        // generator CLK would otherwise toggle the capture CLK input and
        // make the clock check refuse. These GPIOs are never console-facing.
        clk.set_pull(if exi::INVERT_CLK {
            Pull::Up
        } else {
            Pull::Down
        });
        cs.set_pull(if exi::INVERT_CS { Pull::Up } else { Pull::Down });

        let prog = common.load_program(&programs::generator());
        let mut cfg = Config::default();
        cfg.use_program(&prog, &[&clk]);
        cfg.set_set_pins(&[&cs]);
        cfg.set_out_pins(&[&dout, &din]);
        cfg.shift_out = ShiftConfig {
            threshold: 32,
            direction: ShiftDirection::Right,
            auto_fill: true,
        };
        // 8 words of TX FIFO: more than one transaction per feed.
        cfg.fifo_join = FifoJoin::TxOnly;
        sm.set_config(&cfg);
        // High impedance until a test runs.
        sm.set_pin_dirs(Direction::In, &[&clk, &dout, &din, &cs]);
        Generator {
            _common: common,
            sm,
            cfg,
            pins: [clk, dout, din, cs],
            sys_hz,
        }
    }

    /// Check a requested generator clock: one bit takes two state machine
    /// cycles, and the divider runs from 1 to 65536.
    pub fn check_clock(&self, clock_hz: u32) -> Result<(), ArgField> {
        let max = self.sys_hz / 2;
        let min = self.sys_hz.div_ceil(2 * 65_536);
        if clock_hz == 0 || clock_hz > max || clock_hz < min {
            return Err(ArgField::CLOCK);
        }
        Ok(())
    }

    /// Drive the idle levels, enable the outputs and start the state
    /// machine at `clock_hz` (checked with [`Generator::check_clock`]).
    /// Only after [`check_safe`] and [`recheck_quiet`] passed.
    pub fn enable(&mut self, clock_hz: u32) {
        // div = sys / (2 * clock), 16.8 fixed point.
        let div_bits = (u64::from(self.sys_hz) << 8) / (2 * u64::from(clock_hz));
        self.cfg.clock_divider =
            FixedU32::<U8>::from_bits(div_bits.clamp(1 << 8, 65_536 << 8) as u32);
        self.sm.set_config(&self.cfg);
        self.sm.clear_fifos();
        self.sm.restart();
        let [clk, dout, din, cs] = &self.pins;
        self.sm.set_pins(Level::Low, &[clk, dout, din, cs]);
        self.sm.set_pin_dirs(Direction::Out, &[clk, dout, din, cs]);
        self.sm.set_enable(true);
    }

    /// Queue one word for the generator if its FIFO has room.
    pub fn try_push(&mut self, word: u32) -> bool {
        self.sm.tx().try_push(word)
    }

    /// Whether the generator has sent everything it was given.
    pub fn idle(&mut self) -> bool {
        self.sm.tx().empty() && self.sm.tx().stalled()
    }

    /// Stop the state machine and release the pins (high impedance).
    pub fn disable(&mut self) {
        self.sm.set_enable(false);
        let [clk, dout, din, cs] = &self.pins;
        self.sm.set_pin_dirs(Direction::In, &[clk, dout, din, cs]);
        self.sm.clear_fifos();
    }
}
