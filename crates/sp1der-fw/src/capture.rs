//! Protocol capture hardware: PIO0 runs the sampler (SM0) and the CS
//! watcher (SM1); DMA drains the sampler into a ring buffer; an interrupt
//! drains the watcher into an event queue.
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
//! **Loss.** A ring overrun, a full event queue, or a state machine stalled
//! on a full RX FIFO is data loss. The engine then restarts both streams
//! together ([`Capture::restart`]) and reports an overflow record. Loss is
//! never silent, and the two streams never stay out of step.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering, compiler_fence};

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
use sp1der_capture::parser::{CsEvent, Parser};
use sp1der_capture::programs;

use crate::pins;

/// Ring buffer size in 32-bit words: 256 KiB.
pub const RING_WORDS: usize = 64 * 1024;

/// Capture buffering reported in `DeviceInfo`: the sample ring plus the
/// event queue.
pub const BUFFER_BYTES: u32 = (RING_WORDS * 4 + EventQueue::LEN * 8) as u32;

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

/// CS watcher events, stamped with the low 32 bits of the device clock in
/// microseconds. Single producer (the interrupt), single consumer (the
/// engine task).
pub struct EventQueue {
    words: [AtomicU32; Self::LEN],
    stamps: [AtomicU32; Self::LEN],
    head: AtomicU32,
    tail: AtomicU32,
    overflow: AtomicBool,
}

impl EventQueue {
    /// Capacity: enough for windows averaging 32 samples (4 bytes) when the
    /// ring is full.
    pub const LEN: usize = 16 * 1024;

    const fn new() -> Self {
        EventQueue {
            words: [const { AtomicU32::new(0) }; Self::LEN],
            stamps: [const { AtomicU32::new(0) }; Self::LEN],
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            overflow: AtomicBool::new(false),
        }
    }

    fn push(&self, word: u32, stamp_us: u32) {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) as usize >= Self::LEN {
            self.overflow.store(true, Ordering::Release);
            return;
        }
        let i = head as usize % Self::LEN;
        self.words[i].store(word, Ordering::Relaxed);
        self.stamps[i].store(stamp_us, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }

    fn peek(&self) -> Option<(u32, u32)> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        let i = tail as usize % Self::LEN;
        Some((
            self.words[i].load(Ordering::Relaxed),
            self.stamps[i].load(Ordering::Relaxed),
        ))
    }

    fn pop(&self) {
        let tail = self.tail.load(Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
    }

    fn clear(&self) {
        self.tail
            .store(self.head.load(Ordering::Acquire), Ordering::Release);
        self.overflow.store(false, Ordering::Release);
    }
}

/// CS watcher events waiting for the parser.
pub static EVENTS: EventQueue = EventQueue::new();

/// `PIO0_IRQ_1`: moves CS watcher events into [`EVENTS`].
pub struct EventIrq;

impl Handler<PIO0_IRQ_1> for EventIrq {
    unsafe fn on_interrupt() {
        let pio = pac::PIO0;
        while pio.fstat().read().rxempty() & (1 << WATCHER_SM) == 0 {
            let word = pio.rxf(WATCHER_SM).read();
            EVENTS.push(word, Instant::now().as_micros() as u32);
        }
    }
}

