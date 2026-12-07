//! The self-test traffic: what the generator sends for a given seed, so
//! the host can check the capture against it.
//!
//! **Provisional** (M1): transaction `i` is 1 to 8 bytes long, with random
//! DO and DI bytes clocked full duplex, all from a xorshift32 seeded by the
//! `SelfTest` command.

use crate::exi;

/// Longest generated transaction, in bytes.
pub const MAX_BYTES: usize = 8;

/// One generated transaction: the same number of DO and DI bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transaction {
    /// Bytes per direction, 1 to [`MAX_BYTES`].
    pub len: usize,
    /// DO bytes (console to device); the first `len` are used.
    pub out: [u8; MAX_BYTES],
    /// DI bytes (device to console); the first `len` are used.
    pub inp: [u8; MAX_BYTES],
}

/// The generated transactions for one seed.
#[derive(Debug, Clone)]
pub struct Pattern {
    state: u32,
    remaining: u32,
}

impl Pattern {
    /// The traffic of `transactions` transactions from `seed`.
    pub fn new(seed: u32, transactions: u32) -> Self {
        Pattern {
            // xorshift32 must not start at 0.
            state: if seed == 0 { 0x9E37_79B9 } else { seed },
            remaining: transactions,
        }
    }

    fn next_random(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = x;
        x
    }
}

impl Iterator for Pattern {
    type Item = Transaction;

    fn next(&mut self) -> Option<Transaction> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let len = 1 + (self.next_random() as usize % MAX_BYTES);
        let mut tx = Transaction {
            len,
            out: [0; MAX_BYTES],
            inp: [0; MAX_BYTES],
        };
        for i in 0..len {
            let r = self.next_random();
            tx.out[i] = r as u8;
            tx.inp[i] = (r >> 8) as u8;
        }
        Some(tx)
    }
}

/// Generator FIFO words of one transaction: header plus 2 bits a bit time,
/// 16 bit times a word.
pub const MAX_WORDS: usize = 1 + (MAX_BYTES * 8 * 2).div_ceil(32);

/// Encode a transaction for the generator program
/// ([`programs::generator`](crate::programs::generator)): the bit count
/// minus 1, then 2-bit groups (DO in the low bit, DI in the high bit),
/// first bit in the low bits, in wire bit order ([`exi::MSB_FIRST`]).
/// Returns the words and how many are used.
pub fn generator_words(tx: &Transaction) -> ([u32; MAX_WORDS], usize) {
    let mut words = [0u32; MAX_WORDS];
    let bits = tx.len * 8;
    words[0] = bits as u32 - 1;
    for bit in 0..bits {
        let (byte, i) = (bit / 8, (bit % 8) as u32);
        let group = u32::from(exi::wire_bit(tx.out[byte], i))
            | (u32::from(exi::wire_bit(tx.inp[byte], i)) << 1);
        words[1 + bit / 16] |= group << (2 * (bit % 16));
    }
    (words, 1 + (bits * 2).div_ceil(32))
}

/// Feeds a [`Pattern`] into the generator FIFO a word at a time.
#[derive(Debug, Clone)]
pub struct Feed {
    pattern: Pattern,
    words: [u32; MAX_WORDS],
    len: usize,
    pos: usize,
}

impl Feed {
    /// Feed the traffic of `pattern`.
    pub fn new(pattern: Pattern) -> Self {
        Feed {
            pattern,
            words: [0; MAX_WORDS],
            len: 0,
            pos: 0,
        }
    }

    /// The next word, or `None` when every transaction has been fed.
    pub fn peek(&mut self) -> Option<u32> {
        if self.pos == self.len {
            let tx = self.pattern.next()?;
            (self.words, self.len) = generator_words(&tx);
            self.pos = 0;
        }
        Some(self.words[self.pos])
    }

    /// Consume the word [`Feed::peek`] returned.
    pub fn advance(&mut self) {
        self.pos += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_is_deterministic_and_bounded() {
        let a: heapless::Vec<Transaction, 64> = Pattern::new(7, 50).collect();
        let b: heapless::Vec<Transaction, 64> = Pattern::new(7, 50).collect();
        assert_eq!(a, b);
        assert_eq!(a.len(), 50);
        assert!(a.iter().all(|t| (1..=MAX_BYTES).contains(&t.len)));
        assert_ne!(a[0], Pattern::new(8, 1).next().unwrap());
    }

    #[test]
    fn generator_words_round_trip() {
        for tx in Pattern::new(1, 100) {
            let (words, n) = generator_words(&tx);
            assert_eq!(words[0] as usize + 1, tx.len * 8);
            assert!(words[n..].iter().all(|&w| w == 0));
            let mut out = [0u8; MAX_BYTES];
            let mut inp = [0u8; MAX_BYTES];
            for bit in 0..tx.len * 8 {
                let group = (words[1 + bit / 16] >> (2 * (bit % 16))) & 0b11;
                let (byte, i) = (bit / 8, (bit % 8) as u32);
                out[byte] = exi::put_wire_bit(out[byte], i, group & 1 != 0);
                inp[byte] = exi::put_wire_bit(inp[byte], i, group & 2 != 0);
            }
            assert_eq!(out[..tx.len], tx.out[..tx.len]);
            assert_eq!(inp[..tx.len], tx.inp[..tx.len]);
        }
    }

    #[test]
    fn feed_yields_every_word() {
        let mut feed = Feed::new(Pattern::new(3, 4));
        let mut count = 0;
        while feed.peek().is_some() {
            feed.advance();
            count += 1;
        }
        let expected: usize = Pattern::new(3, 4).map(|t| generator_words(&t).1).sum();
        assert_eq!(count, expected);
    }
}
