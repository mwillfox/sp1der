//! Panic and fault handling: put the outputs in a safe state first.
//!
//! A panic or fault must not leave the self-test generator driving its
//! GPIOs (hard rule 1): PIO1 would keep running after the core stops. So
//! every panic and the `HardFault` handler first stop PIO1, force the
//! generator GPIOs' output enable off, and stop the ring DMA, using plain
//! register writes. Then the panic is logged over defmt and the core halts
//! in `HardFault`, where probe-rs reports it.
//!
//! Limit: this cleanup does not run after a stack overflow. The overflow
//! faults through the stack limit (MSPLIM); the `HardFault` handler's
//! prologue (`push {r7, lr}`) then faults again on the same limit, and the
//! core locks up with PIO1 and its outputs as they were. Tracked in #19;
//! M1 should check whether the RP2350's watchdog or lockup
//! reset can cover it.

use core::panic::PanicInfo;

use embassy_rp::pac;
use embassy_rp::pac::io::vals::Oeover;

use crate::{capture, pins};

/// Stop the generator and release its GPIOs; stop the ring DMA. Register
/// writes only, so it is safe from any context.
pub fn safe_state() {
    // Disable every PIO1 state machine (the generator).
    pac::PIO1.ctrl().write(|w| w.set_sm_enable(0));
    // Output enable off on the generator GPIOs, whatever PIO1 last did.
    for gpio in [pins::GEN_CLK, pins::GEN_DO, pins::GEN_DI, pins::GEN_CS] {
        pac::IO_BANK0
            .gpio(usize::from(gpio))
            .ctrl()
            .modify(|w| w.set_oeover(Oeover::DISABLE));
    }
    capture::stop_dma();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    safe_state();
    defmt::error!("panic: {}", defmt::Display2Format(info));
    cortex_m::asm::udf()
}

#[defmt::panic_handler]
fn defmt_panic() -> ! {
    cortex_m::interrupt::disable();
    safe_state();
    cortex_m::asm::udf()
}

#[cortex_m_rt::exception]
unsafe fn HardFault(_frame: &cortex_m_rt::ExceptionFrame) -> ! {
    safe_state();
    loop {
        // Halts here under a debugger; without one the core locks up, with
        // the outputs already safe.
        cortex_m::asm::bkpt();
    }
}
