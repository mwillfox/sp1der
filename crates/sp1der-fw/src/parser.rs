//! Turns the protocol capture's two PIO streams into capture records.
//!
//! - The **sampler** stream: 32-bit words of 4-bit nibbles, oldest in the
//!   low bits (see [`programs::sampler`]). A nibble is a sample (bit 0 set:
//!   CLK, DO, DI, CS), padding (0000, from a partial word pushed early) or
//!   the window marker ([`programs::MARKER`]).
//! - The **CS watcher** events: one per CS assert or deassert, with a
//!   30-bit timestamp count (see [`programs::cs_watcher`]).
//!
//! A chip select window starts at a marker. The watcher raises the window
//! flag at the assert edge and the sampler checks it right after each
//! sample, so the marker normally follows the window's first sample: the
//! parser holds back one sample until it knows which window it belongs to.
//! Windows pair with assert events in order; a window with no clock edges
//! has no marker, and its deassert event says so (the empty bit).
//!
//! Known limits of this draft, to settle in M1 and M4:
//! - A window whose first clock edge comes within about 4 system clocks
//!   (27 ns at 150 MHz) of its assert edge gets its marker one sample late,
//!   and its first bit is put in the previous window.
//! - Clock edges with CS deasserted (other devices on the shared lines) are
//!   counted and dropped; transactions framed by clock gaps
//!   (`ChipSelect::NONE`) are not produced yet.
//! - A transaction whose bit count is not a multiple of 8 has its last byte
//!   padded with zero bits.
//!
//! This module has no hardware dependencies, so it can move into a
//! host-testable crate when the firmware gets tests.
//!
//! [`programs::sampler`]: crate::programs::sampler
//! [`programs::cs_watcher`]: crate::programs::cs_watcher
//! [`programs::MARKER`]: crate::programs::MARKER

use heapless::Deque;
use sp1der_proto::{EdgeRecord, RecordRef, Signal, TransactionHeader, tx_flags};

use crate::exi;
use crate::programs::{
    MARKER, WATCH_ASSERT_EXTRA_CYCLES, WATCH_COUNT_BITS, WATCH_DEASSERT_EXTRA_CYCLES,
    WATCH_LOOP_CYCLES,
};

/// Bytes stored per direction of one transaction. Longer transactions are
/// truncated (flagged). 16 KiB covers the largest EXI DMA blocks expected,
/// with room to spare; the protocol allows up to `MAX_RECORD_BODY`.
pub const TX_BYTES: usize = 16 * 1024;

/// CS watcher events buffered in the parser.
const EVENTS: usize = 64;

/// One CS watcher event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, defmt::Format)]
pub struct CsEvent {
    /// Low 30 bits of the watcher's down-counter.
    pub count: u32,
    /// Deassert edge (else assert).
    pub deassert: bool,
    /// Deassert of a window in which no clock edge was sampled.
    pub empty: bool,
    /// Device time when the CPU read the event, in nanoseconds since the
    /// capture's state machines started. Resolves counter wraps.
    pub read_ns: u64,
}

impl CsEvent {
    /// Decode a watcher word read at `read_ns`.
    pub fn decode(word: u32, read_ns: u64) -> Self {
        CsEvent {
            count: word >> 2,
            empty: word & 0b10 != 0,
            deassert: word & 0b01 != 0,
            read_ns,
        }
    }
}

/// What the parser produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    /// The CS falling trigger fired at this time (nanoseconds since the
    /// state machines started). Only with [`TriggerMode::CsAssert`].
    Triggered(u64),
    /// An edge record.
    Edge(EdgeRecord),
    /// A transaction. Its bytes are borrowed with [`Parser::transaction`]
    /// until the next call to [`Parser::poll`].
    Transaction(TransactionHeader),
}

/// Why [`Parser::poll`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Poll {
    /// A record to send.
    Out(Out),
    /// The current sampler word is used up: call [`Parser::feed`].
    NeedWord,
    /// A marker arrived before its assert event: read the CS watcher.
    NeedEvent,
}

/// When the capture's time 0 is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerMode {
    /// When the state machines started.
    Immediate,
    /// At the first CS assert after they started.
    CsAssert,
}

