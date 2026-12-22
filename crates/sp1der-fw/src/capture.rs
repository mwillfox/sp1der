//! Protocol capture hardware: PIO0 runs the sampler (SM0) and the CS
//! watcher (SM1); DMA drains the sampler into a ring buffer; an interrupt
//! drains the watcher into an event queue. [`Capture`] implements
//! [`Streams`], so `sp1der_capture::stream::Pump` drives the parser from it.
//!
//! **Ring buffer.** DMA channel 0 copies sampler words into [`RING`]
//! (256 KiB) and chains to channel 1, which writes the ring's start address
//! back into channel 0's write-address trigger register, so channel 0
//! starts the next lap at once. (The DMA's own address wrapping only
//! covers rings up to 32 KiB.) Each lap raises `DMA_IRQ_1`, which counts
//! laps, so the writer's position is exact even when the CPU falls behind.
//! The DMA never waits for the reader: [`Capture::next_word`] refuses a
//! word the writer has lapped, before and after reading it, so an overrun
//! is always reported.
//!
//! **Events.** The CS watcher's RX FIFO raises `PIO0_IRQ_1` when it is not
//! empty; the handler moves each word, stamped with the device clock, into
//! [`EVENTS`] (16,384 events, 128 KiB). The parser takes events only when
//! it needs them, so they wait here, in step with the words in the ring.
//!
//! **Loss, where it happens.** Each kind of loss is reported at the first
//! word or event it may affect, so no record built from damaged data goes
//! out before the overflow record:
//! - a ring overrun at the overwritten word ([`Capture::next_word`]);
//! - a sampler stall at the first word written after the last clean stall
//!   check: the check runs whenever the reader reaches the writer position
//!   it last saw, and that position is taken before the check;
//! - a full event queue, or a watcher stall, at the first missing event:
//!   the queue records the gap ([`EventQueue`]), and the event interrupt
//!   checks the watcher's stall flag before every word it moves.
//!
//! The engine then restarts both streams together ([`Capture::restart`])
//! and sends an overflow record. Loss is never silent, and the two streams
//! never stay out of step.

use core::sync::atomic::{AtomicU32, Ordering, compiler_fence};

use embassy_rp::Peri;
use embassy_rp::interrupt::typelevel::{DMA_IRQ_1, Handler, PIO0_IRQ_1};
use embassy_rp::pac;
use embassy_rp::pac::dma::vals::{DataSize, TransCountMode, TreqSel};
use embassy_rp::peripherals::{DMA_CH0, DMA_CH1, PIO0};
use embassy_rp::pio::{
    Common, Config, FifoJoin, PioBatch, ShiftConfig, ShiftDirection, StateMachine, StatusN,
    StatusSource,
};
use embassy_time::Instant;
use sp1der_capture::events::EventQueue;
use sp1der_capture::parser::{CsEvent, SettlePoint};
use sp1der_capture::programs;
use sp1der_capture::stream::{Loss, Streams};

use crate::pins;

/// Ring buffer size in 32-bit words: 256 KiB.
pub const RING_WORDS: usize = 64 * 1024;

/// Event queue size: enough for windows averaging 32 samples (4 bytes)
/// when the ring is full.
pub const EVENT_LEN: usize = 16 * 1024;

/// Capture buffering reported in `DeviceInfo`: the sample ring plus the
/// event queue.
pub const BUFFER_BYTES: u32 = (RING_WORDS * 4 + EVENT_LEN * 8) as u32;

/// The capture ring. Atomics, so the CPU reads words the DMA writes
/// without `unsafe`; the DMA bypasses them.
static RING: [AtomicU32; RING_WORDS] = [const { AtomicU32::new(0) }; RING_WORDS];

/// The ring's start address, read by DMA channel 1 at the end of each lap.
static RING_START: AtomicU32 = AtomicU32::new(0);

/// Completed DMA laps of the ring.
static LAPS: AtomicU32 = AtomicU32::new(0);

/// DMA channels of the ring. The panic path stops them too.
pub const DATA_CH: usize = 0;
/// See [`DATA_CH`].
pub const CTRL_CH: usize = 1;
const SAMPLER_SM: usize = 0;
const WATCHER_SM: usize = 1;

