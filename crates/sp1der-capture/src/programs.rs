//! The PIO programs. **Drafts:** they assemble and load, but have not run on
//! hardware yet. M1 validates them with the loopback self-test.
//!
//! They are built with `pio::Assembler` rather than `pio_asm!`, because they
//! use RP2350 additions the `pio` 0.3 parser does not know (`wait jmppin`,
//! `mov x, status` on an IRQ flag). Each builder shows the program in
//! pioasm syntax.
//!
//! None of them depends on a pin number or on an EXI polarity: pins come
//! from the state machine configuration (`IN` base, `JMP` pin, side-set,
//! `SET` and `OUT` bases), and polarities from pad inversion ([`crate::exi`]).
//! Inside the PIO, CS reads 1 while asserted and the sampling edge of CLK is
//! rising.

use pio::{
    Assembler, InSource, IrqIndexMode, JmpCondition, MovDestination, MovOperation, MovSource,
    OutDestination, Program, RP2040_MAX_PROGRAM_SIZE, SetDestination, SideSet, WaitSource,
};

/// Program size limit of one PIO block (32 instructions on the RP2350 too).
pub const MAX: usize = RP2040_MAX_PROGRAM_SIZE;

/// PIO IRQ flag that the CS watcher raises when a chip select window
/// starts and the sampler clears once it has marked it. Flags 4 to 7 are
/// internal to the PIO block and never interrupt the CPU.
pub const WINDOW_FLAG: u8 = 4;

/// The sampler's marker nibble: bit 0 (the CLK bit) is 0, so it is never a
/// sample, and it is not 0, so it is never padding.
pub const MARKER: u8 = 0b0010;

/// Protocol capture: the **sampler**.
///
/// On each sampling edge of CLK it shifts in one 4-bit sample: CLK, DO, DI
/// and CS (`IN` base = CLK). CLK was just seen high, so bit 0 is 1 in every
/// sample; the sampler's other nibbles (padding 0000 and the marker 0010)
/// have bit 0 clear. A sample whose CLK bit reads 0 came too late after the
/// edge and is lost as padding: M1 measures the margin.
///
/// **Window markers.** After each sample it checks whether the CS watcher
/// has flagged a new chip select window. If so, the next loop takes its
/// sample, then shifts in [`MARKER`] and clears the flag. So the marker
/// follows the second sample after the flag was seen, and the window's first
/// sample is normally the second sample before the marker. The parser holds
/// two samples back for this.
///
/// **Timing.** Every path runs at most 3 instructions between the edge
/// that ends a `wait 1` and the next `wait 0`. The marker work is split
/// across two loops instead of being done in one. So at 150 MHz the
/// `wait 0` always comes while CLK is still low, at clock rates up to about
/// 30 MHz: the low half of a 27 MHz period runs from 2.8 to 5.6 system
/// clocks after the edge, and the `wait 0` issues 4 to 5 clocks after it.
///
/// ISR shifts right with autopush at 32 bits, so a word holds 8 nibbles,
/// oldest in bits 0 to 3. A partial word pushed early (by the CPU's
/// `push noblock` when a window ends) has padding nibbles in its low bits.
///
/// Configuration: `IN` base = CLK, `JMP` pin = CLK, status = IRQ flag
/// [`WINDOW_FLAG`], RX FIFO joined, DMA drains it.
///
/// ```text
///     set y, 0b0010          ; marker nibble
/// .wrap_target
/// sample:
///     wait 0 jmppin          ; CLK at the non-sampling level
///     wait 1 jmppin          ; sampling edge
///     in pins, 4             ; CLK DO DI CS
///     mov x, status          ; all ones while the window flag is set
///     jmp !x sample
///     wait 0 jmppin          ; flagged: one more sample, then the marker
///     wait 1 jmppin
///     in pins, 4
///     in y, 4                ; marker
///     irq clear 4
/// .wrap
/// ```
pub fn sampler() -> Program<MAX> {
    let mut a = Assembler::<MAX>::new();
    let mut sample = a.label();
    let mut wrap_target = a.label();
    let mut wrap_source = a.label();
    a.set(SetDestination::Y, MARKER);
    a.bind(&mut wrap_target);
    a.bind(&mut sample);
    a.wait(0, WaitSource::JMPPIN, 0, false);
    a.wait(1, WaitSource::JMPPIN, 0, false);
    a.r#in(InSource::PINS, 4);
    a.mov(MovDestination::X, MovOperation::None, MovSource::STATUS);
    a.jmp(JmpCondition::XIsZero, &mut sample);
    a.wait(0, WaitSource::JMPPIN, 0, false);
    a.wait(1, WaitSource::JMPPIN, 0, false);
    a.r#in(InSource::PINS, 4);
    a.r#in(InSource::Y, 4);
    a.irq(true, false, WINDOW_FLAG, IrqIndexMode::DIRECT);
    // The wrap source label goes after the last instruction.
    a.bind(&mut wrap_source);
    a.assemble_with_wrap(wrap_source, wrap_target)
}

