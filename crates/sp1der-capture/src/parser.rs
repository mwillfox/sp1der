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
//! words, and never in the parser. [`crate::stream::Pump`] is the caller
//! the firmware uses.
//!
//! **Settling.** A marker only arrives with the next window's samples, so
//! on its own the parser could close a window, or emit a window with no
//! clock edges, only at a later marker. When the caller has caught up, it
//! flushes the sampler and reports a [`SettlePoint`]: how many events and
//! words were complete at the flush, and whether the sampler was waiting to
//! mark a window (it had taken the window's first flagged sample but not
//! the second). With that the parser closes the open window at its
//! deassert, emits clockless windows, and attributes the sample of a
//! window with a single clock edge, without waiting for a marker. So runs
//! of clockless windows never pile up in the event queue, and trailing
//! ones are emitted.
//!
//! **Consistency checks.** Pairing by order can slip if a marker and an
//! event disagree (see the limits below). The parser checks every pairing
//! and returns [`Poll::Desync`] when one cannot be right: a marker with no
//! assert event before it, an assert event later than the word holding its
//! marker, or a marker whose second held sample has CS deasserted. The
//! caller then restarts both streams together and reports an overflow.
//!
//! **Ambiguous windows.** The watcher flags a window as empty when the
//! sampler has not cleared the window flag by the deassert. That is also
//! the case for a window with a single clock edge: the sampler has taken
//! one sample and puts the marker after the next one, which belongs to the
//! next window. A settle point tells the two apart (the sampler is waiting
//! to mark). Without one, at a marker, the parser cannot: an empty-flagged
//! window followed by the marker's window may have lent its one bit to it.
//! The parser then reports a loss ([`Out::Overflow`]) before either
//! window's records, and drops both transactions; their edge records are
//! still emitted, because the event times are exact.
//!
//! A window with two clock edges whose deassert beats the sampler clearing
//! the flag is flagged empty too, but it has its own marker, so the marker
//! the parser pairs with the next window is really this one's. That next
//! window then gets no sample of its own before the next marker, which a
//! real window of three or more edges always does. The parser checks this
//! and returns [`Desync::AmbiguousShift`] instead of pairing every later
//! window one off.
//!
//! Known limits, to settle in M1 and M4:
//! - A window whose first clock edge comes within about 4 system clocks
//!   (27 ns at 150 MHz) of its assert edge gets its marker one sample late,
//!   and its first bit is put in the previous window.
//! - A clockless or single-edge window directly followed by another window,
//!   with no settle point between them, is reported as a loss, as above,
//!   even when it really was clockless.
//! - The shift check above also fires (a desync, so a restart) when the
//!   window after an empty-flagged one really has only one or two clock
//!   edges.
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
use sp1der_proto::{EdgeRecord, OverflowRecord, RecordRef, Signal, TransactionHeader, tx_flags};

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
    /// Deassert of a window in which the sampler did not clear the window
    /// flag: no clock edge, or a single one (see the module docs).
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
    /// Data could not be attributed here: send an overflow record. The
    /// streams are still in step, so the parser carries on.
    Overflow(OverflowRecord),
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
    /// The window opened after an empty-flagged one got no sample of its
    /// own before the next marker: the empty-flagged window had its own
    /// marker after all (its deassert raced the sampler clearing the flag),
    /// so markers and windows are one apart.
    AmbiguousShift,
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

/// The state of both streams at a moment when the sampler was flushed and
/// took no sample, for [`Parser::mark_settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SettlePoint {
    /// Events that had reached the caller's queue before the flush and
    /// were not handed to the parser yet. Every sample taken before them
    /// is in the flushed words.
    pub events: u32,
    /// Sampler words up to and including the flush, not fed yet.
    pub words: u32,
    /// The sampler was waiting to mark a window: it had seen the window
    /// flag on its newest sample and not taken the next one.
    pub marker_pending: bool,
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
    /// Not recorded: started before the capture or the trigger, or
    /// ambiguous (see the module docs).
    dropped: bool,
}

