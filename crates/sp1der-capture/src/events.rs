//! The queue that carries CS watcher events from the interrupt that reads
//! them to the parser, and remembers where events were lost.
//!
//! Single producer (the interrupt), single consumer (the capture loop),
//! lock-free. Each entry is the watcher's word and the low 32 bits of the
//! device clock, in microseconds, when the interrupt read it.
//!
//! **Gaps.** When the queue is full, or the producer sees that the watcher
//! stalled on a full FIFO, events are missing from that point on. The queue
//! records the position of the first such gap. The consumer gets every
//! event before it, then [`EventQueue::peek`] returns the loss, so the
//! capture loop reports it before any record that depends on a later event.

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use crate::stream::Loss;

const NO_GAP: u8 = 0;
const GAP_FULL: u8 = 1;
const GAP_STALL: u8 = 2;

/// A queue of `N` CS watcher events (`N` a power of two).
pub struct EventQueue<const N: usize> {
    words: [AtomicU32; N],
    stamps: [AtomicU32; N],
    head: AtomicU32,
    tail: AtomicU32,
    /// `NO_GAP`, or why events are missing from `gap_at` on.
    gap: AtomicU8,
    gap_at: AtomicU32,
}

impl<const N: usize> EventQueue<N> {
    const CHECK: () = assert!(N.is_power_of_two() && N <= 1 << 31);

