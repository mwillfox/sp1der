//! Deterministic synthetic captures for tests and fixtures.
//!
//! The traffic is **synthetic**: it exercises the format and the decoder
//! (chip selects, missing chip selects, repeats, long transfers, overflow,
//! truncation, unknown clock) but does not model any real device's
//! protocol. Byte values are arbitrary. Transfer sizes and clock speeds use
//! the `UNVERIFIED_*` constants from [`crate::exi`] only so the data looks
//! plausible; nothing checks them.
//!
//! The same seed always gives byte-identical output, on every platform.

use crate::exi::{UNVERIFIED_DMA_BLOCK_BYTES, UNVERIFIED_NOMINAL_SPEEDS_HZ};
use crate::model::{
    ChipSelect, OverflowRecord, PinAssignment, Record, Signal, Transaction, tx_flags,
};
use crate::sp1cap::{Capture, Header};

/// Seed of the committed sample capture `fixtures/synthetic-basic.sp1cap`.
pub const FIXTURE_SEED: u64 = 1;

/// Capture start time used by generated captures: 2026-11-30T00:00:00Z.
pub const SYNTH_START_UNIX_NS: i64 = 1_795_996_800_000_000_000;

/// Placeholder pin map for synthetic captures. These GPIO numbers are not
/// the SP1der board's real assignment, which does not exist yet.
pub const SYNTH_PIN_MAP: [(Signal, u8); 5] = [
    (Signal::CLK, 2),
    (Signal::DO, 3),
    (Signal::DI, 4),
    (Signal::CS, 5),
    (Signal::INT, 6),
];

/// xorshift64* generator: tiny, deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Avoid the all-zero state.
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo)
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() >> 56) as u8).collect()
    }
}

struct Builder {
    rng: Rng,
    now_ns: u64,
    records: Vec<Record>,
}

impl Builder {
    fn tx(&mut self, clock_hz: u32, cs: ChipSelect, flags: u8, out: Vec<u8>, inp: Vec<u8>) {
        let bytes = out.len().max(inp.len()) as u64;
        self.records.push(Record::Transaction(Transaction {
            timestamp_ns: self.now_ns,
            clock_hz,
            cs,
            flags,
            out,
            inp,
        }));
        let duration_ns = if clock_hz == 0 {
            bytes * 1_000
        } else {
            bytes * 8 * 1_000_000_000 / u64::from(clock_hz)
        };
        self.now_ns += duration_ns + self.rng.range(2_000, 20_000);
    }
}

/// Generate a synthetic capture from `seed`.
pub fn generate(seed: u64) -> Capture {
    let speeds = UNVERIFIED_NOMINAL_SPEEDS_HZ;
    let nominal = speeds[4];
    let mut b = Builder {
        rng: Rng::new(seed),
        now_ns: 0,
        records: Vec::new(),
    };
    let cs0 = ChipSelect(0);
    let cs1 = ChipSelect(1);
    let cs2 = ChipSelect(2);

    // Bursts on the shared lines with no visible chip select.
    for _ in 0..3 {
        let out = b.rng.bytes(4);
        let inp = b.rng.bytes(4);
        b.tx(nominal, ChipSelect::NONE, 0, out, inp);
    }
    // Command with a reply, then a write with nothing driven on DI.
    b.tx(
        nominal,
        cs2,
        0,
        vec![0, 0, 0, 0],
        vec![0x04, 0x02, 0x02, 0x00],
    );
    b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![]);
    // 40 identical repeats of that write: collapses to one line.
    for _ in 0..40 {
        b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![]);
    }
    // Different reply breaks the run.
    b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![0, 0, 0, 0x01]);
    // A single repeat on another device: not collapsed.
    b.tx(speeds[2], cs1, 0, vec![0x20, 0x00], vec![]);
    b.tx(speeds[2], cs1, 0, vec![0x20, 0x00], vec![]);
    // A block read: short command, long reply.
    let block = b.rng.bytes(UNVERIFIED_DMA_BLOCK_BYTES);
    b.tx(nominal, cs2, 0, vec![0xA0, 0x00, 0x01, 0x00], block);
    // Lost data is always reported.
    let ts = b.now_ns;
    b.records.push(Record::Overflow(OverflowRecord {
        timestamp_ns: ts,
        lost: 5,
    }));
    b.now_ns += 50_000;
    // A long transfer the analyzer stopped storing part-way through.
    let long = b.rng.bytes(16 * UNVERIFIED_DMA_BLOCK_BYTES);
    b.tx(
        nominal,
        cs2,
        tx_flags::TRUNCATED,
        vec![0xA0, 0x00, 0x02, 0x00],
        long,
    );
    // Unknown clock.
    b.tx(0, cs0, 0, vec![0x7F], vec![0xFF]);
    // Mixed random traffic.
    for i in 0..5 {
        let cs = if i % 2 == 0 { cs0 } else { cs1 };
        let n = b.rng.range(1, 5) as usize;
        let out = b.rng.bytes(n);
        let inp = b.rng.bytes(n);
        let speed = speeds[b.rng.range(0, speeds.len() as u64) as usize];
        b.tx(speed, cs, 0, out, inp);
    }
    // A run that ends the capture.
    for _ in 0..3 {
        b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![]);
    }

    Capture {
        header: Header {
            start_time_unix_ns: Some(SYNTH_START_UNIX_NS),
            nominal_clock_hz: Some(nominal),
            source: Some(format!("synthetic seed={seed}")),
            firmware: None,
            pin_map: Some(
                SYNTH_PIN_MAP
                    .iter()
                    .map(|&(signal, gpio)| PinAssignment { signal, gpio })
                    .collect(),
            ),
            unknown_fields: Vec::new(),
            field_order: Vec::new(),
            format_minor: 0,
        },
        records: b.records,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic() {
        assert_eq!(
            generate(7).to_bytes().unwrap(),
            generate(7).to_bytes().unwrap()
        );
        assert_ne!(
            generate(7).to_bytes().unwrap(),
            generate(8).to_bytes().unwrap()
        );
    }

    #[test]
    fn round_trips_and_timestamps_increase() {
        let cap = generate(FIXTURE_SEED);
        let bytes = cap.to_bytes().unwrap();
        let back = Capture::from_bytes(&bytes).unwrap();
        assert_eq!(back.records, cap.records);
        assert_eq!(back.to_bytes().unwrap(), bytes);
        let ts: Vec<u64> = cap
            .records
            .iter()
            .filter_map(Record::timestamp_ns)
            .collect();
        assert!(ts.windows(2).all(|w| w[0] < w[1]));
    }
}