/// Polls of a FIFO or the DMA before giving up (hard rule 6). Each is a
/// register read, so this is tens of microseconds at most.
const SPIN_LIMIT: u32 = 1000;

/// `DMA_IRQ_1`: counts ring laps.
pub struct LapIrq;

impl Handler<DMA_IRQ_1> for LapIrq {
    unsafe fn on_interrupt() {
        let ints = pac::DMA.ints(1).read();
        pac::DMA.ints(1).write_value(ints);
        if ints & (1 << DATA_CH) != 0 {
            LAPS.fetch_add(1, Ordering::Release);
        }
    }
}

/// CS watcher events waiting for the parser, stamped with the low 32 bits
/// of the device clock in microseconds.
pub static EVENTS: EventQueue<EVENT_LEN> = EventQueue::new();

/// `PIO0_IRQ_1`: moves CS watcher events into [`EVENTS`].
pub struct EventIrq;

impl Handler<PIO0_IRQ_1> for EventIrq {
    unsafe fn on_interrupt() {
        let pio = pac::PIO0;
        while pio.fstat().read().rxempty() & (1 << WATCHER_SM) == 0 {
            // A stall means the watcher missed edges while its FIFO was
            // full. The words still in the FIFO may be from before it, but
            // the gap goes before them: early is safe, late is not.
            if pio.fdebug().read().rxstall() & (1 << WATCHER_SM) != 0 {
                pio.fdebug().write(|w| w.set_rxstall(1 << WATCHER_SM));
                EVENTS.mark_stall();
            }
            let word = pio.rxf(WATCHER_SM).read();
            EVENTS.push(word, Instant::now().as_micros() as u32);
        }
    }
}

/// The protocol capture hardware.
pub struct Capture {
    _common: Common<'static, PIO0>,
    sampler: StateMachine<'static, PIO0, 0>,
    watcher: StateMachine<'static, PIO0, 1>,
    _dma: (Peri<'static, DMA_CH0>, Peri<'static, DMA_CH1>),
    /// Where the programs start.
    origins: (u8, u8),
    /// Words the DMA has written in this segment.
    writer: u64,
    /// Words the parser has read in this segment.
    reader: u64,
    /// Words before this were written before a clean sampler stall check.
    clean_until: u64,
    /// The state machines are stopped: a loss drops what is left instead
    /// of restarting.
    stopped: bool,
    /// When the capture's state machines first started.
    first_start: Instant,
    /// When they last (re)started: the start of this segment.
    segment_start: Instant,
}

impl Capture {
    /// Load the programs and configure the state machines and DMA. Nothing
    /// runs until [`Capture::start`].
    pub fn new(
        mut common: Common<'static, PIO0>,
        mut sampler: StateMachine<'static, PIO0, 0>,
        mut watcher: StateMachine<'static, PIO0, 1>,
        dma: (Peri<'static, DMA_CH0>, Peri<'static, DMA_CH1>),
    ) -> Self {
        let sampler_prog = common.load_program(&programs::sampler());
        let mut cfg = Config::default();
        cfg.use_program(&sampler_prog, &[]);
        input_pins(&mut cfg, pins::CLK, pins::CLK);
        cfg.status_sel = StatusSource::Irq;
        cfg.status_n = StatusN::This(programs::WINDOW_FLAG);
        cfg.shift_in = ShiftConfig {
            threshold: 32,
            direction: ShiftDirection::Right,
            auto_fill: true,
        };
        cfg.fifo_join = FifoJoin::RxOnly;
        sampler.set_config(&cfg);

        let watcher_prog = common.load_program(&programs::cs_watcher());
        let mut cfg = Config::default();
        cfg.use_program(&watcher_prog, &[]);
        input_pins(&mut cfg, pins::CLK, pins::CS);
        cfg.status_sel = StatusSource::Irq;
        cfg.status_n = StatusN::This(programs::WINDOW_FLAG);
        cfg.shift_in = ShiftConfig {
            threshold: 32,
            direction: ShiftDirection::Left,
            auto_fill: true,
        };
        cfg.fifo_join = FifoJoin::RxOnly;
        watcher.set_config(&cfg);

        // The watcher's RX FIFO interrupts on PIO0_IRQ_1; laps on DMA_IRQ_1.
        pac::PIO0.irqs(1).inte().write(|w| w.set_sm1_rxnempty(true));
        pac::DMA.inte(1).write_value(1 << DATA_CH);

        let now = Instant::now();
        Capture {
            _common: common,
            origins: (sampler_prog.origin, watcher_prog.origin),
            sampler,
            watcher,
            _dma: dma,
            writer: 0,
            reader: 0,
            clean_until: 0,
            stopped: true,
            first_start: now,
            segment_start: now,
        }
    }

