//! Loopback self-test: the safety checks and the EXI generator on PIO1.
//!
//! **Hard rule 1.** The generator drives only its own GPIOs
//! ([`pins::GEN_CLK`] and friends), never a capture input. Those GPIOs are
//! high impedance except between [`Generator::enable`] and
//! [`Generator::disable`], and the engine enables them only after
//! [`check_safe`] passed. They reach the capture inputs through the
//! self-test jumpers, which must never be fitted while the board is in a
//! console or a DUT is fitted and not held in reset.

use embassy_rp::gpio::{Input, Level};
use embassy_rp::peripherals::PIO1;
use embassy_rp::pio::{Common, Config, Direction, Pin, ShiftConfig, ShiftDirection, StateMachine};
use embassy_time::{Duration, Instant, with_deadline};
use fixed::FixedU32;
use fixed::types::extra::U8;
use sp1der_proto::{ArgField, DutSafety, ErrorKind, Refusal, SELF_TEST_WATCH_MS, SelfTestConfig};

use crate::{exi, pins, programs};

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
        // Polarity assumptions (crate::exi) live in the pads, as on the
        // capture side.
        clk.set_output_inversion(exi::INVERT_CLK);
        cs.set_output_inversion(exi::INVERT_CS);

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
    /// Only after [`check_safe`] passed.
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

/// The generated traffic. **Provisional:** the host must reproduce it from
/// the seed to check the capture, so it moves into a crate the host shares
/// when the host side of the self-test is written (M1).
///
/// Transaction `i`: 1 to 8 bytes (xorshift32), random DO and DI bytes,
/// clocked full duplex, `exi::MSB_FIRST` bit order.
pub struct Pattern {
    state: u32,
    remaining: u32,
    words: [u32; Self::MAX_WORDS],
    len: usize,
    pos: usize,
}

impl Pattern {
    const MAX_BYTES: u32 = 8;
    /// Header word plus 2 bits a bit time, 16 bit times a word.
    const MAX_WORDS: usize = 1 + (Self::MAX_BYTES as usize * 8 * 2).div_ceil(32);

    /// The traffic for `transactions` transactions from `seed`.
    pub fn new(seed: u32, transactions: u32) -> Self {
        Pattern {
            // xorshift32 must not start at 0.
            state: if seed == 0 { 0x9E37_79B9 } else { seed },
            remaining: transactions,
            words: [0; Self::MAX_WORDS],
            len: 0,
            pos: 0,
        }
    }

    fn next_random(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = x;
        x
    }

    /// The next word for the generator FIFO, or `None` when every
    /// transaction has been handed out.
    pub fn peek(&mut self) -> Option<u32> {
        if self.pos == self.len {
            if self.remaining == 0 {
                return None;
            }
            self.remaining -= 1;
            self.fill();
        }
        Some(self.words[self.pos])
    }

    /// Consume the word [`Pattern::peek`] returned.
    pub fn advance(&mut self) {
        self.pos += 1;
    }

    fn fill(&mut self) {
        let bytes = 1 + self.next_random() % Self::MAX_BYTES;
        let bits = bytes * 8;
        self.words = [0; Self::MAX_WORDS];
        self.words[0] = bits - 1;
        let mut bit = 0usize;
        for _ in 0..bytes {
            let r = self.next_random();
            let (dout, din) = (r as u8, (r >> 8) as u8);
            for i in 0..8 {
                let group =
                    u32::from(exi::wire_bit(dout, i)) | (u32::from(exi::wire_bit(din, i)) << 1);
                self.words[1 + bit / 16] |= group << (2 * (bit % 16));
                bit += 1;
            }
        }
        self.len = 1 + (bits as usize * 2).div_ceil(32);
        self.pos = 0;
    }
}
