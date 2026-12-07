//! The analyzer's GPIO assignment, in one place.
//!
//! The same assignment works on the SP1der board and on a loose Raspberry
//! Pi Pico 2 on the bench: the capture inputs and the self-test generator
//! outputs are plain GPIOs on the Pico 2's headers.
//!
//! | GPIO | Use | Direction |
//! | --- | --- | --- |
//! | 2 to 9 | Capture inputs: signal `n` ([`Signal`]) on GPIO `2 + n`: CLK, DO, DI, CS, INT, EXTIN, SPARE0, SPARE1 | Input only, always |
//! | 10 to 13 | Self-test generator: CLK, DO, DI, CS | High impedance except while a self-test runs |
//!
//! Signal `n` sits on GPIO `CAPTURE_BASE + n`, so one `in pins, 8` reads a
//! raw sample whose bit `n` is signal `n` (the raw record layout), and the
//! protocol capture reads CLK, DO, DI and CS with one `in pins, 4`.
//!
//! **Hard rule 1.** The capture GPIOs are claimed as SIO inputs and never
//! handed to a PIO block or any other function, so nothing in the RP2350
//! can drive them: the PIO reads them through `IN`, `WAIT` and `JMP PIN`,
//! which see every GPIO's input whatever its function. The generator uses
//! different GPIOs, which reach the capture inputs only through the
//! self-test jumpers (bench: wires with series resistors).
//!
//! On the SP1der board the DUT's SWD, UART, RESET and BOOT lines and the
//! power monitor's I2C bus get GPIOs here too, when those features land.

use embassy_rp::Peri;
use embassy_rp::gpio::{Input, Pin, Pull};
use sp1der_proto::{PinAssignment, Signal};

use sp1der_capture::exi;

/// Hardware name reported in `DeviceInfo`: a bare Pico 2 bench setup. The
/// SP1der board reports its name and revision once it exists.
pub const HARDWARE: &str = "pico2";

/// GPIO of capture signal 0 (CLK).
pub const CAPTURE_BASE: u8 = 2;

/// Number of capture inputs.
pub const CAPTURE_COUNT: usize = 8;

/// The GPIO that samples `signal`.
pub const fn capture_gpio(signal: Signal) -> u8 {
    CAPTURE_BASE + signal.0
}

/// GPIO of the CLK capture input.
pub const CLK: u8 = capture_gpio(Signal::CLK);
/// GPIO of the CS capture input.
pub const CS: u8 = capture_gpio(Signal::CS);

/// Self-test generator CLK output.
pub const GEN_CLK: u8 = 10;
/// Self-test generator DO output. DI must be the next GPIO (one `out pins, 2`).
pub const GEN_DO: u8 = 11;
/// Self-test generator DI output.
pub const GEN_DI: u8 = 12;
/// Self-test generator CS output.
pub const GEN_CS: u8 = 13;

/// The pin map reported in `DeviceInfo`: every capture input.
pub const PIN_MAP: [PinAssignment; CAPTURE_COUNT] = {
    let mut map = [PinAssignment {
        signal: Signal(0),
        gpio: 0,
    }; CAPTURE_COUNT];
    let mut n = 0;
    while n < CAPTURE_COUNT {
        let signal = Signal(n as u8);
        map[n] = PinAssignment {
            signal,
            gpio: capture_gpio(signal),
        };
        n += 1;
    }
    map
};

const _: () = {
    // The protocol capture reads CLK, DO, DI, CS with one `in pins, 4`.
    assert!(capture_gpio(Signal::DO) == CLK + 1);
    assert!(capture_gpio(Signal::DI) == CLK + 2);
    assert!(CS == CLK + 3);
    assert!(GEN_DI == GEN_DO + 1);
    // Generator outputs never overlap the capture inputs.
    assert!(GEN_CLK >= CAPTURE_BASE + CAPTURE_COUNT as u8);
    assert!(GEN_DO >= CAPTURE_BASE + CAPTURE_COUNT as u8);
    assert!(GEN_CS >= CAPTURE_BASE + CAPTURE_COUNT as u8);
};

/// The capture inputs, indexed by signal id.
pub struct CaptureInputs(pub [Input<'static>; CAPTURE_COUNT]);

impl CaptureInputs {
    /// The CLK input, for the self-test's clock activity check.
    pub fn clk(&mut self) -> &mut Input<'static> {
        &mut self.0[usize::from(Signal::CLK.0)]
    }
}

/// The generator's GPIOs, unconfigured. The self-test module turns them
/// into PIO pins and leaves them high impedance until a test runs.
pub struct GeneratorPins {
    /// CLK output.
    pub clk: Peri<'static, embassy_rp::peripherals::PIN_10>,
    /// DO output.
    pub dout: Peri<'static, embassy_rp::peripherals::PIN_11>,
    /// DI output.
    pub din: Peri<'static, embassy_rp::peripherals::PIN_12>,
    /// CS output.
    pub cs: Peri<'static, embassy_rp::peripherals::PIN_13>,
}

/// Claim the capture GPIOs as inputs, in signal order. Panics if a pin is
/// not the one this module assigns (a wiring mistake in [`take!`]).
pub fn capture_inputs(
    pins: [Peri<'static, embassy_rp::gpio::AnyPin>; CAPTURE_COUNT],
) -> CaptureInputs {
    let mut n = 0u8;
    CaptureInputs(pins.map(|pin| {
        let signal = Signal(n);
        n += 1;
        assert_eq!(pin.pin(), capture_gpio(signal), "capture pin out of order");
        // No pull: the tap buffer drives these on the board. On a loose
        // Pico 2 an unconnected input floats.
        let mut input = Input::new(pin, Pull::None);
        input.set_schmitt(true);
        if signal == Signal::CLK {
            input.set_inversion(exi::INVERT_CLK);
        } else if signal == Signal::CS {
            input.set_inversion(exi::INVERT_CS);
        }
        input
    }))
}

/// Check the generator pins against this module's assignment.
pub fn check_generator(pins: &GeneratorPins) {
    assert_eq!(pins.clk.pin(), GEN_CLK);
    assert_eq!(pins.dout.pin(), GEN_DO);
    assert_eq!(pins.din.pin(), GEN_DI);
    assert_eq!(pins.cs.pin(), GEN_CS);
}

/// Take the analyzer's pins out of `embassy_rp::Peripherals`:
/// `let (inputs, generator) = pins::take!(p);`
macro_rules! take {
    ($p:ident) => {{
        let inputs = $crate::pins::capture_inputs([
            $p.PIN_2.into(),
            $p.PIN_3.into(),
            $p.PIN_4.into(),
            $p.PIN_5.into(),
            $p.PIN_6.into(),
            $p.PIN_7.into(),
            $p.PIN_8.into(),
            $p.PIN_9.into(),
        ]);
        let generator = $crate::pins::GeneratorPins {
            clk: $p.PIN_10,
            dout: $p.PIN_11,
            din: $p.PIN_12,
            cs: $p.PIN_13,
        };
        $crate::pins::check_generator(&generator);
        (inputs, generator)
    }};
}
pub(crate) use take;