/// A settle point being applied: what is left of it.
#[derive(Debug, Clone, Copy)]
struct Settle {
    /// Settled events not consumed yet, from the front of the lookahead.
    events: usize,
    /// Settled words not fed yet.
    words: u32,
    marker_pending: bool,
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
    settle: Option<Settle>,
    /// A settle point attributed the sampler's pending sample to a
    /// window, so the sampler still owes that window's marker. It comes
    /// after the next sample, which starts the next window, if any.
    stale_marker: bool,
    /// The window being started is the one after a stale marker: the
    /// empty-flagged windows before it are known to be clockless.
    stale_start: bool,
    /// The marker being resolved came after an empty-flagged window.
    ambiguous: bool,
    /// ... and the loss has been reported.
    ambiguous_reported: bool,
    /// The open window was opened after an empty-flagged one: CS-asserted
    /// samples it got after the held ones (saturating).
    ambiguous_samples: Option<u8>,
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
            settle: None,
            stale_marker: false,
            stale_start: false,
            ambiguous: false,
            ambiguous_reported: false,
            ambiguous_samples: None,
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
    /// with empty FIFOs and buffers (or, once the capture has stopped,
    /// dropped everything unread). Drops the open window, held samples and
    /// events. Queued records are kept.
    pub fn resync(&mut self, base_ns: u64) {
        self.base_ns = base_ns;
        self.extra_cycles = 0;
        self.events.clear();
        self.exhausted = false;
        self.nibbles_left = 0;
        self.held.clear();
        self.open = None;
        self.start_pending = None;
        self.settle = None;
        self.stale_marker = false;
        self.stale_start = false;
        self.ambiguous = false;
        self.ambiguous_reported = false;
        self.ambiguous_samples = None;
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

    /// Whether a settle point could let the parser make progress: a window
    /// is open, or events are waiting in its lookahead. (The caller also
    /// checks its own queue.)
    pub fn wants_settle(&self) -> bool {
        self.open.is_some() || !self.events.is_empty()
    }

    /// Whether a window is open (its deassert not consumed yet).
    pub fn window_open(&self) -> bool {
        self.open.is_some()
    }

    /// Whether the newest event in the lookahead is a deassert, or `None`
    /// if the lookahead is empty.
    pub fn newest_is_deassert(&self) -> Option<bool> {
        self.events.back().map(|e| e.deassert)
    }

    /// Whether the parser holds input it has not finished with: a word
    /// part way, a marker being resolved, events, or records to return.
    /// (An open window is not counted: [`Parser::finish`] closes it.)
    pub fn has_unread(&self) -> bool {
        self.nibbles_left != 0
            || self.start_pending.is_some()
            || !self.events.is_empty()
            || !self.queue.is_empty()
    }

    /// Apply a settle point, taken when [`Poll::NeedWord`] had no word to
    /// give. Once the parser has been fed `p.words` more words, it uses the
    /// settled events to close windows (see the module docs). Any word fed
    /// after those cancels it.
    pub fn mark_settle(&mut self, p: SettlePoint) {
        self.settle = Some(Settle {
            events: self.events.len() + p.events as usize,
            words: p.words,
            marker_pending: p.marker_pending,
        });
    }

    /// Give the parser the next sampler word, read at `read_ns` (since the
    /// current segment started). Only call it after [`Poll::NeedWord`].
    pub fn feed(&mut self, word: u32, read_ns: u64) {
        self.word = word;
        self.word_read_ns = read_ns;
        self.nibbles_left = 8;
        self.exhausted = false;
        if let Some(s) = &mut self.settle {
            match s.words.checked_sub(1) {
                Some(w) => s.words = w,
                // A word newer than the settle point.
                None => self.settle = None,
            }
        }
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
                if self.settle.is_some_and(|s| s.words == 0) {
                    match self.settle_step() {
                        Step::Again => continue,
                        Step::NeedEvent => return Poll::NeedEvent,
                        Step::Done | Step::Desync(_) => self.settle = None,
                    }
                }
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
            let stale = core::mem::take(&mut self.stale_marker);
            if stale && !self.held.back().is_some_and(|s| s.cs) {
                // The marker owed to a window already closed at a settle
                // point, after an idle sample: no window starts here.
                self.commit_held();
                return Ok(());
            }
            // The marker follows the window's second sample (after a stale
            // marker, its first). Its first is the oldest held sample; a
            // deasserted sample in front of the marker means a window too
            // short to mark.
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
            self.stale_start = stale;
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
            // A window opened after an empty-flagged one that got no
            // sample of its own: its marker was the empty-flagged window's
            // own (see `Desync::AmbiguousShift`), and this marker is its.
            // Every pairing from here would be one window off.
            if self.ambiguous_samples.take() == Some(0) {
                return Step::Desync(Desync::AmbiguousShift);
            }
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
            self.pop_event();
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
            return Step::Again;
        }
        // An assert. Look at the event after it, to tell an empty-flagged
        // window from this marker's window.
        if self.events.len() < 2 && !self.take_exhausted() {
            return Step::NeedEvent;
        }
        if let Some(next) = self.events.get(1).copied()
            && next.deassert
            && next.empty
        {
            // An empty-flagged window; this marker is for a later one. It
            // is clockless only if a stale marker says the sampler was
            // still waiting on an earlier window; otherwise it may have had
            // one clock edge, whose sample is held for the marker's window.
            self.pop_event();
            self.pop_event();
            if self.stale_start {
                self.emit_empty(e, next);
            } else {
                self.ambiguous = true;
                self.emit_ambiguous(e, next);
            }
            return Step::Again;
        }
        self.pop_event();
        let raw = self.take_ns(e);
        let dropped = started_before_capture(e);
        let triggered = !dropped && self.try_trigger(raw);
        // This marker's window. Its assert must come before the word that
        // holds the marker was read.
        if raw > self.base_ns + self.word_read_ns + PAIRING_SLACK_NS {
            return Step::Desync(Desync::AssertAfterMarker);
        }
        let start = raw.saturating_sub(self.t0_ns.unwrap_or(raw));
        let ambiguous = core::mem::take(&mut self.ambiguous);
        let reported = core::mem::take(&mut self.ambiguous_reported);
        self.stale_start = false;
        if ambiguous && triggered && !reported {
            self.lost_at(start);
        }
        if triggered {
            self.edge_at(start, exi::CS_ASSERT_EDGE);
        }
        // A window in progress when the capture started, or before the
        // trigger, is not recorded and not counted as lost. An ambiguous
        // one is reported above.
        self.open = Some(Window {
            start_ns: start,
            dropped: !triggered || ambiguous,
        });
        for s in held {
            self.commit(*s);
        }
        if ambiguous {
            // Count the samples after the held ones: a real window behind
            // an empty-flagged one gets some before the next marker.
            self.ambiguous_samples = Some(0);
        }
        Step::Done
    }