/// Error and drop counters, for logs and for M1.
#[derive(Debug, Clone, Copy, Default, defmt::Format)]
pub struct Counters {
    /// Samples taken with CS deasserted.
    pub idle_samples: u32,
    /// CS-asserted samples outside any window (before the trigger, or in a
    /// window that was in progress when the capture started).
    pub orphan_samples: u32,
    /// Nibbles that are neither a sample, padding nor a marker: a sample
    /// taken after CLK had already left the sampling level.
    pub late_samples: u32,
    /// Markers with no assert event to pair with.
    pub unpaired_markers: u32,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    start_ns: u64,
    /// Started before the capture: drop it.
    dropped: bool,
}

/// The protocol capture parser. One per capture; see the module docs.
pub struct Parser {
    sys_hz: u64,
    trigger: TriggerMode,
    /// Time 0 of the capture, in nanoseconds since the state machines
    /// started; `None` until the trigger fires.
    t0_ns: Option<u64>,
    max_tx_bytes: usize,
    extra_cycles: u64,
    events: Deque<CsEvent, EVENTS>,
    word: u32,
    nibbles_left: u8,
    held: Option<(bool, bool)>,
    open: Option<Window>,
    start_pending: Option<Option<(bool, bool)>>,
    queue: Deque<Out, 8>,
    clear_on_poll: bool,
    out: [u8; TX_BYTES],
    inp: [u8; TX_BYTES],
    bits: usize,
    truncated: bool,
    /// Error and drop counters.
    pub counters: Counters,
}

impl Parser {
    /// An idle parser. Call [`Parser::start`] for each capture.
    pub const fn new() -> Self {
        Parser {
            sys_hz: 1,
            trigger: TriggerMode::Immediate,
            t0_ns: Some(0),
            max_tx_bytes: TX_BYTES,
            extra_cycles: 0,
            events: Deque::new(),
            word: 0,
            nibbles_left: 0,
            held: None,
            open: None,
            start_pending: None,
            queue: Deque::new(),
            clear_on_poll: false,
            out: [0; TX_BYTES],
            inp: [0; TX_BYTES],
            bits: 0,
            truncated: false,
            counters: Counters {
                idle_samples: 0,
                orphan_samples: 0,
                late_samples: 0,
                unpaired_markers: 0,
            },
        }
    }

    /// Reset for a new capture. `max_tx_bytes` is the per-direction limit
    /// from the arm command (0: no limit beyond [`TX_BYTES`]).
    pub fn start(&mut self, sys_hz: u32, trigger: TriggerMode, max_tx_bytes: u32) {
        self.sys_hz = u64::from(sys_hz.max(1));
        self.trigger = trigger;
        self.t0_ns = match trigger {
            TriggerMode::Immediate => Some(0),
            TriggerMode::CsAssert => None,
        };
        self.max_tx_bytes = match max_tx_bytes {
            0 => TX_BYTES,
            n => TX_BYTES.min(n as usize),
        };
        self.extra_cycles = 0;
        self.events.clear();
        self.word = 0;
        self.nibbles_left = 0;
        self.held = None;
        self.open = None;
        self.start_pending = None;
        self.queue.clear();
        self.clear_on_poll = false;
        self.clear_bytes();
        self.counters = Counters::default();
    }

    /// Whether CS watcher events are queued.
    pub fn has_events(&self) -> bool {
        !self.events.is_empty()
    }

    /// Capture time (since the trigger) of a moment `ns` nanoseconds after
    /// the state machines started, or `None` before the trigger.
    pub fn capture_time_ns(&self, ns: u64) -> Option<u64> {
        self.t0_ns.map(|t0| ns.saturating_sub(t0))
    }

    /// Queue a CS watcher event. Returns `false` (and drops it) when the
    /// queue is full, which the caller reports as an overflow.
    pub fn push_event(&mut self, e: CsEvent) -> bool {
        self.events.push_back(e).is_ok()
    }

    /// Whether a window is open and its deassert event is the only event
    /// queued, so it can be closed once the sampler is flushed.
    pub fn window_ending(&self) -> bool {
        self.open.is_some()
            && self.start_pending.is_none()
            && self.events.len() == 1
            && self.events.front().is_some_and(|e| e.deassert)
    }

    /// Give the parser the next sampler word. Only call it after
    /// [`Poll::NeedWord`].
    pub fn feed(&mut self, word: u32) {
        self.word = word;
        self.nibbles_left = 8;
    }

