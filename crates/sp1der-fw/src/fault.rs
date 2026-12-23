//! Panic and fault handling: put the outputs in a safe state first.
//!
//! A panic or fault must not leave the self-test generator driving its
//! GPIOs (hard rule 1): PIO1 would keep running after the core stops. So
//! every panic and the `HardFault` handler first stop PIO1, force the
//! generator GPIOs' output enable off, and stop the ring DMA, using plain
//! register writes. Then the panic is logged over defmt and the core halts
//! in `HardFault`, where probe-rs reports it.
//!
//! **Stack overflow.** `main` sets the stack limit register (MSPLIM) to the
//! end of the statics, so an overflow faults instead of corrupting them.
//! The fault arrives with the stack pointer at (or just above) the limit,
//! so a handler written in Rust would fault again in its prologue (`push
//! {r7, lr}`), and a fault inside `HardFault` locks the core up with PIO1
//! still running. So `HardFault` is an assembly entry that touches no
//! stack before it has a good one:
//!
//! 1. It clears MSPLIM, so nothing below can trip the limit again.
//! 2. It switches the main stack to [`FAULT_STACK`], a static reserved for
//!    this, and sets MSPLIM to that stack's bottom, so even the cleanup
//!    cannot run into the statics.
//! 3. It calls [`fault_cleanup`] (Rust) with the faulting stack pointer in
//!    `r0`, for a debugger. That releases GPIO 10 to 13 and halts.
//!
//! This works whatever the stack was doing when the fault hit, because no
//! instruction before the switch reads or writes memory through SP. The
//! cleanup needs well under 256 bytes; [`FAULT_STACK`] has 1 KiB.
//!
//! `DefaultHandler`, where every other exception and every interrupt
//! without its own handler goes, is the same entry.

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

/// Size of [`FAULT_STACK`].
const FAULT_STACK_BYTES: usize = 1024;

/// The stack `HardFault` switches to (see the module docs). Only the
/// `HardFault` entry uses it, and only once: the handler never returns.
#[repr(C, align(8))]
struct FaultStack([u8; FAULT_STACK_BYTES]);

static mut FAULT_STACK: FaultStack = FaultStack([0; FAULT_STACK_BYTES]);

// The `HardFault` vector (cortex-m-rt links the symbol into the vector
// table and places `.HardFault.*` sections in `.text`). Defining it here,
// instead of with `#[exception]`, keeps the compiler from emitting a
// prologue that pushes onto the overflowed stack.
core::arch::global_asm!(
    ".section .HardFault.user, \"ax\"",
    ".global HardFault",
    ".type HardFault, %function",
    ".thumb_func",
    "HardFault:",
    // No stack limit: nothing below can fault on it.
    "    movs r1, #0",
    "    msr MSPLIM, r1",
    // The faulting stack pointer, for a debugger (and fault_cleanup's r0).
    "    mrs r0, MSP",
    // Switch to the fault stack, then limit it to itself.
    "    ldr r1, ={stack}",
    "    add r2, r1, #{size}",
    "    msr MSP, r2",
    "    msr MSPLIM, r1",
    "    bl {cleanup}",
    "    udf #0",
    ".size HardFault, . - HardFault",
    // Every exception and interrupt without a handler of its own (NMI,
    // MemManage, BusFault, UsageFault, SecureFault, an unbound interrupt)
    // goes to cortex-m-rt's `DefaultHandler`. Make that the same entry, so
    // any of them also releases the generator pins.
    ".global DefaultHandler",
    ".thumb_set DefaultHandler, HardFault",
    stack = sym FAULT_STACK,
    size = const FAULT_STACK_BYTES,
    cleanup = sym fault_cleanup,
);

/// The Rust half of `HardFault`, on [`FAULT_STACK`]. `_sp` is the stack
/// pointer when the fault was taken (its exception frame, unless the
/// fault was a stack overflow).
extern "C" fn fault_cleanup(_sp: u32) -> ! {
    safe_state();
    loop {
        // Halts here under a debugger; without one the core locks up, with
        // the outputs already safe.
        cortex_m::asm::bkpt();
    }
}