    /// One step of applying the settle point: close the open window at its
    /// deassert, or emit the first settled window if it is complete and
    /// empty-flagged. `Done` when nothing more can be settled.
    fn settle_step(&mut self) -> Step {
        let Some(s) = self.settle else {
            return Step::Done;
        };
        // A stale marker means the sampler's pending sample is already
        // attributed: the sampler took nothing since.
        let pending = s.marker_pending && !self.stale_marker;
        if pending && !self.held.back().is_some_and(|x| x.cs) {
            // The sample the sampler is waiting to mark is not here.
            return Step::Done;
        }
        let e = match self.settled(0) {
            Ev::Got(e) => e,
            Ev::Need => return Step::NeedEvent,
            Ev::End => return Step::Done,
        };
        if self.open.is_some() {
            if !e.deassert {
                return Step::Done;
            }
            // Every sample before the deassert is here. The newest one is
            // a later window's if the sampler is waiting to mark it.
            let keep = if pending { self.held.pop_back() } else { None };
            self.commit_held();
            if let Some(k) = keep {
                let _ = self.held.push_back(k);
            }
            self.finish_window();
            self.pop_event();
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
            return Step::Again;
        }
        if e.deassert {
            // The end of a window that was closed without it.
            self.pop_event();
            self.edge_out(e, exi::CS_DEASSERT_EDGE);
            return Step::Again;
        }
        let d = match self.settled(1) {
            Ev::Got(d) => d,
            Ev::Need => return Step::NeedEvent,
            Ev::End => return Step::Done,
        };
        if !(d.deassert && d.empty) {
            // A window still in progress (or one whose marker is missing,
            // which the next marker reports).
            return Step::Done;
        }
        if !pending {
            // No sample is waiting for a marker, so the window had no
            // clock edge.
            self.pop_event();
            self.pop_event();
            self.emit_empty(e, d);
            return Step::Again;
        }
        // The sampler is waiting to mark a sample taken after the last
        // marked window. If this is the last settled window, the sample is
        // its single clock edge. If more windows follow, the sample could
        // be any of theirs: leave them to the next marker.
        match self.settled(2) {
            Ev::End => {}
            Ev::Got(_) => return Step::Done,
            Ev::Need => return Step::NeedEvent,
        }
        let sample = self.held.pop_back();
        self.commit_held();
        self.pop_event();
        self.pop_event();
        let raw = self.take_ns(e);
        let dropped = started_before_capture(e);
        let triggered = !dropped && self.try_trigger(raw);
        let start = raw.saturating_sub(self.t0_ns.unwrap_or(raw));
        if triggered {
            self.edge_at(start, exi::CS_ASSERT_EDGE);
        }
        self.open = Some(Window {
            start_ns: start,
            dropped: !triggered,
        });
        if let Some(x) = sample {
            self.commit(x);
        }
        self.finish_window();
        self.edge_out(d, exi::CS_DEASSERT_EDGE);
        self.stale_marker = true;
        Step::Again
    }

