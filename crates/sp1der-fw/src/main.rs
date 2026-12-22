//! SP1der analyzer firmware for the RP2350 (Raspberry Pi Pico 2).
//!
//! **Skeleton.** It builds and its parts fit together, but none of it has
//! run on hardware yet: M1 validates it on a bare Pico 2 with the self-test
//! jumpers. See `README.md` in this crate for the design, pins and limits.
//!
//! - [`pins`]: the GPIO assignment.
//! - [`capture`]: PIO0, the DMA ring buffer and the event queue.
//! - [`selftest`]: the self-test safety checks and the generator on PIO1.
//! - [`fault`]: panic and fault handlers that make the outputs safe first.
//! - [`engine`]: runs `Arm` and `SelfTest`.
//! - [`usb`]: the USB device and the command loop.
//!
//! The PIO programs, the stream parser, the EXI assumptions and the
//! self-test traffic are hardware-independent and live in `sp1der-capture`
//! (`crates/sp1der-capture`), where `cargo test` checks them on the host.

#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]

mod capture;
mod engine;
mod fault;
mod pins;
mod selftest;
mod state;
mod usb;

use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_rp::interrupt::{InterruptExt, Priority};
use embassy_rp::peripherals::{PIO0, PIO1, USB};
use embassy_rp::pio::{self, Pio};
use embassy_rp::{bind_interrupts, clocks, interrupt};
use static_cell::StaticCell;

bind_interrupts!(struct Irqs {
    USBCTRL_IRQ => embassy_rp::usb::InterruptHandler<USB>;
    PIO0_IRQ_0 => pio::InterruptHandler<PIO0>;
    PIO1_IRQ_0 => pio::InterruptHandler<PIO1>;
    PIO0_IRQ_1 => capture::EventIrq;
    DMA_IRQ_1 => capture::LapIrq;
});

/// Picotool metadata.
#[unsafe(link_section = ".bi_entries")]
#[used]
pub static PICOTOOL_ENTRIES: [embassy_rp::binary_info::EntryAddr; 3] = [
    embassy_rp::binary_info::rp_program_name!(c"sp1der-fw"),
    embassy_rp::binary_info::rp_program_description!(c"SP1der EXI analyzer firmware"),
    embassy_rp::binary_info::rp_cargo_version!(),
];

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // Fault on stack overflow (MSPLIM) instead of corrupting the statics.
    if embassy_rp::install_core0_stack_guard().is_err() {
        defmt::warn!("stack guard not installed");
    }
    let p = embassy_rp::init(Default::default());
    let sys_hz = clocks::clk_sys_freq();
    defmt::info!("sp1der-fw {} at {} Hz", usb::FIRMWARE_VERSION, sys_hz);

    let (inputs, generator_pins) = pins::take!(p);

    // Every PIO object is moved into a task that never ends, and `main`
    // never returns: embassy-rp 0.10 stalls the executor when several
    // `Pio` instances are dropped after `main` returns (embassy#6015).
    let Pio {
        common, sm0, sm1, ..
    } = Pio::new(p.PIO0, Irqs);
    let capture = capture::Capture::new(common, sm0, sm1, (p.DMA_CH0, p.DMA_CH1));
    let Pio { common, sm0, .. } = Pio::new(p.PIO1, Irqs);
    let generator = selftest::Generator::new(common, sm0, generator_pins, sys_hz);

    for irq in [interrupt::DMA_IRQ_1, interrupt::PIO0_IRQ_1] {
        irq.set_priority(Priority::P1);
        irq.unpend();
        // SAFETY: both handlers are bound above and only touch their own
        // statics and registers.
        unsafe { irq.enable() };
    }

    static SERIAL: StaticCell<[u8; 16]> = StaticCell::new();
    let serial = serial_number(SERIAL.init([0; 16]));
    static INFO: StaticCell<usb::Info> = StaticCell::new();
    let info = INFO.init(usb::Info::new(serial, sys_hz));

    let driver = embassy_rp::usb::Driver::new(p.USB, Irqs);
    let (device, tx, ep_out) = usb::build(driver, serial);

    static PARSER: StaticCell<sp1der_capture::parser::Parser> = StaticCell::new();
    let engine = engine::Engine {
        capture,
        generator,
        inputs,
        parser: PARSER.init(sp1der_capture::parser::Parser::new()),
        pump: sp1der_capture::stream::Pump::new(),
        tx,
        sys_hz,
    };

    spawner.spawn(usb::device_task(device).expect("spawn usb device"));
    spawner.spawn(usb::command_task(ep_out, tx, info).expect("spawn command loop"));
    spawner.spawn(engine::task(engine).expect("spawn engine"));

    // Keep `main` alive (embassy#6015, above).
    core::future::pending::<()>().await;
}

/// The RP2350's unique chip ID in hex, the USB serial number. Empty if the
/// OTP cannot be read.
fn serial_number(buf: &'static mut [u8; 16]) -> &'static str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let Ok(id) = embassy_rp::otp::get_chipid() else {
        return "";
    };
    for (i, b) in buf.iter_mut().enumerate() {
        *b = HEX[((id >> (60 - 4 * i)) & 0xF) as usize];
    }
    core::str::from_utf8(buf).unwrap_or("")
}
