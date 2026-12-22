//! Drives the [`Parser`] from the capture's two streams, and puts every
//! data loss in the right place among the records.
//!
//! The firmware implements [`Streams`] on its hardware (the DMA ring, the
//! event queue, the sampler); [`Pump`] is the hardware-independent loop
//! between the two, so the host tests can check the ordering rules:
//!
//! - **A loss comes before any record it affects.** [`Streams`] reports a
//!   loss at the point in a stream where data went missing: a ring overrun
//!   or a sampler stall at the first word that may be affected, an
//!   event-queue overflow or a watcher stall at the first missing event
//!   ([`crate::events::EventQueue`]). The pump returns [`Drain::Loss`] at
//!   once, before the parser takes anything past that point. A record the
//!   parser emitted earlier was built only from data before it.
//! - **Each loss is reported once.** On a loss the pump calls
//!   [`Streams::recover`], which drops everything unread (and restarts the
//!   streams while capturing), and resyncs the parser. Nothing is left to
//!   trip over the same loss again.
//! - **Caught up means settled.** When the streams run dry, between
//!   windows, the pump takes a [`SettlePoint`] so the parser can close
//!   windows and emit clockless ones without waiting for a marker (see
//!   [`crate::parser`]). It never asks for one while the open window's
//!   deassert has not arrived.
//!
//! The pump does no I/O and never waits: the caller sends what it returns,
//! and checks its own deadlines between calls. One call runs at most
//! [`STEPS_PER_CALL`] parser steps before it returns [`Drain::Yield`].

use crate::parser::{CsEvent, Out, Parser, Poll, SettlePoint};

/// Data loss the capture loop must report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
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

/// The capture's two streams, as the pump needs them.
pub trait Streams {
    /// The next sampler word and when it was read (nanoseconds since the
    /// segment started), `Ok(None)` if there is none yet, or the loss if
    /// this word or an earlier one may be damaged.
    fn next_word(&mut self) -> Result<Option<(u32, u64)>, Loss>;

    /// The oldest waiting CS event, `Ok(None)` if there is none, or the
    /// loss if events are missing before it.
    fn peek_event(&mut self) -> Result<Option<CsEvent>, Loss>;

    /// Drop the event [`Streams::peek_event`] returned.
    fn pop_event(&mut self);

    /// Whether events are waiting (or missing).
    fn events_waiting(&self) -> bool;

    /// Whether the newest waiting event is a deassert, `None` if no event
    /// is waiting.
    fn newest_is_deassert(&self) -> Option<bool>;

    /// Whether unread words or events are left.
    fn has_unread(&self) -> bool;

    /// Called when caught up: a loss that has happened anywhere in the
    /// streams and was not reported yet.
    fn check_loss(&mut self) -> Option<Loss>;

    /// Called when caught up, with a window or events pending: flush the
    /// sampler and describe both streams at that moment, or `None` if that
    /// is not safe or not exact this time. It must return `None` if:
    /// - a CS window is in progress (a flush could cost the sampler an
    ///   edge);
    /// - the sampler took a sample between its two flushes;
    /// - an event arrived while it ran (the event count would be short of
    ///   a sample the flush caught).
    fn settle_point(&mut self) -> Option<SettlePoint>;

    /// After a loss: drop everything unread and, while the capture runs,
    /// restart both streams together. Returns the new segment's start for
    /// [`Parser::resync`], in nanoseconds since the capture started.
    fn recover(&mut self) -> u64;
}

/// Parser steps (polls) [`Pump::next`] runs before it returns
/// [`Drain::Yield`]. A step parses at most one word (8 nibbles), moves up to
/// 4 events or applies one settle step, so 256 steps take well under a
/// millisecond on the RP2350.
pub const STEPS_PER_CALL: u32 = 256;

/// What [`Pump::next`] produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drain {
    /// A record or message to send.
    Out(Out),
    /// Data was lost here: send an overflow record. The streams have
    /// already been recovered and the parser resynced.
    Loss(Loss),
    /// [`STEPS_PER_CALL`] steps ran without anything to send: check the
    /// clock, then call again.
    Yield,
    /// Everything available has been parsed.
    CaughtUp,
}