    /// An empty queue.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        let () = Self::CHECK;
        EventQueue {
            words: [const { AtomicU32::new(0) }; N],
            stamps: [const { AtomicU32::new(0) }; N],
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            gap: AtomicU8::new(NO_GAP),
            gap_at: AtomicU32::new(0),
        }
    }

    /// Producer: add an event read at `stamp_us`. If the queue is full the
    /// event is dropped and a gap recorded.
    pub fn push(&self, word: u32, stamp_us: u32) {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) as usize >= N {
            self.mark(head, GAP_FULL);
            return;
        }
        let i = head as usize % N;
        self.words[i].store(word, Ordering::Relaxed);
        self.stamps[i].store(stamp_us, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }

    /// Producer: events are missing from here on, because the watcher
    /// stalled on a full FIFO.
    pub fn mark_stall(&self) {
        self.mark(self.head.load(Ordering::Relaxed), GAP_STALL);
    }

    fn mark(&self, at: u32, why: u8) {
        // Only the first gap matters: the capture restarts at it.
        if self.gap.load(Ordering::Relaxed) == NO_GAP {
            self.gap_at.store(at, Ordering::Relaxed);
            self.gap.store(why, Ordering::Release);
        }
    }

    /// Consumer: the oldest event and its stamp, `Ok(None)` if there is
    /// none, or the loss if the next event is past a gap.
    pub fn peek(&self) -> Result<Option<(u32, u32)>, Loss> {
        let tail = self.tail.load(Ordering::Relaxed);
        // `head` before `gap`: the producer marks a gap before it pushes
        // the event after it, so an event seen here has its gap seen too.
        // (Loading `gap` first lets the producer mark and push in between,
        // and the event past the gap would be returned.)
        let head = self.head.load(Ordering::Acquire);
        if let Some(loss) = self.gap_reached(tail) {
            return Err(loss);
        }
        if tail == head {
            return Ok(None);
        }
        let i = tail as usize % N;
        Ok(Some((
            self.words[i].load(Ordering::Relaxed),
            self.stamps[i].load(Ordering::Relaxed),
        )))
    }

    /// The loss, if the consumer is at the gap or past it. "Past" can only
    /// happen if a gap was missed; it still reports, so no event after a
    /// gap is ever returned.
    fn gap_reached(&self, tail: u32) -> Option<Loss> {
        let why = self.gap.load(Ordering::Acquire);
        if why == NO_GAP {
            return None;
        }
        let at = self.gap_at.load(Ordering::Relaxed);
        if (at.wrapping_sub(tail) as i32) > 0 {
            return None;
        }
        Some(if why == GAP_FULL {
            Loss::EventQueue
        } else {
            Loss::FifoStall
        })
    }

    /// Consumer: whether the newest waiting event (before any gap) is a
    /// deassert, or `None` if no event is waiting.
    pub fn newest_is_deassert(&self) -> Option<bool> {
        let n = self.len();
        if n == 0 {
            return None;
        }
        let i = self.tail.load(Ordering::Relaxed).wrapping_add(n - 1) as usize % N;
        Some(self.words[i].load(Ordering::Relaxed) & 1 != 0)
    }

    /// Consumer: drop the event [`EventQueue::peek`] returned.
    pub fn pop(&self) {
        let tail = self.tail.load(Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
    }

    /// Consumer: events waiting, not counting any past a gap.
    pub fn len(&self) -> u32 {
        let tail = self.tail.load(Ordering::Relaxed);
        let waiting = self.head.load(Ordering::Acquire).wrapping_sub(tail);
        if self.gap.load(Ordering::Acquire) == NO_GAP {
            return waiting;
        }
        let before_gap = self.gap_at.load(Ordering::Relaxed).wrapping_sub(tail) as i32;
        waiting.min(before_gap.max(0) as u32)
    }

    /// Consumer: whether no event is waiting and there is no gap.
    pub fn is_empty(&self) -> bool {
        self.gap.load(Ordering::Acquire) == NO_GAP
            && self.tail.load(Ordering::Relaxed) == self.head.load(Ordering::Acquire)
    }

    /// Consumer: whether events were lost since the last clear.
    pub fn has_gap(&self) -> Option<Loss> {
        match self.gap.load(Ordering::Acquire) {
            NO_GAP => None,
            GAP_FULL => Some(Loss::EventQueue),
            _ => Some(Loss::FifoStall),
        }
    }

    /// Drop every event and forget the gap. Only while the producer is
    /// quiet (the watcher stopped and its FIFO empty).
    pub fn clear(&self) {
        self.tail
            .store(self.head.load(Ordering::Acquire), Ordering::Release);
        self.gap.store(NO_GAP, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_reports_the_gap_after_the_events_before_it() {
        let q = EventQueue::<4>::new();
        for w in 0..6 {
            q.push(w, 0);
        }
        // 4 kept; events 4 and 5 lost.
        assert_eq!(q.len(), 4);
        for w in 0..2 {
            assert_eq!(q.peek(), Ok(Some((w, 0))));
            q.pop();
        }
        // Room again: event 6 is queued, but after the gap.
        q.push(6, 0);
        assert_eq!(q.len(), 2);
        for w in 2..4 {
            assert_eq!(q.peek(), Ok(Some((w, 0))));
            q.pop();
        }
        assert_eq!(q.peek(), Err(Loss::EventQueue));
        assert_eq!(q.len(), 0);
        assert_eq!(q.has_gap(), Some(Loss::EventQueue));
        q.clear();
        assert_eq!(q.peek(), Ok(None));
        assert!(q.is_empty());
    }

    #[test]
    fn a_gap_marked_while_peek_runs_is_still_reported() {
        // The interleaving the old `peek` got wrong: the consumer finds the
        // queue empty, then the producer marks a stall and pushes the next
        // event before the consumer looks again.
        let q = EventQueue::<8>::new();
        assert_eq!(q.peek(), Ok(None));
        q.mark_stall();
        q.push(7, 0);
        assert_eq!(q.peek(), Err(Loss::FifoStall));
        assert_eq!(q.len(), 0);
        assert_eq!(q.newest_is_deassert(), None);
        // A consumer that somehow got past the gap still sees the loss,
        // never the events after it.
        let q = EventQueue::<8>::new();
        q.push(1, 0);
        q.push(3, 0);
        q.pop();
        q.pop();
        q.gap_at.store(1, Ordering::Relaxed);
        q.gap.store(GAP_STALL, Ordering::Release);
        q.push(5, 0);
        assert_eq!(q.peek(), Err(Loss::FifoStall));
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn newest_waiting_event() {
        let q = EventQueue::<4>::new();
        assert_eq!(q.newest_is_deassert(), None);
        q.push(0b100, 0); // assert
        assert_eq!(q.newest_is_deassert(), Some(false));
        q.push(0b101, 0); // deassert
        assert_eq!(q.newest_is_deassert(), Some(true));
    }

    #[test]
    fn a_stall_gap_sits_where_it_was_marked() {
        let q = EventQueue::<8>::new();
        q.push(1, 0);
        q.mark_stall();
        q.push(2, 0);
        q.mark_stall(); // only the first gap counts
        assert_eq!(q.peek(), Ok(Some((1, 0))));
        q.pop();
        assert_eq!(q.peek(), Err(Loss::FifoStall));
        assert!(!q.is_empty());
    }
}