/// Whether the sampler owes a marker, from its program counter (as an
/// offset from the program's origin), for a settle point
/// ([`crate::parser::SettlePoint`]). Only meaningful when it took no sample
/// around the reading: then it rests at one of its `wait`s, or, if halted,
/// wherever it stopped.
///
/// - Offsets 6 to 8 (the flagged path's waits, and its `in` if halted
///   there): it saw the window flag on its newest sample and owes the
///   marker after the next one.
/// - Offsets 0 to 2 (start, the main loop's waits) and 10 (the marker is
///   already in the ISR): nothing owed.
/// - Elsewhere (only if halted mid-path): unknown, `None`.
pub const fn sampler_marker_pending(offset: u8) -> Option<bool> {
    match offset {
        0..=2 | 10 => Some(false),
        6..=8 => Some(true),
        _ => None,
    }
}

/// Cycles of the CS watcher's loops, one count of X each.
pub const WATCH_LOOP_CYCLES: u32 = 3;

/// Cycles the CS watcher spends handling an assert edge without counting.
pub const WATCH_ASSERT_EXTRA_CYCLES: u32 = 2;

/// Cycles the CS watcher spends handling a deassert edge without counting.
pub const WATCH_DEASSERT_EXTRA_CYCLES: u32 = 7;

/// Bits of X in a CS watcher event word.
pub const WATCH_COUNT_BITS: u32 = 30;

/// Protocol capture: the **CS watcher**.
///
/// Counts X down once every [`WATCH_LOOP_CYCLES`] system clocks, as a
/// timestamp, and pushes one word per CS edge: X's low 30 bits in bits 31
/// to 2, then the empty bit (bit 1) and the kind (bit 0: 0 assert, 1
/// deassert). On assert it pushes first and then raises [`WINDOW_FLAG`],
/// so the event is queued before the sampler can mark the window. On
/// deassert, a flag still raised means no clock edge came in the window:
/// the empty bit is set and the flag cleared.
///
/// Configuration: `JMP` pin = CS, status = IRQ flag [`WINDOW_FLAG`], ISR
/// shifts left with autopush at 32 bits, RX FIFO joined, the CPU drains it.
///
/// ```text
///     set x, 0
/// idle:                      ; 3 cycles a count
///     jmp x-- idle_check
/// idle_check:
///     jmp pin assert
///     jmp idle
/// assert:
///     in x, 30
///     in null, 2             ; kind 0, not empty: push
///     irq set 4
/// busy:                      ; 3 cycles a count
///     jmp x-- busy_check
/// busy_check:
///     jmp pin busy [1]
///     mov y, status          ; all ones if no sample took the flag
///     irq clear 4
///     in x, 30
///     in y, 1                ; empty bit
///     set y, 1
///     in y, 1                ; kind 1: push
///     jmp idle
/// ```
pub fn cs_watcher() -> Program<MAX> {
    let mut a = Assembler::<MAX>::new();
    let mut idle = a.label();
    let mut idle_check = a.label();
    let mut assert = a.label();
    let mut busy = a.label();
    let mut busy_check = a.label();
    a.set(SetDestination::X, 0);
    a.bind(&mut idle);
    a.jmp(JmpCondition::XDecNonZero, &mut idle_check);
    a.bind(&mut idle_check);
    a.jmp(JmpCondition::PinHigh, &mut assert);
    a.jmp(JmpCondition::Always, &mut idle);
    a.bind(&mut assert);
    a.r#in(InSource::X, WATCH_COUNT_BITS as u8);
    a.r#in(InSource::NULL, 2);
    a.irq(false, false, WINDOW_FLAG, IrqIndexMode::DIRECT);
    a.bind(&mut busy);
    a.jmp(JmpCondition::XDecNonZero, &mut busy_check);
    a.bind(&mut busy_check);
    a.jmp_with_delay(JmpCondition::PinHigh, &mut busy, 1);
    a.mov(MovDestination::Y, MovOperation::None, MovSource::STATUS);
    a.irq(true, false, WINDOW_FLAG, IrqIndexMode::DIRECT);
    a.r#in(InSource::X, WATCH_COUNT_BITS as u8);
    a.r#in(InSource::Y, 1);
    a.set(SetDestination::Y, 1);
    a.r#in(InSource::Y, 1);
    a.jmp(JmpCondition::Always, &mut idle);
    a.assemble_program()
}