/// The drain loop's state. One per capture.
#[derive(Debug, Default)]
pub struct Pump {
    /// A settle point has been handed to the parser since the streams last
    /// ran dry.
    settled: bool,
}

impl Pump {
    /// A new pump.
    pub const fn new() -> Self {
        Pump { settled: false }
    }

    /// Run the parser until it has something to send, data was lost,
    /// everything available has been parsed, or [`STEPS_PER_CALL`] steps
    /// ran.
    pub fn next(&mut self, parser: &mut Parser, s: &mut impl Streams) -> Drain {
        for _ in 0..STEPS_PER_CALL {
            match parser.poll() {
                Poll::Out(out) => return Drain::Out(out),
                Poll::NeedEvent => {
                    if let Err(loss) = pull(parser, s) {
                        return self.lose(parser, s, loss);
                    }
                }
                Poll::Desync(_) => return self.lose(parser, s, Loss::Desync),
                Poll::NeedWord => match s.next_word() {
                    Ok(Some((word, read_ns))) => parser.feed(word, read_ns),
                    Err(loss) => return self.lose(parser, s, loss),
                    Ok(None) => {
                        if let Some(loss) = s.check_loss() {
                            return self.lose(parser, s, loss);
                        }
                        if core::mem::take(&mut self.settled) || !wants_settle(parser, s) {
                            return Drain::CaughtUp;
                        }
                        match s.settle_point() {
                            Some(p) => {
                                parser.mark_settle(p);
                                self.settled = true;
                            }
                            None => return Drain::CaughtUp,
                        }
                    }
                },
            }
        }
        Drain::Yield
    }

    /// Give up on everything unread (the time budget ran out once the
    /// capture stopped). Returns the loss to report, once, or `None` if
    /// nothing was left unread.
    pub fn abandon(&mut self, parser: &mut Parser, s: &mut impl Streams) -> Option<Loss> {
        if !parser.has_unread() && !s.has_unread() {
            return None;
        }
        match self.lose(parser, s, Loss::Unread) {
            Drain::Loss(loss) => Some(loss),
            _ => None,
        }
    }

    fn lose(&mut self, parser: &mut Parser, s: &mut impl Streams, loss: Loss) -> Drain {
        let base_ns = s.recover();
        parser.resync(base_ns);
        self.settled = false;
        Drain::Loss(loss)
    }
}

/// Whether to take a settle point now. Something must be pending (an open
/// window or events), and an open window must have ended: the newest event
/// anywhere is a deassert. A flush during a window would steal sampler
/// cycles mid-burst and gain nothing, since the window cannot close yet.
fn wants_settle(parser: &Parser, s: &impl Streams) -> bool {
    if !(parser.wants_settle() || s.events_waiting()) {
        return false;
    }
    if !parser.window_open() {
        return true;
    }
    s.newest_is_deassert()
        .or(parser.newest_is_deassert())
        .unwrap_or(false)
}