    /// Start a capture: both state machines and the DMA, with empty
    /// buffers. Returns the instant they started, the capture's start on
    /// the device clock.
    pub fn start(&mut self) -> Instant {
        self.stopped = false;
        self.first_start = self.start_segment();
        self.first_start
    }

    /// Restart both streams together after data loss: stop everything,
    /// drop every unread word and event, and start again. Returns the new
    /// segment's start in nanoseconds since the capture started, for
    /// `Parser::resync`.
    pub fn restart(&mut self) -> u64 {
        let at = self.start_segment();
        (at - self.first_start).as_micros() * 1000
    }

    fn start_segment(&mut self) -> Instant {
        self.halt();
        stop_dma();
        self.sampler.clear_fifos();
        self.watcher.clear_fifos();
        self.sampler.restart();
        self.watcher.restart();
        let (origin_s, origin_w) = self.origins;
        // SAFETY: both state machines are stopped; a jump to their
        // program's first instruction (which sets up X and Y) is a valid
        // state.
        unsafe {
            self.sampler.exec_jmp(origin_s);
            self.watcher.exec_jmp(origin_w);
        }
        clear_window_flag();
        clear_stalls();
        EVENTS.clear();

        LAPS.store(0, Ordering::Release);
        pac::DMA.ints(1).write_value(1 << DATA_CH);
        self.writer = 0;
        self.reader = 0;
        self.clean_until = 0;
        start_dma();

        let mut batch = PioBatch::new();
        batch.set_enable(&mut self.sampler, true);
        batch.set_enable(&mut self.watcher, true);
        self.segment_start = Instant::now();
        batch.execute();
        self.segment_start
    }

    /// Stop the state machines and push the sampler's partial word into
    /// the ring. The DMA keeps running, so later flushes still reach the
    /// ring, and words already there stay readable. Call
    /// [`Capture::release`] when the final drain is done.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.halt();
        self.flush_sampler();
    }

    /// Stop the ring DMA after the final drain.
    pub fn release(&mut self) {
        stop_dma();
    }

    fn halt(&mut self) {
        let mut batch = PioBatch::new();
        batch.set_enable(&mut self.sampler, false);
        batch.set_enable(&mut self.watcher, false);
        batch.execute();
    }

    /// When the capture's state machines first started.
    pub fn started(&self) -> Instant {
        self.first_start
    }

    /// Nanoseconds from the capture's start to `at`.
    pub fn since_start_ns(&self, at: Instant) -> u64 {
        (at - self.first_start).as_micros() * 1000
    }

    /// Push the sampler's partly filled ISR now, and wait (bounded) until
    /// the DMA has moved it into the ring. Safe at any point of the
    /// program, running or halted: every nibble is shifted in by one
    /// instruction. Returns whether the FIFO emptied. Does nothing and
    /// returns `false` if CS reads asserted while the state machines run
    /// (see [`push_if_quiet`]).
    fn flush_sampler(&mut self) -> bool {
        if !push_if_quiet(self.stopped) {
            return false;
        }
        for _ in 0..SPIN_LIMIT {
            if self.sampler.rx().empty() {
                // The DMA has read the word; give its write a moment.
                cortex_m::asm::delay(32);
                return true;
            }
        }
        false
    }

    /// Captured bytes waiting in the ring, for `GetStatus`.
    fn report_level(&mut self) {
        let writer = self.update_writer();
        crate::state::BUFFER_USED.store(
            (writer.saturating_sub(self.reader) * 4).min(u64::from(u32::MAX)) as u32,
            Ordering::Relaxed,
        );
    }

    /// The writer's position, never ahead of the truth. Bounded: a lap
    /// that keeps racing the reads leaves the last (lower) estimate, which
    /// only delays an overrun report to the next call.
    fn update_writer(&mut self) -> u64 {
        let start = RING_START.load(Ordering::Relaxed);
        let ring = RING_WORDS as u64;
        for _ in 0..4 {
            // Read in this order so the result can only fall short, never
            // overshoot (which would report a false overrun):
            // - `pending`: a finished lap whose interrupt has not run yet.
            //   Read before the address, so a pending lap means the address
            //   is already past it.
            // - The address is at the end of the ring for a few cycles
            //   after a lap, until channel 1 rewrites it; that position
            //   counts as the start of the next lap.
            // - `pending` again after the address: a lap that finished in
            //   between would leave a wrapped address without its lap
            //   (a lap short), so read again.
            let laps = LAPS.load(Ordering::Acquire);
            let pending = lap_pending();
            let addr = pac::DMA.ch(DATA_CH).write_addr().read();
            if pending != lap_pending() || laps != LAPS.load(Ordering::Acquire) {
                continue; // A lap ended in between: read again.
            }
            let index = u64::from(addr.wrapping_sub(start) / 4).min(ring) % ring;
            let writer = (u64::from(laps) + u64::from(pending)) * ring + index;
            self.writer = self.writer.max(writer);
            break;
        }
        self.writer
    }
}