    /// Settled event `i` (0 = the next one the parser will consume).
    fn settled(&mut self, i: usize) -> Ev {
        let n = self.settle.map_or(0, |s| s.events);
        if i >= n {
            return Ev::End;
        }
        match self.events.get(i).copied() {
            Some(e) => Ev::Got(e),
            // The caller ran out of events it said it had: stop settling.
            None if self.take_exhausted() => Ev::End,
            None => Ev::Need,
        }
    }

    /// Consume the front event.
    fn pop_event(&mut self) {
        if self.events.pop_front().is_some()
            && let Some(s) = &mut self.settle
        {
            s.events = s.events.saturating_sub(1);
        }
    }

    /// Emit a window with no clock edges, from its two events (already
    /// consumed).
    fn emit_empty(&mut self, a: CsEvent, d: CsEvent) {
        let raw = self.take_ns(a);
        let triggered = !started_before_capture(a) && self.try_trigger(raw);
        let end = self.take_ns(d);
        if let (true, Some(t0)) = (triggered, self.t0_ns) {
            let start = raw.saturating_sub(t0);
            self.edge_at(start, exi::CS_ASSERT_EDGE);
            self.tx_out(start, 0, false);
            self.edge_at(end.saturating_sub(t0), exi::CS_DEASSERT_EDGE);
        }
    }

    /// Emit the edges of an empty-flagged window that may have had one
    /// clock edge (see the module docs), after a loss record the first
    /// time. Its transaction is not emitted.
    fn emit_ambiguous(&mut self, a: CsEvent, d: CsEvent) {
        let raw = self.take_ns(a);
        let triggered = !started_before_capture(a) && self.try_trigger(raw);
        let end = self.take_ns(d);
        if let (true, Some(t0)) = (triggered, self.t0_ns) {
            let start = raw.saturating_sub(t0);
            if !self.ambiguous_reported {
                self.ambiguous_reported = true;
                self.lost_at(start);
            }
            self.edge_at(start, exi::CS_ASSERT_EDGE);
            self.edge_at(end.saturating_sub(t0), exi::CS_DEASSERT_EDGE);
        }
    }