/// Self-test **generator**: a fake EXI master and device on the generator
/// GPIOs, driving CLK, CS, DO and DI together.
///
/// For each transaction the CPU writes the bit count minus 1, then the
/// bits as 2-bit groups (DO in the low bit, DI in the high bit), 16 groups
/// a word, first bit in the low bits. The program asserts CS, clocks the
/// bits out with DO and DI changing while CLK is low and steady across
/// the rising (sampling) edge, deasserts CS and holds it for a gap.
///
/// One bit takes 2 state machine cycles, so the EXI clock is half the
/// state machine clock. The first clock edge comes 9 state machine cycles
/// after CS asserts, at least as long as the CS watcher needs to flag the
/// window (see the limits in [`crate::parser`]).
///
/// Configuration: side-set (1 pin) = CLK, `SET` pin = CS, `OUT` pins =
/// DO, DI; OSR shifts right with autopull at 32 bits.
///
/// ```text
/// .side_set 1
/// .wrap_target
///     pull block       side 0
///     out x, 32        side 0
///     set pins, 1      side 0 [7]   ; assert CS, then 7 cycles of setup
/// bit:
///     out pins, 2      side 0       ; DO and DI change while CLK is low
///     jmp x-- bit      side 1       ; sampling edge
///     set pins, 0      side 0 [15]  ; deassert CS; gap
/// .wrap
/// ```
pub fn generator() -> Program<MAX> {
    let mut a = Assembler::<MAX>::new_with_side_set(SideSet::new(false, 1, false));
    let mut wrap_target = a.label();
    let mut wrap_source = a.label();
    let mut bit = a.label();
    a.bind(&mut wrap_target);
    a.pull_with_side_set(false, true, 0);
    a.out_with_side_set(OutDestination::X, 32, 0);
    a.set_with_delay_and_side_set(SetDestination::PINS, 1, 7, 0);
    a.bind(&mut bit);
    a.out_with_side_set(OutDestination::PINS, 2, 0);
    a.jmp_with_side_set(JmpCondition::XDecNonZero, &mut bit, 1);
    a.set_with_delay_and_side_set(SetDestination::PINS, 0, 15, 0);
    a.bind(&mut wrap_source);
    a.assemble_with_wrap(wrap_source, wrap_target)
}

/// `push noblock`, executed on the sampler by the CPU to flush a partly
/// filled ISR when a chip select window ends.
pub const PUSH_NOBLOCK: u16 = pio::InstructionOperands::PUSH {
    if_full: false,
    block: false,
}
.encode();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_fit_their_pio_blocks() {
        // PIO0 holds the sampler and the CS watcher; PIO1 the generator.
        assert!(sampler().code.len() + cs_watcher().code.len() <= MAX);
        assert!(generator().code.len() <= MAX);
    }

    #[test]
    fn sampler_wraps_to_its_first_wait() {
        let p = sampler();
        assert_eq!(p.wrap.target, 1);
        assert_eq!(usize::from(p.wrap.source), p.code.len() - 1);
        assert_eq!(p.version, pio::PioVersion::V1);
    }

    #[test]
    fn marker_pending_offsets_match_the_sampler() {
        let code = sampler().code;
        let is_wait = |i: usize| code[i] & 0xE000 == 0x2000;
        let is_in = |i: usize| code[i] & 0xE000 == 0x4000;
        // Main loop: wait 0, wait 1, then the sample.
        assert!(is_wait(1) && is_wait(2) && is_in(3));
        // Flagged path: wait 0, wait 1, the sample, the marker, irq clear.
        assert!(is_wait(6) && is_wait(7) && is_in(8) && is_in(9));
        assert_eq!(code[10] & 0xE000, 0xC000); // IRQ
        assert_eq!(code.len(), 11);
        for (offset, pending) in [(1, false), (2, false), (6, true), (7, true), (10, false)] {
            assert_eq!(sampler_marker_pending(offset), Some(pending));
        }
        for offset in [3, 4, 5, 9] {
            assert_eq!(sampler_marker_pending(offset), None);
        }
    }

    #[test]
    fn push_noblock_encoding() {
        assert_eq!(PUSH_NOBLOCK, 0x8000);
    }
}