impl Streams for Capture {
    /// The next unread sampler word and when it was read (nanoseconds since
    /// the segment started), `Ok(None)` if the reader caught up, or the
    /// loss: `RingOverrun` if the DMA overwrote it, `FifoStall` if the
    /// sampler stalled since the last clean check.
    fn next_word(&mut self) -> Result<Option<(u32, u64)>, Loss> {
        let ring = RING_WORDS as u64;
        if self.reader >= self.clean_until {
            // The position first, then the stall flag: if the flag is
            // still clear, every word before that position predates any
            // stall.
            let writer = self.update_writer();
            if take_sampler_stall() {
                return Err(Loss::FifoStall);
            }
            self.clean_until = writer;
            if self.reader >= writer {
                return Ok(None);
            }
        }
        // The word at index i is overwritten once the writer passes i + R.
        if self.writer > self.reader + ring {
            return Err(Loss::RingOverrun);
        }
        compiler_fence(Ordering::Acquire);
        let word = RING[(self.reader % ring) as usize].load(Ordering::Relaxed);
        compiler_fence(Ordering::Acquire);
        // Check again: the DMA may have overwritten it while it was read.
        if self.update_writer() > self.reader + ring {
            return Err(Loss::RingOverrun);
        }
        self.reader += 1;
        let read_ns = (Instant::now() - self.segment_start).as_micros() * 1000;
        Ok(Some((word, read_ns)))
    }

    fn peek_event(&mut self) -> Result<Option<CsEvent>, Loss> {
        let Some((word, stamp)) = EVENTS.peek()? else {
            return Ok(None);
        };
        // Widen the 32-bit stamp: events wait milliseconds, not hours.
        let now_us = Instant::now().as_micros();
        let age_us = u64::from((now_us as u32).wrapping_sub(stamp));
        let read_ns = now_us
            .saturating_sub(age_us)
            .saturating_sub(self.segment_start.as_micros())
            .saturating_mul(1000);
        Ok(Some(CsEvent::decode(word, read_ns)))
    }

    fn pop_event(&mut self) {
        EVENTS.pop();
    }

    fn events_waiting(&self) -> bool {
        !EVENTS.is_empty()
    }

    fn newest_is_deassert(&self) -> Option<bool> {
        EVENTS.newest_is_deassert()
    }

    fn has_unread(&self) -> bool {
        // `writer` is the last estimate; a newer word only makes this true
        // later, which is safe for `Pump::abandon`.
        self.reader < self.writer || !EVENTS.is_empty()
    }