/// Data loss the capture loop must report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum Loss {
    /// The DMA overwrote sampler words before they were read.
    RingOverrun,
    /// A state machine stalled on a full RX FIFO: samples or edges missed.
    FifoStall,
    /// The event queue was full.
    EventQueue,
    /// Sampler markers and CS events stopped pairing.
    Desync,
    /// The capture loop gave up on unread data (time budget at the end).
    Unread,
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
            first_start: now,
            segment_start: now,
        }
    }

    /// Start a capture: both state machines and the DMA, with empty
    /// buffers. Returns the instant they started, the capture's start on
    /// the device clock.
    pub fn start(&mut self) -> Instant {
        self.first_start = self.start_segment();
        self.first_start
    }

    /// Restart both streams together after data loss: stop everything,
    /// drop every unread word and event, and start again. Returns the new
    /// segment's start in nanoseconds since the capture started, for
    /// [`Parser::resync`].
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
        start_dma();

        let mut batch = PioBatch::new();
        batch.set_enable(&mut self.sampler, true);
        batch.set_enable(&mut self.watcher, true);
        self.segment_start = Instant::now();
        batch.execute();
        self.segment_start
    }

    /// Stop the state machines, push the sampler's partial word into the
    /// ring, and stop the DMA. Words already in the ring stay readable.
    pub fn stop(&mut self) {
        self.halt();
        self.flush_sampler();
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

    /// Push the sampler's partly filled ISR now, so the samples of a
    /// window that just ended reach the ring. Safe at any point of the
    /// program: every nibble is shifted in by one instruction.
    pub fn flush_sampler(&mut self) {
        // SAFETY: `push noblock` only moves the ISR to the RX FIFO (or
        // drops it if the FIFO is full, which the stall check reports as
        // data loss); it does not change the program flow.
        unsafe { self.sampler.exec_instr(programs::PUSH_NOBLOCK) };
        // The DMA empties the FIFO within a few cycles.
        for _ in 0..1000 {
            if self.sampler.rx().empty() {
                break;
            }
        }
    }

    /// Give the parser queued events until it is full. If none was
    /// waiting, tell it so: every event older than the last word read has
    /// already reached the queue (the event interrupt preempts the engine).
    pub fn pull_events(&mut self, parser: &mut Parser) {
        let now_us = Instant::now().as_micros();
        let segment_us = self.segment_start.as_micros();
        let mut any = false;
        while let Some((word, stamp)) = EVENTS.peek() {
            // Widen the 32-bit stamp: events wait milliseconds, not hours.
            let age_us = u64::from((now_us as u32).wrapping_sub(stamp));
            let read_ns = now_us
                .saturating_sub(age_us)
                .saturating_sub(segment_us)
                .saturating_mul(1000);
            if !parser.push_event(CsEvent::decode(word, read_ns)) {
                return;
            }
            EVENTS.pop();
            any = true;
        }
        if !any {
            parser.events_exhausted();
        }
    }

    /// Whether events are waiting in the queue.
    pub fn events_waiting(&self) -> bool {
        EVENTS.peek().is_some()
    }

    /// The next unread sampler word and when it was read (nanoseconds since
    /// the segment started), `Ok(None)` if the reader caught up, or
    /// `Err(Loss::RingOverrun)` if the DMA overwrote it.
    pub fn next_word(&mut self) -> Result<Option<(u32, u64)>, Loss> {
        let ring = RING_WORDS as u64;
        if self.reader >= self.writer && self.reader >= self.update_writer() {
            return Ok(None);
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

    /// Check for data loss outside the ring: a stalled state machine or a
    /// full event queue. Also updates the buffer level for `GetStatus`.
    pub fn check_loss(&mut self) -> Option<Loss> {
        let writer = self.update_writer();
        crate::state::BUFFER_USED.store(
            (writer.saturating_sub(self.reader) * 4).min(u64::from(u32::MAX)) as u32,
            Ordering::Relaxed,
        );
        if take_stalls() {
            return Some(Loss::FifoStall);
        }
        if EVENTS.overflow.load(Ordering::Acquire) {
            return Some(Loss::EventQueue);
        }
        None
    }

    fn update_writer(&mut self) -> u64 {
        let start = RING_START.load(Ordering::Relaxed);
        let ring = RING_WORDS as u64;
        loop {
            // Read in this order so the result can only fall short, never
            // overshoot (which would report a false overrun):
            // - `pending`: a finished lap whose interrupt has not run yet.
            //   Read before the address, so a pending lap means the address
            //   is already past it.
            // - The address is at the end of the ring for a few cycles
            //   after a lap, until channel 1 rewrites it; that position
            //   counts as the start of the next lap.
            // - A lap that finishes between the two reads is missed until
            //   the next call. Waiting is safe; overshooting is not.
            let laps = LAPS.load(Ordering::Acquire);
            let pending = pac::DMA.ints(1).read() & (1 << DATA_CH) != 0;
            let addr = pac::DMA.ch(DATA_CH).write_addr().read();
            if laps != LAPS.load(Ordering::Acquire) {
                continue; // The interrupt ran in between: read again.
            }
            let index = u64::from(addr.wrapping_sub(start) / 4).min(ring) % ring;
            let writer = (u64::from(laps) + u64::from(pending)) * ring + index;
            self.writer = self.writer.max(writer);
            return self.writer;
        }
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

fn clear_window_flag() {
    pac::PIO0
        .irq()
        .write(|w| w.set_irq(1 << programs::WINDOW_FLAG));
}

fn clear_stalls() {
    let mask = (1 << SAMPLER_SM) | (1 << WATCHER_SM);
    pac::PIO0.fdebug().write(|w| w.set_rxstall(mask));
}

fn take_stalls() -> bool {
    let mask = (1 << SAMPLER_SM) | (1 << WATCHER_SM);
    let stalled = pac::PIO0.fdebug().read().rxstall() & mask;
    if stalled != 0 {
        pac::PIO0.fdebug().write(|w| w.set_rxstall(stalled));
    }
    stalled != 0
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

/// Stop both ring channels. Also used by the panic path.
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
    while pac::DMA.chan_abort().read().chan_abort() != 0 {}
}