    /// Drop all state after data loss: the open window, the held sample
    /// and queued events. Parsing resumes at the next marker.
    pub fn resync(&mut self) {
        self.events.clear();
        self.nibbles_left = 0;
        self.held = None;
        self.open = None;
        self.start_pending = None;
        self.clear_bytes();
    }

    /// The transaction just returned by [`Poll::Out`]`(`[`Out::Transaction`]`)`.
    pub fn transaction(&self, header: TransactionHeader) -> RecordRef<'_> {
        let len = self.bits.div_ceil(8).min(self.max_tx_bytes);
        RecordRef::Transaction {
            header,
            out: &self.out[..len],
            inp: &self.inp[..len],
        }
    }

    /// Run until there is a record to send or more input is needed.
    pub fn poll(&mut self) -> Poll {
        if self.clear_on_poll {
            self.clear_on_poll = false;
            self.clear_bytes();
        }
        loop {
            if let Some(out) = self.queue.pop_front() {
                if matches!(out, Out::Transaction(_)) {
                    self.clear_on_poll = true;
                }
                return Poll::Out(out);
            }
            if let Some(held) = self.start_pending {
                if !self.start_window(held) {
                    return Poll::NeedEvent;
                }
                continue;
            }
            if self.nibbles_left == 0 {
                return Poll::NeedWord;
            }
            let nibble = (self.word & 0xF) as u8;
            self.word >>= 4;
            self.nibbles_left -= 1;
            self.nibble(nibble);
        }
    }

    /// Close the open window at its deassert event, after the caller
    /// flushed the sampler and fed every word up to the flush (see
    /// [`Parser::window_ending`]).
    pub fn close_window(&mut self) {
        if let Some(held) = self.held.take() {
            self.commit(held);
        }
        self.finish_window();
        if let Some(e) = self.events.pop_front() {
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
        }
    }

    /// End of capture: close the open window, if any, with what it has.
    pub fn finish(&mut self) {
        if let Some(held) = self.held.take() {
            self.commit(held);
        }
        self.finish_window();
    }

    fn nibble(&mut self, nibble: u8) {
        if nibble & 1 != 0 {
            let dout = nibble & 0b0010 != 0;
            let din = nibble & 0b0100 != 0;
            let cs = nibble & 0b1000 != 0;
            if let Some(held) = self.held.take() {
                self.commit(held);
            }
            if cs {
                self.held = Some((dout, din));
            } else {
                self.counters.idle_samples += 1;
            }
        } else if nibble == MARKER {
            self.start_pending = Some(self.held.take());
        } else if nibble != 0 {
            self.counters.late_samples += 1;
        }
    }

    /// Start the window a marker announced. Returns `false` if its assert
    /// event has not been read yet.
    fn start_window(&mut self, held: Option<(bool, bool)>) -> bool {
        // Close the window before it first: the next window's bytes go in
        // the same buffers, so its transaction must be sent first.
        if self.open.is_some() {
            self.finish_window();
            return true;
        }
        let Some(e) = self.events.pop_front() else {
            self.counters.unpaired_markers += 1;
            return false;
        };
        if e.deassert {
            // The end of an earlier window.
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
            return true;
        }
        let raw = self.take_ns(e);
        let dropped = started_before_capture(e);
        let triggered = !dropped && self.try_trigger(raw);
        if let Some(next) = self.events.front().copied()
            && next.deassert
            && next.empty
        {
            // A window with no clock edges; this marker is for a later one.
            self.events.pop_front();
            let end = self.take_ns(next);
            if let (true, Some(t0)) = (triggered, self.t0_ns) {
                let start = raw.saturating_sub(t0);
                self.edge_at(start, exi::CS_ASSERT_EDGE);
                self.tx_out(start, 0);
                self.edge_at(end.saturating_sub(t0), exi::CS_DEASSERT_EDGE);
            }
            return true;
        }
        // This marker's window.
        self.start_pending = None;
        let start = raw.saturating_sub(self.t0_ns.unwrap_or(raw));
        if triggered {
            self.edge_at(start, exi::CS_ASSERT_EDGE);
        }
        // A window in progress when the capture started, or before the
        // trigger, is not recorded and not counted as lost.
        self.open = Some(Window {
            start_ns: start,
            dropped: !triggered,
        });
        if let Some(h) = held {
            self.commit(h);
        }
        true
    }

    /// Fire the CS assert trigger at `raw` (nanoseconds since the state
    /// machines started) if it has not fired. Returns whether the capture
    /// is triggered.
    fn try_trigger(&mut self, raw: u64) -> bool {
        if self.t0_ns.is_some() {
            return true;
        }
        if self.trigger != TriggerMode::CsAssert {
            return false;
        }
        self.t0_ns = Some(raw);
        let _ = self.queue.push_back(Out::Triggered(raw));
        true
    }

    fn finish_window(&mut self) {
        if let Some(w) = self.open.take() {
            if !w.dropped {
                self.tx_out(w.start_ns, self.bits);
            } else {
                self.clear_bytes();
            }
        }
    }

    fn commit(&mut self, (dout, din): (bool, bool)) {
        match self.open {
            Some(Window { dropped: false, .. }) => {}
            Some(_) => return,
            None => {
                self.counters.orphan_samples += 1;
                return;
            }
        }
        let byte = self.bits / 8;
        if byte >= self.max_tx_bytes {
            self.truncated = true;
            return;
        }
        let bit = (self.bits % 8) as u32;
        if bit == 0 {
            self.out[byte] = 0;
            self.inp[byte] = 0;
        }
        self.out[byte] = exi::put_wire_bit(self.out[byte], bit, dout);
        self.inp[byte] = exi::put_wire_bit(self.inp[byte], bit, din);
        self.bits += 1;
    }

    fn tx_out(&mut self, start_ns: u64, bits: usize) {
        let len = bits.div_ceil(8).min(self.max_tx_bytes) as u32;
        let header = TransactionHeader {
            timestamp_ns: start_ns,
            clock_hz: 0,
            cs: exi::SP1_CS,
            flags: if self.truncated {
                tx_flags::TRUNCATED
            } else {
                0
            },
            out_len: len,
            in_len: len,
        };
        let _ = self.queue.push_back(Out::Transaction(header));
    }

    fn edge_out(&mut self, e: CsEvent, edge: sp1der_proto::Edge) {
        let raw = self.take_ns(e);
        if let Some(t0) = self.t0_ns {
            self.edge_at(raw.saturating_sub(t0), edge);
        }
    }

    fn edge_at(&mut self, timestamp_ns: u64, edge: sp1der_proto::Edge) {
        let _ = self.queue.push_back(Out::Edge(EdgeRecord {
            timestamp_ns,
            signal: Signal::CS,
            edge,
        }));
    }

    fn clear_bytes(&mut self) {
        self.bits = 0;
        self.truncated = false;
    }

    /// Time of `e` in nanoseconds since the state machines started. Must
    /// be called once per event, in order: it adds the cycles the watcher
    /// spent on this event without counting.
    fn take_ns(&mut self, e: CsEvent) -> u64 {
        let ns = self.peek_ns(e);
        self.extra_cycles += u64::from(if e.deassert {
            WATCH_DEASSERT_EXTRA_CYCLES
        } else {
            WATCH_ASSERT_EXTRA_CYCLES
        });
        ns
    }

    /// Time of `e` without consuming it.
    fn peek_ns(&self, e: CsEvent) -> u64 {
        let period = 1u64 << WATCH_COUNT_BITS;
        let tick_ns =
            |ticks: u64| ticks * u64::from(WATCH_LOOP_CYCLES) * 1_000_000_000 / self.sys_hz;
        // Choose the wrap count that puts the event closest to the time
        // the CPU read it. Reads come within milliseconds, the counter
        // wraps every 21 s at 150 MHz.
        let fine = u64::from(ticks_mod(e.count));
        let read_ticks = e.read_ns * self.sys_hz / (u64::from(WATCH_LOOP_CYCLES) * 1_000_000_000);
        let wraps = (read_ticks + period / 2).saturating_sub(fine) / period;
        let ticks = wraps * period + fine;
        tick_ns(ticks) + self.extra_cycles * 1_000_000_000 / self.sys_hz
    }
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

/// A window open when the state machines started shows up as an assert
/// in the watcher's first loop.
fn started_before_capture(e: CsEvent) -> bool {
    ticks_mod(e.count) <= 1 && e.read_ns < 1_000_000
}

/// Ticks since the watcher started, modulo 2^30: X counts down from 0.
fn ticks_mod(count: u32) -> u32 {
    count.wrapping_neg() & ((1 << WATCH_COUNT_BITS) - 1)
}