    /// A stall or event gap not reached yet. Also updates the buffer level
    /// for `GetStatus`.
    fn check_loss(&mut self) -> Option<Loss> {
        self.report_level();
        if take_sampler_stall() {
            return Some(Loss::FifoStall);
        }
        EVENTS.has_gap()
    }

    /// Flush the sampler twice, reading its program counter in between.
    ///
    /// - **Only between windows.** A `push noblock` executed by the CPU
    ///   takes one of the sampler's cycles. In a 27 MHz burst that can
    ///   make its next `wait 0` a cycle late and cost it an edge, silently.
    ///   So while the state machines run, each flush happens only if CS
    ///   reads deasserted right before it, with interrupts masked from the
    ///   read to the flush ([`push_if_quiet`]), and the pump asks only
    ///   once the open window's deassert has arrived. A window that
    ///   asserts in that gap (5 instructions, about 7 to 10 system clocks
    ///   in the release build) can still lose an edge; M1 measures it.
    /// - **Exact.** The second flush must push an empty word: then no
    ///   sample was taken between the two, and the program counter says
    ///   whether the sampler is waiting to mark a window. Events are
    ///   counted before the first flush, so every sample before them is in
    ///   the ring; if any event arrived meanwhile (the count changed, or
    ///   one is still in the watcher's FIFO), the sample it goes with may
    ///   have been flushed without it, so there is no settle point.
    fn settle_point(&mut self) -> Option<SettlePoint> {
        let events = EVENTS.len();
        if !self.flush_sampler() {
            return None;
        }
        let first = self.update_writer();
        let pc = pac::PIO0.sm(SAMPLER_SM).addr().read().addr();
        if !self.flush_sampler() {
            return None;
        }
        let end = self.update_writer();
        let quiet = end == first + 1
            && RING[(first % RING_WORDS as u64) as usize].load(Ordering::Relaxed) == 0;
        let watcher_idle = pac::PIO0.fstat().read().rxempty() & (1 << WATCHER_SM) != 0;
        if !quiet || !watcher_idle || EVENTS.len() != events {
            return None;
        }
        let marker_pending = programs::sampler_marker_pending(pc.wrapping_sub(self.origins.0))?;
        Some(SettlePoint {
            events,
            words: u32::try_from(end.saturating_sub(self.reader)).unwrap_or(u32::MAX),
            marker_pending,
        })
    }

    /// While capturing, restart both streams. Once stopped, drop every
    /// unread word and event instead, so the same loss is not met again.
    fn recover(&mut self) -> u64 {
        if !self.stopped {
            return self.restart();
        }
        self.reader = self.update_writer();
        self.clean_until = self.reader;
        self.watcher.clear_fifos();
        clear_stalls();
        EVENTS.clear();
        self.since_start_ns(Instant::now())
    }
}

/// Set the `IN` base and `JMP` pin of a configuration to capture inputs.
///
/// The capture inputs are SIO inputs, not PIO pins (see [`crate::pins`]),
/// so the safe setters, which take PIO pins, do not apply.
fn input_pins(cfg: &mut Config<'static, PIO0>, in_base: u8, jmp_pin: u8) {
    let mut p = cfg.get_pins();
    p.in_base = in_base;
    let mut e = cfg.get_exec();
    e.jmp_pin = jmp_pin;
    // SAFETY: only the input-side fields change. `IN`, `WAIT` and `JMP PIN`
    // read GPIO inputs and cannot drive a pin; these programs have no
    // `OUT`, `SET` or side-set, so no pin is ever driven (hard rule 1).
    unsafe {
        cfg.set_pins(p);
        cfg.set_exec(e);
    }
}