/// Hand the parser events until it is full. If there is none, say so; if
/// the next one is past a gap, return the loss (unless some were handed,
/// so the parser uses those first).
fn pull(parser: &mut Parser, s: &mut impl Streams) -> Result<(), Loss> {
    let mut any = false;
    loop {
        match s.peek_event() {
            Ok(Some(e)) => {
                if !parser.push_event(e) {
                    return Ok(());
                }
                s.pop_event();
                any = true;
            }
            Ok(None) => break,
            Err(_) if any => return Ok(()),
            Err(loss) => return Err(loss),
        }
    }
    if !any {
        parser.events_exhausted();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use heapless::Vec;
    use sp1der_proto::RecordRef;

    use super::*;
    use crate::exi;
    use crate::parser::TriggerMode;
    use crate::programs::{
        MARKER, WATCH_ASSERT_EXTRA_CYCLES, WATCH_COUNT_BITS, WATCH_DEASSERT_EXTRA_CYCLES,
        WATCH_LOOP_CYCLES,
    };

    const SYS_HZ: u32 = 150_000_000;
    const MASK: u32 = (1 << WATCH_COUNT_BITS) - 1;

    /// A model of the sampler and the CS watcher, as `programs` describes
    /// them (window flag, marker after the sample that follows a flagged
    /// one, empty bit = flag still set at the deassert), and of the
    /// firmware's ring and event queue.
    struct Sim {
        ticks: u64,
        extra: u64,
        base_ns: u64,
        cs: bool,
        flag: bool,
        /// The sampler saw the flag on its last sample: a marker is owed.
        flagged: bool,
        isr: u32,
        isr_n: u32,
        words: Vec<u32, 2048>,
        reader: usize,
        events: Vec<CsEvent, 1024>,
        tail: usize,
        event_gap: Option<(usize, Loss)>,
        word_gap: Option<(usize, Loss)>,
        stopped: bool,
        recoveries: u32,
        /// Settle points asked for.
        settle_calls: u32,
        /// Bus activity that happens while a settle point is being taken,
        /// between the event count and the first flush.
        during_settle: Option<fn(&mut Sim)>,
        /// Each window's start and bytes, to check every transaction.
        expected: Vec<(u64, Vec<u8, 16>, Vec<u8, 16>), 256>,
    }

    impl Sim {
        fn new() -> Self {
            Sim {
                ticks: 100,
                extra: 0,
                base_ns: 0,
                cs: false,
                flag: false,
                flagged: false,
                isr: 0,
                isr_n: 0,
                words: Vec::new(),
                reader: 0,
                events: Vec::new(),
                tail: 0,
                event_gap: None,
                word_gap: None,
                stopped: false,
                recoveries: 0,
                settle_calls: 0,
                during_settle: None,
                expected: Vec::new(),
            }
        }

        /// Nanoseconds since the capture started.
        fn now_ns(&self) -> u64 {
            let cycles = self.ticks * u64::from(WATCH_LOOP_CYCLES) + self.extra;
            self.base_ns + cycles * 1_000_000_000 / u64::from(SYS_HZ)
        }

        fn nibble(&mut self, n: u8) {
            self.isr = (self.isr >> 4) | (u32::from(n) << 28);
            self.isr_n += 1;
            if self.isr_n == 8 {
                self.push_isr();
            }
        }

        fn push_isr(&mut self) {
            self.words.push(self.isr).unwrap();
            self.isr = 0;
            self.isr_n = 0;
        }

        /// One sampling edge of CLK.
        fn sample(&mut self, dout: bool, din: bool) {
            self.ticks += 2;
            let n = 1 | (u8::from(dout) << 1) | (u8::from(din) << 2) | (u8::from(self.cs) << 3);
            self.nibble(n);
            if self.flagged {
                self.nibble(MARKER);
                self.flag = false;
                self.flagged = false;
            } else if self.flag {
                self.flagged = true;
            }
        }

        fn event(&mut self, deassert: bool, empty: bool) {
            let ns = self.now_ns() - self.base_ns;
            self.events
                .push(CsEvent {
                    count: (self.ticks as u32).wrapping_neg() & MASK,
                    deassert,
                    empty,
                    read_ns: ns + 1_000,
                })
                .unwrap();
            self.extra += u64::from(if deassert {
                WATCH_DEASSERT_EXTRA_CYCLES
            } else {
                WATCH_ASSERT_EXTRA_CYCLES
            });
        }

        /// CS asserts. Returns the time of the assert edge.
        fn assert(&mut self) -> u64 {
            self.ticks += 5;
            let at = self.now_ns();
            self.cs = true;
            self.event(false, false);
            self.flag = true;
            at
        }

        fn deassert(&mut self) {
            let empty = self.flag;
            self.deassert_flagged(empty);
        }

        /// A deassert whose empty bit is `empty`, whatever the flag says.
        fn deassert_flagged(&mut self, empty: bool) {
            self.ticks += 5;
            self.cs = false;
            self.flag = false;
            self.event(true, empty);
            self.ticks += 50;
        }

        fn expect(&mut self, start_ns: u64, out: &[u8], inp: &[u8]) {
            let o = Vec::from_slice(out).unwrap();
            let i = Vec::from_slice(inp).unwrap();
            self.expected.push((start_ns, o, i)).unwrap();
        }

        fn bits(&mut self, out: &[u8], inp: &[u8]) {
            for (o, i) in out.iter().zip(inp) {
                for bit in 0..8 {
                    self.sample(exi::wire_bit(*o, bit), exi::wire_bit(*i, bit));
                }
            }
        }

        fn window(&mut self, out: &[u8], inp: &[u8]) {
            let start = self.assert();
            self.bits(out, inp);
            self.deassert();
            self.expect(start, out, inp);
        }

        fn one_edge(&mut self, dout: bool, din: bool) {
            let start = self.assert();
            self.sample(dout, din);
            self.deassert();
            self.expect(start, &[u8::from(dout) << 7], &[u8::from(din) << 7]);
        }

        /// A window with two clock edges whose deassert beats the sampler
        /// clearing the window flag: the watcher flags it empty, though
        /// the sampler marked it.
        fn two_edges_racing_deassert(&mut self, out: u8, inp: u8) {
            let start = self.assert();
            for bit in 0..2 {
                self.sample(exi::wire_bit(out, bit), exi::wire_bit(inp, bit));
            }
            self.deassert_flagged(true);
            self.expect(start, &[out & 0xC0], &[inp & 0xC0]);
        }

        fn clockless(&mut self) {
            self.assert();
            self.deassert();
        }

        /// The event queue fills: events from here on are missing.
        fn lose_events(&mut self, why: Loss) {
            self.event_gap.get_or_insert((self.events.len(), why));
        }

        /// The sampler stalls: the next word may be damaged.
        fn stall_words(&mut self) {
            self.word_gap
                .get_or_insert((self.words.len(), Loss::FifoStall));
        }
    }

    impl Streams for Sim {
        fn next_word(&mut self) -> Result<Option<(u32, u64)>, Loss> {
            if let Some((at, loss)) = self.word_gap
                && self.reader >= at
                && self.reader < self.words.len()
            {
                return Err(loss);
            }
            let Some(&w) = self.words.get(self.reader) else {
                return Ok(None);
            };
            self.reader += 1;
            // Read long after it was written: pairing checks pass.
            Ok(Some((w, self.now_ns() - self.base_ns + 1_000_000)))
        }

        fn peek_event(&mut self) -> Result<Option<CsEvent>, Loss> {
            if let Some((at, loss)) = self.event_gap
                && self.tail == at
            {
                return Err(loss);
            }
            Ok(self.events.get(self.tail).copied())
        }

        fn pop_event(&mut self) {
            self.tail += 1;
        }

        fn events_waiting(&self) -> bool {
            self.tail < self.events.len() || self.event_gap.is_some()
        }

        fn newest_is_deassert(&self) -> Option<bool> {
            let end = self.event_gap.map_or(self.events.len(), |(at, _)| at);
            self.events[self.tail.min(end)..end]
                .last()
                .map(|e| e.deassert)
        }

        fn has_unread(&self) -> bool {
            self.reader < self.words.len() || self.tail < self.events.len()
        }

        fn check_loss(&mut self) -> Option<Loss> {
            self.event_gap
                .map(|(_, l)| l)
                .or(self.word_gap.map(|(_, l)| l))
        }

        fn settle_point(&mut self) -> Option<SettlePoint> {
            // As the firmware does it.
            self.settle_calls += 1;
            let end = self.event_gap.map_or(self.events.len(), |(at, _)| at);
            let count = self.events.len();
            if let Some(activity) = self.during_settle.take() {
                activity(self);
            }
            // Never flush during a CS window.
            if self.cs && !self.stopped {
                return None;
            }
            // Two `push noblock`s: the partial ISR, then an empty one.
            self.push_isr();
            self.push_isr();
            // An event that arrived meanwhile may go with a flushed sample.
            if self.events.len() != count {
                return None;
            }
            Some(SettlePoint {
                events: (end - self.tail) as u32,
                words: (self.words.len() - self.reader) as u32,
                marker_pending: self.flagged,
            })
        }

        fn recover(&mut self) -> u64 {
            self.recoveries += 1;
            self.reader = self.words.len();
            self.tail = self.events.len();
            self.event_gap = None;
            self.word_gap = None;
            self.isr = 0;
            self.isr_n = 0;
            if !self.stopped {
                // Restart: the watcher counts from 0 again.
                self.base_ns = self.now_ns();
                self.ticks = 100;
                self.extra = 0;
                self.flag = false;
                self.flagged = false;
            }
            self.base_ns
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Rec {
        Tx {
            ts: u64,
            out: Vec<u8, 16>,
            inp: Vec<u8, 16>,
        },
        Edge(u64),
        Overflow(u64),
        Loss(Loss),
    }

    struct Bench {
        sim: Sim,
        parser: Parser,
        pump: Pump,
        recs: Vec<Rec, 1024>,
    }

    impl Bench {
        fn new() -> Self {
            let mut parser = Parser::new();
            parser.start(SYS_HZ, TriggerMode::Immediate, 0);
            Bench {
                sim: Sim::new(),
                parser,
                pump: Pump::new(),
                recs: Vec::new(),
            }
        }

        fn record(&mut self, out: Out) {
            let rec = match out {
                Out::Edge(e) => Rec::Edge(e.timestamp_ns),
                Out::Overflow(o) => Rec::Overflow(o.timestamp_ns),
                Out::Transaction(h) => {
                    let RecordRef::Transaction { out, inp, .. } = self.parser.transaction(h) else {
                        unreachable!()
                    };
                    Rec::Tx {
                        ts: h.timestamp_ns,
                        out: Vec::from_slice(out).unwrap(),
                        inp: Vec::from_slice(inp).unwrap(),
                    }
                }
                Out::Triggered(_) => return,
            };
            self.recs.push(rec).unwrap();
        }

        /// Drain until caught up, as one pass of the capture loop does.
        fn drain(&mut self) {
            for _ in 0..100_000 {
                match self.pump.next(&mut self.parser, &mut self.sim) {
                    Drain::CaughtUp => return,
                    Drain::Yield => {}
                    Drain::Loss(l) => self.recs.push(Rec::Loss(l)).unwrap(),
                    Drain::Out(out) => self.record(out),
                }
            }
            panic!("drain did not catch up");
        }

        fn txs(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
            self.recs.iter().filter_map(|r| match r {
                Rec::Tx { out, inp, .. } => Some((out.as_slice(), inp.as_slice())),
                _ => None,
            })
        }

        /// Every transaction with data carries the bytes of the window that
        /// started at its timestamp: nothing went out one window off.
        fn assert_txs_true(&self) {
            for r in &self.recs {
                let Rec::Tx { ts, out, inp } = r else {
                    continue;
                };
                if out.is_empty() {
                    continue;
                }
                let want = self.sim.expected.iter().find(|(start, ..)| start == ts);
                let Some((_, o, i)) = want else {
                    panic!("{r:?} has no window at its timestamp");
                };
                assert_eq!((out, inp), (o, i), "{r:?}");
            }
        }

        fn losses(&self) -> usize {
            self.recs
                .iter()
                .filter(|r| matches!(r, Rec::Loss(_) | Rec::Overflow(_)))
                .count()
        }

        /// Records before the first loss all come from before `at_ns`.
        fn assert_loss_first(&self, at_ns: u64) {
            let first = self
                .recs
                .iter()
                .position(|r| matches!(r, Rec::Loss(_)))
                .expect("a loss");
            for r in &self.recs[..first] {
                let ts = match r {
                    Rec::Tx { ts, .. } | Rec::Edge(ts) | Rec::Overflow(ts) => *ts,
                    Rec::Loss(_) => unreachable!(),
                };
                assert!(ts < at_ns, "{r:?} emitted before the loss at {at_ns} ns");
            }
        }
    }

    fn xorshift(mut x: u32) -> u32 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^ (x << 5)
    }

    fn tx<'a>(out: &'a [u8], inp: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        (out, inp)
    }

    #[test]
    fn traffic_survives_drains_at_any_point() {
        // Drain after every few samples, mid-window included.
        let mut b = Bench::new();
        let mut seed = 0x1234_5678u32;
        let mut expect: Vec<(Vec<u8, 8>, Vec<u8, 8>), 64> = Vec::new();
        let mut since = 0;
        for _ in 0..40 {
            let mut out = Vec::<u8, 8>::new();
            let mut inp = Vec::<u8, 8>::new();
            seed = xorshift(seed);
            for _ in 0..1 + seed % 4 {
                seed = xorshift(seed);
                out.push(seed as u8).unwrap();
                inp.push((seed >> 8) as u8).unwrap();
            }
            b.sim.assert();
            for (o, i) in out.iter().zip(&inp) {
                for bit in 0..8 {
                    b.sim.sample(exi::wire_bit(*o, bit), exi::wire_bit(*i, bit));
                    since += 1;
                    seed = xorshift(seed);
                    if since > 3 + seed % 29 {
                        since = 0;
                        b.drain();
                    }
                }
            }
            b.sim.deassert();
            expect.push((out, inp)).unwrap();
        }
        b.drain();
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got.len(), expect.len());
        for (g, (o, i)) in got.iter().zip(&expect) {
            assert_eq!(*g, tx(o, i));
        }
        assert_eq!(b.losses(), 0);
    }

    #[test]
    fn no_settle_point_while_the_open_window_has_not_ended() {
        // A flush steals a sampler cycle, so the pump must not ask for one
        // in the middle of a window's burst.
        let mut b = Bench::new();
        b.sim.assert();
        b.sim.bits(&[0xA5, 0x5A, 0x0F], &[0x11, 0x22, 0x33]);
        b.drain(); // the window is open: its marker has been parsed
        assert!(b.parser.window_open());
        assert_eq!(b.sim.settle_calls, 0);
        b.sim.bits(&[0xF0], &[0x44]);
        b.drain();
        assert_eq!(b.sim.settle_calls, 0);
        b.sim.deassert();
        b.drain();
        assert_eq!(b.sim.settle_calls, 1);
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(
            got,
            [tx(&[0xA5, 0x5A, 0x0F, 0xF0], &[0x11, 0x22, 0x33, 0x44])]
        );
    }

    #[test]
    fn a_full_event_queue_is_reported_before_any_later_record() {
        for why in [Loss::EventQueue, Loss::FifoStall] {
            let mut b = Bench::new();
            b.sim.window(&[0xA5], &[0x5A]);
            b.sim.window(&[0x01, 0x02], &[0x03, 0x04]);
            // The parser is behind: everything below is still unread.
            b.sim.lose_events(why);
            let gap_ns = b.sim.now_ns();
            b.sim.window(&[0x11], &[0x22]);
            b.sim.window(&[0x33], &[0x44]);
            b.drain();
            b.assert_loss_first(gap_ns);
            assert_eq!(b.recs.iter().filter(|r| **r == Rec::Loss(why)).count(), 1);
            // Nothing after the gap was emitted, before or after the loss.
            let got: std::vec::Vec<_> = b.txs().collect();
            assert_eq!(got, [tx(&[0xA5], &[0x5A]), tx(&[1, 2], &[3, 4])]);
            // After the restart, capture carries on.
            b.sim.window(&[0x77], &[0x88]);
            b.drain();
            assert_eq!(b.txs().last(), Some(tx(&[0x77], &[0x88])));
            assert_eq!(b.losses(), 1);
        }
    }

    #[test]
    fn a_sampler_stall_is_reported_before_records_built_from_it() {
        let mut b = Bench::new();
        b.sim.window(&[0xA5], &[0x5A]);
        b.drain();
        b.sim.assert();
        b.sim.stall_words();
        let gap_ns = b.sim.now_ns();
        b.sim.bits(&[0x11], &[0x22]);
        b.sim.deassert();
        b.sim.window(&[0x33], &[0x44]);
        b.drain();
        b.assert_loss_first(gap_ns);
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got, [tx(&[0xA5], &[0x5A])]);
        assert_eq!(b.losses(), 1);
    }

    #[test]
    fn a_loss_once_stopped_is_reported_once() {
        let mut b = Bench::new();
        b.sim.stopped = true;
        b.sim.window(&[0xA5], &[0x5A]);
        b.sim.stall_words();
        b.sim.window(&[0x11], &[0x22]);
        b.drain();
        b.drain();
        b.parser.finish();
        b.drain();
        assert_eq!(b.losses(), 1);
        assert_eq!(b.sim.recoveries, 1);

        // Giving up on unread data at the end: one loss, then nothing.
        let mut b = Bench::new();
        b.sim.stopped = true;
        b.sim.window(&[0xA5], &[0x5A]);
        b.sim.window(&[0x11], &[0x22]);
        b.sim.window(&[0x33], &[0x44]);
        // The budget runs out after a couple of records.
        for _ in 0..2 {
            if let Drain::Out(out) = b.pump.next(&mut b.parser, &mut b.sim) {
                b.record(out);
            }
        }
        let loss = b
            .pump
            .abandon(&mut b.parser, &mut b.sim)
            .expect("data was left");
        b.recs.push(Rec::Loss(loss)).unwrap();
        b.drain();
        b.parser.finish();
        b.drain();
        assert_eq!(b.losses(), 1);
        // Nothing follows it: the unread windows were dropped.
        assert_eq!(b.recs.last(), Some(&Rec::Loss(Loss::Unread)));
    }

    #[test]
    fn a_single_edge_window_gets_its_bit_at_a_settle_point() {
        let mut b = Bench::new();
        b.sim.window(&[0xA5], &[0x5A]);
        b.drain();
        // One clock edge: the sampler is left waiting to mark it, and the
        // watcher flags the window empty.
        b.sim.one_edge(true, false);
        b.drain();
        // The sampler marks the next window after its first sample.
        b.sim.window(&[0x42], &[0x24]);
        b.sim.window(&[0x99], &[0x66]);
        b.drain();
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(
            got,
            [
                tx(&[0xA5], &[0x5A]),
                tx(&[0x80], &[0x00]), // one bit, DO high
                tx(&[0x42], &[0x24]),
                tx(&[0x99], &[0x66]),
            ]
        );
        assert_eq!(b.losses(), 0);
    }

    #[test]
    fn a_single_edge_window_after_an_idle_edge_marks_nothing() {
        let mut b = Bench::new();
        b.sim.one_edge(false, true);
        b.drain();
        // The owed marker lands after an idle sample: no window there.
        b.sim.sample(true, true);
        b.sim.window(&[0x42], &[0x24]);
        b.drain();
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got, [tx(&[0x00], &[0x80]), tx(&[0x42], &[0x24])]);
        assert_eq!(b.losses(), 0);
    }

    #[test]
    fn a_single_edge_window_without_a_settle_point_is_a_loss() {
        let mut b = Bench::new();
        b.sim.window(&[0xA5], &[0x5A]);
        let one_ns = b.sim.now_ns();
        b.sim.one_edge(true, false);
        b.sim.window(&[0x42], &[0x24]);
        b.sim.window(&[0x99], &[0x66]);
        b.drain();
        // The single-edge window and the next are reported lost before
        // either is emitted; the windows around them are intact.
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got, [tx(&[0xA5], &[0x5A]), tx(&[0x99], &[0x66])]);
        let at = b
            .recs
            .iter()
            .position(|r| matches!(r, Rec::Overflow(_)))
            .unwrap();
        for r in &b.recs[..at] {
            if let Rec::Tx { ts, .. } | Rec::Edge(ts) = r {
                assert!(*ts < one_ns);
            }
        }
        assert_eq!(b.losses(), 1);
    }

    #[test]
    fn clockless_windows_are_emitted_and_never_pile_up() {
        let mut b = Bench::new();
        b.sim.window(&[0xA5], &[0x5A]);
        b.drain();
        for _ in 0..200 {
            b.sim.clockless();
            b.drain();
            assert_eq!(b.sim.tail, b.sim.events.len());
        }
        b.sim.window(&[0x42], &[0x24]);
        b.drain();
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got.len(), 202);
        assert!(got[1..201].iter().all(|t| t.0.is_empty()));
        assert_eq!(got[201], tx(&[0x42], &[0x24]));
        assert_eq!(b.losses(), 0);
    }

    #[test]
    fn trailing_empty_windows_are_emitted() {
        let mut b = Bench::new();
        b.sim.window(&[0xA5], &[0x5A]);
        b.sim.clockless();
        b.sim.clockless();
        b.drain();
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got, [tx(&[0xA5], &[0x5A]), tx(&[], &[]), tx(&[], &[])]);
        assert_eq!(
            b.recs.iter().filter(|r| matches!(r, Rec::Edge(_))).count(),
            6
        );
        assert_eq!(b.losses(), 0);
    }

    #[test]
    fn a_clockless_window_then_a_window_without_a_settle_point_is_a_loss() {
        // The documented cost of the ambiguity: without a settle point in
        // between, a clockless window looks like a single-edge one.
        let mut b = Bench::new();
        b.sim.clockless();
        b.sim.window(&[0x42], &[0x24]);
        b.sim.window(&[0x99], &[0x66]);
        b.drain();
        let got: std::vec::Vec<_> = b.txs().collect();
        assert_eq!(got, [tx(&[0x99], &[0x66])]);
        assert_eq!(
            b.recs[0],
            Rec::Overflow(
                b.recs
                    .iter()
                    .find_map(|r| match r {
                        Rec::Edge(ts) => Some(*ts),
                        _ => None,
                    })
                    .unwrap()
            )
        );
        assert_eq!(b.losses(), 1);
    }

    #[test]
    fn a_deassert_racing_the_flag_is_a_desync_not_a_shift() {
        // A two-edge window whose deassert beats the sampler clearing the
        // window flag: flagged empty, yet it has its own marker. Without
        // the check every later window would go out one window off.
        for lagging in [true, false] {
            let mut b = Bench::new();
            b.sim.window(&[0xA5], &[0x5A]);
            b.drain();
            b.sim.two_edges_racing_deassert(0xC0, 0x40);
            if !lagging {
                b.drain();
            }
            b.sim.window(&[0x11], &[0x22]);
            b.sim.window(&[0x33], &[0x44]);
            b.sim.window(&[0x55], &[0x66]);
            b.drain();
            b.assert_txs_true();
            assert!(b.recs.contains(&Rec::Loss(Loss::Desync)), "{lagging}");
            // After the restart, capture carries on.
            b.sim.window(&[0x77], &[0x88]);
            b.drain();
            assert_eq!(b.txs().last(), Some(tx(&[0x77], &[0x88])));
            b.assert_txs_true();
        }
    }

    #[test]
    fn an_event_during_a_settle_point_cancels_it() {
        // A single-edge window starts and ends between the event count and
        // the flush: its sample is flushed, its events are not counted.
        // Settling then would give its bit to the clockless window before.
        let mut b = Bench::new();
        b.sim.window(&[0xA5], &[0x5A]);
        b.drain();
        b.sim.clockless();
        b.sim.during_settle = Some(|s: &mut Sim| s.one_edge(true, false));
        b.drain();
        b.drain();
        b.sim.window(&[0x42], &[0x24]);
        b.drain();
        b.assert_txs_true();
        assert!(b.losses() <= 1);
        assert_eq!(b.txs().next(), Some(tx(&[0xA5], &[0x5A])));
    }

    #[test]
    fn a_long_backlog_yields_between_steps() {
        // Long runs of other devices' traffic (clock edges with CS
        // deasserted) give the parser many words and nothing to send.
        let mut b = Bench::new();
        for _ in 0..4096 {
            b.sim.sample(true, false);
        }
        for n in 0..100u8 {
            b.sim.window(&[n, n ^ 0xFF], &[!n, n]);
        }
        let mut yields = 0;
        loop {
            match b.pump.next(&mut b.parser, &mut b.sim) {
                Drain::CaughtUp => break,
                Drain::Yield => yields += 1,
                Drain::Loss(l) => b.recs.push(Rec::Loss(l)).unwrap(),
                Drain::Out(out) => b.record(out),
            }
        }
        assert!(yields > 0);
        assert_eq!(b.txs().count(), 100);
        assert_eq!(b.losses(), 0);
        b.assert_txs_true();
    }

    #[test]
    fn abandon_with_nothing_unread_reports_nothing() {
        let mut b = Bench::new();
        b.sim.stopped = true;
        b.sim.window(&[0xA5], &[0x5A]);
        b.drain();
        assert_eq!(b.pump.abandon(&mut b.parser, &mut b.sim), None);
        assert_eq!(b.sim.recoveries, 0);
    }
}
