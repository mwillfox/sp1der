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
//! flag at the assert edge; the sampler sees it after the window's first
//! sample and puts the marker after the second, so the parser holds back
//! two samples until it knows which window they belong to. Windows pair
//! with assert events in order; a window with no clock edges has no marker,
//! and its deassert event says so (the empty bit).
//!
//! The caller hands the parser events only when it asks ([`Poll::NeedEvent`]),
//! so events queue in the caller's storage, in step with the sampler
//! words, and never in the parser.
//!
//! **Consistency checks.** Pairing by order can slip if a marker and an
//! event disagree (see the limits below). The parser checks every pairing
//! and returns [`Poll::Desync`] when one cannot be right: a marker with no
//! assert event before it, an assert event later than the word holding its
//! marker, or a marker whose second held sample has CS deasserted. The
//! caller then restarts both streams together and reports an overflow.
//! These checks catch most slips, not all (see the limits below).
//!
//! Known limits, to settle in M1 and M4:
//! - A window whose first clock edge comes within about 4 system clocks
//!   (27 ns at 150 MHz) of its assert edge gets its marker one sample late,
//!   and its first bit is put in the previous window.
//! - A window with a single clock edge cannot be marked correctly. If
//!   another window follows with no CS-deasserted clock edge between them,
//!   the first window comes out empty and its bit is prepended to the next
//!   window, with no desync reported. The same can happen when a deassert
//!   lands within about 3 system clocks of a window's second edge.
//! - Windows with no clock edges are consumed only at a later marker, so a
//!   long run of them can fill the event queue, and empty windows after the
//!   last marker are not emitted.
//! - Clock edges with CS deasserted (other devices on the shared lines) are
//!   counted and dropped; transactions framed by clock gaps
//!   (`ChipSelect::NONE`) are not produced yet.
//! - A transaction whose bit count is not a multiple of 8 has its last byte
//!   padded with zero bits.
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

/// Events the parser looks ahead at. The rest wait in the caller.
const LOOKAHEAD: usize = 4;

/// How far an assert event may appear to come after the word holding its
/// marker was read before the pairing is called wrong: the device clock
/// (1 µs) and the watcher's count disagree by a few microseconds.
const PAIRING_SLACK_NS: u64 = 50_000;

/// One CS watcher event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CsEvent {
    /// Low 30 bits of the watcher's down-counter.
    pub count: u32,
    /// Deassert edge (else assert).
    pub deassert: bool,
    /// Deassert of a window in which no clock edge was sampled.
    pub empty: bool,
    /// Device time when the event reached the CPU, in nanoseconds since the
    /// state machines (re)started. Resolves counter wraps.
    pub read_ns: u64,
}

impl CsEvent {
    /// Decode a watcher word that reached the CPU at `read_ns`.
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
    /// state machines first started). Only with [`TriggerMode::CsAssert`].
    Triggered(u64),
    /// An edge record.
    Edge(EdgeRecord),
    /// A transaction. Its bytes are borrowed with [`Parser::transaction`]
    /// until the next call to [`Parser::poll`].
    Transaction(TransactionHeader),
}

/// Why markers and events could not be paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Desync {
    /// A marker arrived with no assert event before it.
    MarkerWithoutAssert,
    /// The assert event paired with a marker came after the marker.
    AssertAfterMarker,
    /// A marker followed a sample with CS deasserted.
    ShortWindow,
}