/// Execute `push noblock` on the sampler, unless the state machines run
/// (`!stopped`) and CS reads asserted. Returns whether it executed.
///
/// The executed instruction takes one of the sampler's cycles, which a
/// 27 MHz burst cannot spare (see `programs::sampler`). So CS is read and
/// the instruction written with interrupts masked and nothing else in
/// between: no interrupt (the event interrupt that a CS assert raises,
/// say) can widen the gap between the read and the write. A window whose
/// CS assert reaches the input inside that gap can still have the push
/// land in its first edges; the README gives the gap in system clocks.
///
/// The CS input is read from SIO after the pad's inversion
/// (`exi::INVERT_CS`), as the PIO sees it: 1 is asserted. `push noblock`
/// only moves the ISR to the RX FIFO (or drops it if the FIFO is full,
/// which sets the stall flag the stall check reports as data loss); it
/// does not change the program flow, so it is safe at any point of the
/// program.
#[inline(never)]
fn push_if_quiet(stopped: bool) -> bool {
    cortex_m::interrupt::free(|_| {
        if !stopped && pac::SIO.gpio_in(0).read() & (1 << pins::CS) != 0 {
            return false;
        }
        pac::PIO0
            .sm(SAMPLER_SM)
            .instr()
            .write(|w| w.set_instr(programs::PUSH_NOBLOCK));
        true
    })
}

fn lap_pending() -> bool {
    pac::DMA.ints(1).read() & (1 << DATA_CH) != 0
}

fn clear_window_flag() {
    pac::PIO0
        .irq()
        .write(|w| w.set_irq(1 << programs::WINDOW_FLAG));
}

fn clear_stalls() {
    let mask = (1 << SAMPLER_SM) | (1 << WATCHER_SM);
    pac::PIO0.fdebug().write(|w| w.set_rxstall(mask));
}

/// Read and clear the sampler's stall flag. (The event interrupt owns the
/// watcher's.)
fn take_sampler_stall() -> bool {
    let bit = 1 << SAMPLER_SM;
    let stalled = pac::PIO0.fdebug().read().rxstall() & bit != 0;
    if stalled {
        pac::PIO0.fdebug().write(|w| w.set_rxstall(bit));
    }
    stalled
}

fn start_dma() {
    let data = pac::DMA.ch(DATA_CH);
    let ctrl = pac::DMA.ch(CTRL_CH);
    let start = RING.as_ptr() as u32;
    RING_START.store(start, Ordering::Release);

    data.read_addr()
        .write_value(pac::PIO0.rxf(SAMPLER_SM).as_ptr() as u32);
    data.write_addr().write_value(start);
    data.trans_count().write(|w| {
        w.set_mode(TransCountMode::NORMAL);
        w.set_count(RING_WORDS as u32);
    });

    // Channel 1: one word, RING_START -> channel 0's write address trigger.
    ctrl.read_addr()
        .write_value(core::ptr::from_ref(&RING_START) as u32);
    ctrl.write_addr()
        .write_value(data.al2_write_addr_trig().as_ptr() as u32);
    ctrl.trans_count().write(|w| {
        w.set_mode(TransCountMode::NORMAL);
        w.set_count(1);
    });
    let mut c = pac::dma::regs::CtrlTrig(0);
    c.set_en(true);
    c.set_data_size(DataSize::SIZE_WORD);
    c.set_treq_sel(TreqSel::PERMANENT);
    c.set_chain_to(CTRL_CH as u8); // chaining to itself means no chain
    c.set_irq_quiet(true);
    ctrl.al1_ctrl().write_value(c.0);

    compiler_fence(Ordering::SeqCst);
    data.ctrl_trig().write(|w| {
        w.set_en(true);
        w.set_data_size(DataSize::SIZE_WORD);
        w.set_incr_read(false);
        w.set_incr_write(true);
        w.set_treq_sel(TreqSel::PIO0_RX0);
        w.set_chain_to(CTRL_CH as u8);
    });
}

/// Stop both ring channels. Also used by the panic and fault path, so it
/// only writes registers, and its wait for the abort is bounded.
pub fn stop_dma() {
    for ch in [DATA_CH, CTRL_CH] {
        // Clear EN first, so an abort does not chain or restart.
        let mut c = pac::DMA.ch(ch).ctrl_trig().read();
        c.set_en(false);
        pac::DMA.ch(ch).al1_ctrl().write_value(c.0);
    }
    pac::DMA
        .chan_abort()
        .write(|w| w.set_chan_abort((1 << DATA_CH) | (1 << CTRL_CH)));
    for _ in 0..SPIN_LIMIT {
        if pac::DMA.chan_abort().read().chan_abort() == 0 {
            break;
        }
    }
}