    fn lost_at(&mut self, timestamp_ns: u64) {
        let _ = self.queue.push_back(Out::Overflow(OverflowRecord {
            timestamp_ns,
            // How many transactions were lost is not known.
            lost: 0,
        }));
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
        self.ambiguous_samples = None;
        if let Some(w) = self.open.take() {
            if !w.dropped {
                self.tx_out(w.start_ns, self.bits, self.truncated);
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
        if let Some(n) = &mut self.ambiguous_samples {
            *n = n.saturating_add(1);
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

    fn tx_out(&mut self, start_ns: u64, bits: usize, truncated: bool) {
        let len = bits.div_ceil(8).min(self.max_tx_bytes) as u32;
        let header = TransactionHeader {
            timestamp_ns: start_ns,
            clock_hz: 0,
            cs: exi::SP1_CS,
            flags: if truncated { tx_flags::TRUNCATED } else { 0 },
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

/// A settled event, or why there is none.
enum Ev {
    Got(CsEvent),
    /// Settled, but not in the lookahead yet.
    Need,
    /// No more settled events.
    End,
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
        overflows: u32,
        order: heapless::Vec<Kind, 32>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Kind {
        Edge,
        Tx,
        Overflow,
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
                overflows: 0,
                order: heapless::Vec::new(),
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
            let kind = match out {
                Out::Edge(_) => Kind::Edge,
                Out::Transaction(_) => Kind::Tx,
                Out::Overflow(_) => Kind::Overflow,
                Out::Triggered(_) => return,
            };
            self.order.push(kind).unwrap();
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
                Out::Overflow(_) => self.overflows += 1,
                Out::Triggered(_) => {}
            }
        }

        /// Apply a settle point covering every event not yet handed over,
        /// with no sample waiting to be marked.
        fn close(&mut self) {
            self.settle(false);
        }

        fn settle(&mut self, marker_pending: bool) {
            self.parser.mark_settle(SettlePoint {
                events: self.events.len() as u32,
                words: 0,
                marker_pending,
            });
            loop {
                match self.parser.poll() {
                    Poll::Out(out) => self.record(out),
                    Poll::NeedEvent => self.pull(),
                    Poll::NeedWord => return,
                    Poll::Desync(d) => panic!("{d:?}"),
                }
            }
        }

        fn push_events(&mut self, list: &[(u64, bool, bool)], extra: &mut u64) {
            for &(ticks, deassert, empty) in list {
                self.events
                    .push_back(event(ticks, deassert, empty, *extra, 1_000))
                    .unwrap();
                *extra += u64::from(if deassert {
                    WATCH_DEASSERT_EXTRA_CYCLES
                } else {
                    WATCH_ASSERT_EXTRA_CYCLES
                });
            }
        }
    }

    #[test]
    fn two_windows_and_an_empty_one() {
        let mut run = Run::new();
        let mut extra = 0;
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        nibbles.push(sample(true, true, false)).unwrap(); // idle traffic
        window(&[0xA5, 0x01], &[0x3C, 0xFE], &mut nibbles);
        // Window 1, then an empty window, settled before window 2 starts.
        run.push_events(
            &[
                (100, false, false),
                (900, true, false),
                (1_000, false, false),
                (1_100, true, true),
            ],
            &mut extra,
        );
        run.drive(&words(&nibbles), 1_000_000).unwrap();
        run.close();
        assert_eq!(run.txs.len(), 2);
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        window(&[0x42], &[0x24], &mut nibbles);
        run.push_events(&[(2_000, false, false), (2_900, true, false)], &mut extra);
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
        assert_eq!(run.overflows, 0);
        assert_eq!(run.parser.counters.idle_samples, 1);
    }

    #[test]
    fn an_unsettled_empty_window_before_a_marked_one_is_a_loss() {
        // Without a settle point the parser cannot tell a clockless window
        // from one whose single bit is held for the next marker.
        let mut run = Run::new();
        let mut extra = 0;
        let mut nibbles = heapless::Vec::<u8, 512>::new();
        window(&[0xA5], &[0x3C], &mut nibbles);
        window(&[0x42], &[0x24], &mut nibbles);
        window(&[0x99], &[0x66], &mut nibbles);
        run.push_events(
            &[
                (100, false, false),
                (900, true, false),
                (1_000, false, false),
                (1_100, true, true),
                (2_000, false, false),
                (2_900, true, false),
                (3_000, false, false),
                (3_900, true, false),
            ],
            &mut extra,
        );
        run.drive(&words(&nibbles), 1_000_000).unwrap();
        run.close();
        // The first and last windows only: the empty-flagged window and
        // the one after it are reported lost before either is emitted.
        assert_eq!(run.txs.len(), 2);
        assert_eq!(run.txs[0].1.as_slice(), &[0xA5]);
        assert_eq!(run.txs[1].1.as_slice(), &[0x99]);
        assert_eq!(run.overflows, 1);
        assert_eq!(
            &run.order[..4],
            &[Kind::Edge, Kind::Tx, Kind::Edge, Kind::Overflow]
        );
        assert_eq!(run.edges.len(), 8);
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
