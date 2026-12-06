//! State shared between the USB command task and the capture engine.

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::Instant;
use sp1der_proto::{ArmConfig, DeviceState, SelfTestConfig};

/// A command the engine runs. The command task has already moved the
/// device out of idle for it.
#[derive(Debug, Clone, Copy)]
pub enum Command {
    /// `Arm`, with the command's frame `seq`.
    Arm(u16, ArmConfig),
    /// `SelfTest`, with the command's frame `seq`.
    SelfTest(u16, SelfTestConfig),
}

/// Commands for the engine.
pub static COMMANDS: Channel<CriticalSectionRawMutex, Command, 1> = Channel::new();

/// Raised by `Abort` while a capture or self-test runs.
pub static ABORT: Signal<CriticalSectionRawMutex, ()> = Signal::new();

static STATE: AtomicU8 = AtomicU8::new(DeviceState::IDLE.0);

/// Transactions recorded since the last arm.
pub static TRANSACTIONS: AtomicU32 = AtomicU32::new(0);
/// Transactions lost to overflow since the last arm, where known.
pub static LOST: AtomicU32 = AtomicU32::new(0);
/// Overflow records sent since the last arm.
pub static OVERFLOWS: AtomicU32 = AtomicU32::new(0);
/// Captured bytes waiting in the ring buffer.
pub static BUFFER_USED: AtomicU32 = AtomicU32::new(0);

/// What the device is doing.
pub fn state() -> DeviceState {
    DeviceState(STATE.load(Ordering::Acquire))
}

/// Move from idle to `to`. Fails with the current state if not idle.
pub fn claim(to: DeviceState) -> Result<(), DeviceState> {
    STATE
        .compare_exchange(
            DeviceState::IDLE.0,
            to.0,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .map(|_| ())
        .map_err(DeviceState)
}

/// Set the state.
pub fn set(state: DeviceState) {
    STATE.store(state.0, Ordering::Release);
}

/// Reset the per-capture counters.
pub fn reset_counters() {
    for c in [&TRANSACTIONS, &LOST, &OVERFLOWS, &BUFFER_USED] {
        c.store(0, Ordering::Relaxed);
    }
}

/// The device clock: nanoseconds since the device powered on.
pub fn device_time_ns(at: Instant) -> u64 {
    at.as_micros() * 1000
}