/// Why [`Parser::poll`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Poll {
    /// A record to send.
    Out(Out),
    /// The current sampler word is used up: call [`Parser::feed`].
    NeedWord,
    /// Push events with [`Parser::push_event`] until it refuses, or call
    /// [`Parser::events_exhausted`] if there are none.
    NeedEvent,
    /// Markers and events no longer pair: restart both streams
    /// ([`Parser::resync`]) and report an overflow.
    Desync(Desync),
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Counters {
    /// Samples taken with CS deasserted.
    pub idle_samples: u32,
    /// CS-asserted samples outside any window (before the trigger, or in a
    /// window that was in progress when the capture started).
    pub orphan_samples: u32,
    /// Nibbles that are neither a sample, padding nor a marker: a sample
    /// taken after CLK had already left the sampling level.
    pub late_samples: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sample {
    dout: bool,
    din: bool,
    cs: bool,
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
    /// first started; `None` until the trigger fires.
    t0_ns: Option<u64>,
    /// Start of the current stream segment (after the last resync), in
    /// nanoseconds since the state machines first started.
    base_ns: u64,
    max_tx_bytes: usize,
    extra_cycles: u64,
    events: Deque<CsEvent, LOOKAHEAD>,
    exhausted: bool,
    word: u32,
    word_read_ns: u64,
    nibbles_left: u8,
    held: Deque<Sample, 2>,
    open: Option<Window>,
    start_pending: Option<Deque<Sample, 2>>,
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
            base_ns: 0,
            max_tx_bytes: TX_BYTES,
            extra_cycles: 0,
            events: Deque::new(),
            exhausted: false,
            word: 0,
            word_read_ns: 0,
            nibbles_left: 0,
            held: Deque::new(),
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
        self.counters = Counters::default();
        self.queue.clear();
        self.resync(0);
    }

    /// Start a new stream segment after data loss: the caller restarted
    /// both state machines `base_ns` nanoseconds after they first started,
    /// with empty FIFOs and buffers. Drops the open window, held samples
    /// and events. Queued records are kept.
    pub fn resync(&mut self, base_ns: u64) {
        self.base_ns = base_ns;
        self.extra_cycles = 0;
        self.events.clear();
        self.exhausted = false;
        self.nibbles_left = 0;
        self.held.clear();
        self.open = None;
        self.start_pending = None;
        self.clear_on_poll = false;
        self.clear_bytes();
    }

    /// Capture time (since the trigger) of a moment `ns` nanoseconds after
    /// the state machines first started, or `None` before the trigger.
    pub fn capture_time_ns(&self, ns: u64) -> Option<u64> {
        self.t0_ns.map(|t0| ns.saturating_sub(t0))
    }

    /// Give the parser the next CS watcher event, after [`Poll::NeedEvent`].
    /// Returns `false` (keeping nothing) when its lookahead is full.
    pub fn push_event(&mut self, e: CsEvent) -> bool {
        self.exhausted = false;
        self.events.push_back(e).is_ok()
    }

    /// No more events are available right now: every event that happened
    /// before the last word was read has been pushed.
    pub fn events_exhausted(&mut self) {
        self.exhausted = true;
    }

    /// Whether a window is open and its deassert event is the only event,
    /// so it can be closed once the sampler is flushed. Only meaningful
    /// right after [`Parser::events_exhausted`].
    pub fn window_ending(&self) -> bool {
        self.open.is_some()
            && self.start_pending.is_none()
            && self.events.len() == 1
            && self.events.front().is_some_and(|e| e.deassert)
    }

    /// Give the parser the next sampler word, read at `read_ns` (since the
    /// current segment started). Only call it after [`Poll::NeedWord`].
    pub fn feed(&mut self, word: u32, read_ns: u64) {
        self.word = word;
        self.word_read_ns = read_ns;
        self.nibbles_left = 8;
        self.exhausted = false;
    }

    /// The transaction just returned by [`Poll::Out`]`(`[`Out::Transaction`]`)`.
    pub fn transaction(&self, header: TransactionHeader) -> RecordRef<'_> {
        RecordRef::Transaction {
            header,
            out: &self.out[..header.out_len as usize],
            inp: &self.inp[..header.in_len as usize],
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
            if let Some(held) = self.start_pending.take() {
                match self.start_window(&held) {
                    Step::Done => {}
                    Step::Again => self.start_pending = Some(held),
                    Step::NeedEvent => {
                        self.start_pending = Some(held);
                        return Poll::NeedEvent;
                    }
                    Step::Desync(d) => return Poll::Desync(d),
                }
                continue;
            }
            if self.nibbles_left == 0 {
                return Poll::NeedWord;
            }
            let nibble = (self.word & 0xF) as u8;
            self.word >>= 4;
            self.nibbles_left -= 1;
            if let Err(d) = self.nibble(nibble) {
                return Poll::Desync(d);
            }
        }
    }

    /// Close the open window at its deassert event, after the caller
    /// flushed the sampler and fed every word up to the flush (see
    /// [`Parser::window_ending`]).
    pub fn close_window(&mut self) {
        self.commit_held();
        self.finish_window();
        if let Some(e) = self.events.pop_front() {
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
        }
    }

    /// End of capture: close the open window, if any, with what it has.
    pub fn finish(&mut self) {
        self.commit_held();
        self.finish_window();
    }

    fn nibble(&mut self, nibble: u8) -> Result<(), Desync> {
        if nibble & 1 != 0 {
            let sample = Sample {
                dout: nibble & 0b0010 != 0,
                din: nibble & 0b0100 != 0,
                cs: nibble & 0b1000 != 0,
            };
            if self.held.is_full()
                && let Some(old) = self.held.pop_front()
            {
                self.commit(old);
            }
            let _ = self.held.push_back(sample);
        } else if nibble == MARKER {
            // The marker follows the window's second sample. Its first is
            // the oldest held sample; a deasserted sample in front of the
            // marker means a window too short to mark.
            if self.held.back().is_some_and(|s| !s.cs) {
                return Err(Desync::ShortWindow);
            }
            let mut window = Deque::new();
            while let Some(s) = self.held.pop_front() {
                if s.cs {
                    let _ = window.push_back(s);
                } else {
                    // Older than the window: commit what came before.
                    while let Some(w) = window.pop_front() {
                        self.commit(w);
                    }
                    self.counters.idle_samples += 1;
                }
            }
            self.start_pending = Some(window);
        } else if nibble != 0 {
            self.counters.late_samples += 1;
        }
        Ok(())
    }

    /// Start the window a marker announced.
    fn start_window(&mut self, held: &Deque<Sample, 2>) -> Step {
        // Close the window before it first: the next window's bytes go in
        // the same buffers, so its transaction must be sent first.
        if self.open.is_some() {
            self.finish_window();
            return Step::Again;
        }
        let Some(e) = self.events.front().copied() else {
            return if self.take_exhausted() {
                Step::Desync(Desync::MarkerWithoutAssert)
            } else {
                Step::NeedEvent
            };
        };
        if e.deassert {
            // The end of an earlier window.
            self.events.pop_front();
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
            return Step::Again;
        }
        // An assert. Look at the event after it, to tell a window with no
        // clock edges from this marker's window.
        if self.events.len() < 2 && !self.take_exhausted() {
            return Step::NeedEvent;
        }
        self.events.pop_front();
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
            return Step::Again;
        }
        // This marker's window. Its assert must come before the word that
        // holds the marker was read.
        if raw > self.base_ns + self.word_read_ns + PAIRING_SLACK_NS {
            return Step::Desync(Desync::AssertAfterMarker);
        }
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
        for s in held {
            self.commit(*s);
        }
        Step::Done
    }

    fn take_exhausted(&mut self) -> bool {
        core::mem::take(&mut self.exhausted)
    }

    /// Fire the CS assert trigger at `raw` if it has not fired. Returns
    /// whether the capture is triggered.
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

    fn commit_held(&mut self) {
        while let Some(s) = self.held.pop_front() {
            self.commit(s);
        }
    }

    fn commit(&mut self, s: Sample) {
        if !s.cs {
            self.counters.idle_samples += 1;
            return;
        }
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
        self.out[byte] = exi::put_wire_bit(self.out[byte], bit, s.dout);
        self.inp[byte] = exi::put_wire_bit(self.inp[byte], bit, s.din);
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

    /// Time of `e` in nanoseconds since the state machines first started.
    /// Must be called once per event, in order: it adds the cycles the
    /// watcher spent on this event without counting.
    fn take_ns(&mut self, e: CsEvent) -> u64 {
        let ns = event_ns(self.sys_hz, self.extra_cycles, e) + self.base_ns;
        self.extra_cycles += u64::from(if e.deassert {
            WATCH_DEASSERT_EXTRA_CYCLES
        } else {
            WATCH_ASSERT_EXTRA_CYCLES
        });
        ns
    }
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

enum Step {
    Done,
    Again,
    NeedEvent,
    Desync(Desync),
}

/// Time of an event in nanoseconds since its segment started.
///
/// The watcher counts once every [`WATCH_LOOP_CYCLES`] system clocks and
/// spends `extra_cycles` (so far) uncounted on earlier events. Its 30-bit
/// count wraps every 21.5 s at 150 MHz; the wrap count is the one that puts
/// the event closest to when the CPU read it. All arithmetic is 128-bit, so
/// nothing overflows at any capture length.
fn event_ns(sys_hz: u64, extra_cycles: u64, e: CsEvent) -> u64 {
    let sys_hz = u128::from(sys_hz);
    let loop_cycles = u128::from(WATCH_LOOP_CYCLES);
    let period = 1u128 << WATCH_COUNT_BITS;
    let extra = u128::from(extra_cycles);
    let fine = u128::from(ticks_mod(e.count));
    let read_cycles = u128::from(e.read_ns) * sys_hz / 1_000_000_000;
    let read_ticks = read_cycles.saturating_sub(extra) / loop_cycles;
    let wraps = (read_ticks + period / 2).saturating_sub(fine) / period;
    let cycles = (wraps * period + fine) * loop_cycles + extra;
    u64::try_from(cycles * 1_000_000_000 / sys_hz).unwrap_or(u64::MAX)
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

#[cfg(test)]
mod tests {
    use super::*;

    const SYS_HZ: u32 = 150_000_000;
    const MASK: u32 = (1 << WATCH_COUNT_BITS) - 1;

    /// A watcher event at `ticks`, read `delay_ns` later.
    fn event(ticks: u64, deassert: bool, empty: bool, extra: u64, delay_ns: u64) -> CsEvent {
        let cycles = ticks * u64::from(WATCH_LOOP_CYCLES) + extra;
        let ns = (u128::from(cycles) * 1_000_000_000 / u128::from(SYS_HZ)) as u64;
        CsEvent {
            count: (ticks as u32).wrapping_neg() & MASK,
            deassert,
            empty,
            read_ns: ns + delay_ns,
        }
    }

    #[test]
    fn timestamps_survive_long_captures() {
        // Ten hours: far past u64 overflow of the old cycle arithmetic and
        // past many counter wraps.
        for secs in [0u64, 1, 21, 22, 123, 500, 36_000] {
            let ticks = secs * u64::from(SYS_HZ) / 3 + 12_345;
            for extra in [0u64, 7, 1_000_000_000] {
                let e = event(ticks, false, false, extra, 2_000_000);
                let expect =
                    (u128::from(ticks * 3 + extra) * 1_000_000_000 / u128::from(SYS_HZ)) as u64;
                assert_eq!(
                    event_ns(u64::from(SYS_HZ), extra, e),
                    expect,
                    "{secs} s, extra {extra}"
                );
            }
        }
    }

    /// Pack nibbles into sampler words: oldest in the low bits, a trailing
    /// partial word padded in its low bits, as `push noblock` leaves it.
    fn words(nibbles: &[u8]) -> heapless::Vec<u32, 64> {
        let mut out = heapless::Vec::new();
        for chunk in nibbles.chunks(8) {
            let mut w = 0u32;
            for &n in chunk {
                w = (w >> 4) | (u32::from(n) << 28);
            }
            out.push(w).unwrap();
        }
        out
    }

    fn sample(dout: bool, din: bool, cs: bool) -> u8 {
        1 | (u8::from(dout) << 1) | (u8::from(din) << 2) | (u8::from(cs) << 3)
    }

    /// Nibbles for one window: its bytes MSB first, with the marker after
    /// the second sample.
    fn window(out: &[u8], inp: &[u8], nibbles: &mut heapless::Vec<u8, 512>) {
        let mut n = 0;
        for (o, i) in out.iter().zip(inp) {
            for bit in 0..8 {
                nibbles
                    .push(sample(exi::wire_bit(*o, bit), exi::wire_bit(*i, bit), true))
                    .unwrap();
                n += 1;
                if n == 2 {
                    nibbles.push(MARKER).unwrap();
                }
            }
        }
    }

    struct Run {
        parser: Parser,
        events: heapless::Deque<CsEvent, 32>,
        txs: heapless::Vec<
            (
                TransactionHeader,
                heapless::Vec<u8, 16>,
                heapless::Vec<u8, 16>,
            ),
            8,
        >,
        edges: heapless::Vec<EdgeRecord, 16>,
    }

    impl Run {
        fn new() -> Self {
            let mut parser = Parser::new();
            parser.start(SYS_HZ, TriggerMode::Immediate, 0);
            Run {
                parser,
                events: heapless::Deque::new(),
                txs: heapless::Vec::new(),
                edges: heapless::Vec::new(),
            }
        }

        fn drive(&mut self, words: &[u32], read_ns: u64) -> Result<(), Desync> {
            let mut words = words.iter();
            loop {
                match self.parser.poll() {
                    Poll::NeedWord => match words.next() {
                        Some(&w) => self.parser.feed(w, read_ns),
                        None => return Ok(()),
                    },
                    Poll::NeedEvent => self.pull(),
                    Poll::Desync(d) => return Err(d),
                    Poll::Out(out) => self.record(out),
                }
            }
        }

        fn pull(&mut self) {
            let mut any = false;
            while let Some(e) = self.events.front().copied() {
                if !self.parser.push_event(e) {
                    break;
                }
                self.events.pop_front();
                any = true;
            }
            if !any {
                self.parser.events_exhausted();
            }
        }

        fn record(&mut self, out: Out) {
            match out {
                Out::Edge(e) => self.edges.push(e).unwrap(),
                Out::Transaction(h) => {
                    let RecordRef::Transaction { out, inp, .. } = self.parser.transaction(h) else {
                        unreachable!()
                    };
                    let o = heapless::Vec::from_slice(out).unwrap();
                    let i = heapless::Vec::from_slice(inp).unwrap();
                    self.txs.push((h, o, i)).unwrap();
                }
                Out::Triggered(_) => {}
            }
        }

        /// Close a window whose deassert is the last event.
        fn close(&mut self) {
            self.pull();
            self.parser.events_exhausted();
            assert!(self.parser.window_ending());
            self.parser.close_window();
            while let Poll::Out(out) = self.parser.poll() {
                self.record(out);
            }
        }
    }

    #[test]
    fn two_windows_and_an_empty_one() {
        let mut run = Run::new();
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        nibbles.push(sample(true, true, false)).unwrap(); // idle traffic
        window(&[0xA5, 0x01], &[0x3C, 0xFE], &mut nibbles);
        window(&[0x42], &[0x24], &mut nibbles);
        // Events: window 1, an empty window, window 2.
        let mut extra = 0;
        for (ticks, deassert, empty) in [
            (100, false, false),
            (900, true, false),
            (1_000, false, false),
            (1_100, true, true),
            (2_000, false, false),
            (2_900, true, false),
        ] {
            run.events
                .push_back(event(ticks, deassert, empty, extra, 1_000))
                .unwrap();
            extra += u64::from(if deassert {
                WATCH_DEASSERT_EXTRA_CYCLES
            } else {
                WATCH_ASSERT_EXTRA_CYCLES
            });
        }
        run.drive(&words(&nibbles), 1_000_000).unwrap();
        run.close();
        assert_eq!(run.txs.len(), 3);
        let (h, o, i) = &run.txs[0];
        assert_eq!(
            (o.as_slice(), i.as_slice()),
            (&[0xA5, 0x01][..], &[0x3C, 0xFE][..])
        );
        assert_eq!(h.timestamp_ns, 2_000); // 100 ticks * 20 ns
        assert_eq!(h.cs, exi::SP1_CS);
        assert_eq!(run.txs[1].0.out_len, 0); // the empty window
        let (_, o, i) = &run.txs[2];
        assert_eq!((o.as_slice(), i.as_slice()), (&[0x42][..], &[0x24][..]));
        assert_eq!(run.edges.len(), 6);
        assert_eq!(run.parser.counters.idle_samples, 1);
    }

    #[test]
    fn marker_without_assert_is_a_desync() {
        let mut run = Run::new();
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        window(&[0x11], &[0x22], &mut nibbles);
        assert_eq!(
            run.drive(&words(&nibbles), 1_000_000),
            Err(Desync::MarkerWithoutAssert)
        );
    }

    #[test]
    fn assert_after_its_marker_is_a_desync() {
        let mut run = Run::new();
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        window(&[0x11], &[0x22], &mut nibbles);
        // The only assert is 10 ms after the word was read.
        run.events
            .push_back(event(500_000, false, false, 0, 1_000))
            .unwrap();
        assert_eq!(
            run.drive(&words(&nibbles), 1_000_000),
            Err(Desync::AssertAfterMarker)
        );
    }

    #[test]
    fn marker_after_a_deasserted_sample_is_a_desync() {
        let mut run = Run::new();
        let nibbles = [
            sample(true, false, true),
            sample(true, false, false),
            MARKER,
        ];
        run.events
            .push_back(event(100, false, false, 0, 1_000))
            .unwrap();
        assert_eq!(
            run.drive(&words(&nibbles), 1_000_000),
            Err(Desync::ShortWindow)
        );
    }

    #[test]
    fn padding_and_late_samples() {
        let mut run = Run::new();
        // 9 nibbles: one full word, then a partial word whose 7 low
        // nibbles are padding.
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        window(&[0xF0], &[0x0F], &mut nibbles);
        run.events
            .push_back(event(10, false, false, 0, 1_000))
            .unwrap();
        run.events
            .push_back(event(400, true, false, 2, 1_000))
            .unwrap();
        run.drive(&words(&nibbles), 1_000_000).unwrap();
        run.close();
        let (_, o, i) = &run.txs[0];
        assert_eq!((o.as_slice(), i.as_slice()), (&[0xF0][..], &[0x0F][..]));
        assert_eq!(run.parser.counters.late_samples, 0);
        // A nibble with the CLK bit clear that is not the marker.
        run.drive(&[0x0000_0004], 1_000_000).unwrap();
        assert_eq!(run.parser.counters.late_samples, 1);
    }
}
