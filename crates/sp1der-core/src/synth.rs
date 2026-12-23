//! Deterministic synthetic captures for tests and fixtures.
//!
//! The traffic is **synthetic**: it exercises the format and the decoder
//! (chip selects, missing chip selects, repeats, long transfers, overflow,
//! truncation, unknown clock) but does not model any real device's
//! protocol. Byte values are mostly arbitrary. Device numbers, transfer
//! sizes, clock speeds and the one device-ID reply use the constants in
//! [`crate::exi`] only so the data looks plausible; nothing checks them.
//! Block lengths use [`UNVERIFIED_DMA_LENGTH_MULTIPLE_BYTES`], an
//! unverified fact.
//!
//! The same seed always gives byte-identical output, on every platform.

use crate::exi::{
    BBA_ID, IMMEDIATE_MAX_BYTES, NOMINAL_SPEEDS_HZ, ROM_RTC_SRAM_DEVICE, SLOT_A_DEVICE, SP1_DEVICE,
    UNVERIFIED_DMA_LENGTH_MULTIPLE_BYTES,
};
use crate::model::{
    ChipSelect, Edge, EdgeRecord, OverflowRecord, PinAssignment, Record, Signal, Transaction,
    tx_flags,
};
use crate::sp1cap::{Capture, Header};

/// Seed of the committed sample captures `fixtures/synthetic-basic.sp1cap`
/// and `fixtures/synthetic-edges.sp1cap`.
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
#[derive(Debug, Clone)]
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
        let t = Transaction {
            timestamp_ns: self.now_ns,
            clock_hz,
            cs,
            flags,
            out,
            inp,
        };
        self.now_ns += duration_ns(&t) + self.rng.range(2_000, 20_000);
        self.records.push(Record::Transaction(t));
    }
}

/// How long a synthetic transaction keeps the bus: 8 bit times per byte of
/// the longer side, or 1 us per byte when the clock is unknown.
fn duration_ns(t: &Transaction) -> u64 {
    let bytes = t.out.len().max(t.inp.len()) as u64;
    if t.clock_hz == 0 {
        bytes * 1_000
    } else {
        bytes * 8 * 1_000_000_000 / u64::from(t.clock_hz)
    }
}

/// Generate a synthetic capture from `seed`.
pub fn generate(seed: u64) -> Capture {
    let speeds = NOMINAL_SPEEDS_HZ;
    let nominal = speeds[4]; // 16 MHz (CLK field 4)
    let mut b = Builder {
        rng: Rng::new(seed),
        now_ns: 0,
        records: Vec::new(),
    };
    let cs0 = ChipSelect(SLOT_A_DEVICE);
    let cs1 = ChipSelect(ROM_RTC_SRAM_DEVICE);
    let cs2 = ChipSelect(SP1_DEVICE);

    // Bursts on the shared lines with no visible chip select.
    for _ in 0..3 {
        let out = b.rng.bytes(4);
        let inp = b.rng.bytes(4);
        b.tx(nominal, ChipSelect::NONE, 0, out, inp);
    }
    // Command with a reply (the BBA's device ID; synthetic: not the real
    // probe's speed or shape), then a write with nothing driven on DI.
    b.tx(
        nominal,
        cs2,
        0,
        vec![0, 0, 0, 0],
        BBA_ID.to_be_bytes().to_vec(),
    );
    b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![]);
    // 40 identical repeats of that write: collapses to one line.
    for _ in 0..40 {
        b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![]);
    }
    // Different reply breaks the run.
    b.tx(nominal, cs2, 0, vec![0x80, 0, 0, 0], vec![0, 0, 0, 0x01]);
    // A single repeat on another device, at 4 MHz (CLK field 2): not collapsed.
    b.tx(speeds[2], cs1, 0, vec![0x20, 0x00], vec![]);
    b.tx(speeds[2], cs1, 0, vec![0x20, 0x00], vec![]);
    // A block read: short command, long reply.
    let block = b.rng.bytes(UNVERIFIED_DMA_LENGTH_MULTIPLE_BYTES);
    b.tx(nominal, cs2, 0, vec![0xA0, 0x00, 0x01, 0x00], block);
    // Lost data is always reported.
    let ts = b.now_ns;
    b.records.push(Record::Overflow(OverflowRecord {
        timestamp_ns: ts,
        lost: 5,
    }));
    b.now_ns += 50_000;
    // A long transfer the analyzer stopped storing part-way through.
    let long = b.rng.bytes(16 * UNVERIFIED_DMA_LENGTH_MULTIPLE_BYTES);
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
            pin_map: Some(synth_pin_map()),
            unknown_fields: Vec::new(),
            field_order: Vec::new(),
            format_minor: 0,
        },
        records: b.records,
    }
}

/// Index, in [`generate`]'s records, of the transaction that
/// [`generate_with_edges`] follows with an INT pulse.
const INT_PULSE_AFTER: usize = 47;

/// [`generate`]'s capture with the edge records the analyzer adds: a CS
/// edge at the start and end of every transaction with a chip select
/// (falling at its timestamp, rising when its last byte ends), as the
/// firmware sends them. One INT pulse (falling, then rising 1 us later)
/// follows one transaction. Transactions with no chip select get no
/// edges. Edge polarity follows `crate::exi::UNVERIFIED_CS_ASSERT_EDGE`.
pub fn generate_with_edges(seed: u64) -> Capture {
    let mut cap = generate(seed);
    let assert = crate::exi::UNVERIFIED_CS_ASSERT_EDGE;
    let deassert = match assert {
        Edge::Falling => Edge::Rising,
        Edge::Rising => Edge::Falling,
    };
    let edge = |timestamp_ns, signal, edge| {
        Record::Edge(EdgeRecord {
            timestamp_ns,
            signal,
            edge,
        })
    };
    let mut records = Vec::with_capacity(cap.records.len() * 3);
    for (i, r) in cap.records.into_iter().enumerate() {
        let Record::Transaction(t) = &r else {
            records.push(r);
            continue;
        };
        let end = t.timestamp_ns + duration_ns(t);
        let framed = t.cs != ChipSelect::NONE;
        if framed {
            records.push(edge(t.timestamp_ns, Signal::CS, assert));
        }
        records.push(r);
        if framed {
            records.push(edge(end, Signal::CS, deassert));
        }
        if i == INT_PULSE_AFTER {
            // Transactions are at least 2 us apart, so the pulse fits in
            // the gap.
            records.push(edge(end + 500, Signal::INT, Edge::Falling));
            records.push(edge(end + 1_500, Signal::INT, Edge::Rising));
        }
    }
    cap.records = records;
    cap.header.source = Some(format!("synthetic seed={seed} with edges"));
    cap
}

fn synth_pin_map() -> Vec<PinAssignment> {
    SYNTH_PIN_MAP
        .iter()
        .map(|&(signal, gpio)| PinAssignment { signal, gpio })
        .collect()
}

/// Settings for [`Traffic`], a configurable synthetic traffic stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrafficConfig {
    /// Random seed. The same config always gives the same records.
    pub seed: u64,
    /// Clock every transaction runs at, in hertz (0 means unknown).
    pub clock_hz: u32,
    /// Chip selects to spread traffic across. [`ChipSelect::NONE`] adds
    /// bursts with no visible chip select. Empty means slot A only
    /// (`[ChipSelect(SLOT_A_DEVICE)]`).
    pub devices: Vec<ChipSelect>,
    /// Number of transactions to generate.
    pub transactions: u64,
    /// Idle time between transactions, in nanoseconds, drawn uniformly from
    /// `gap_ns.0..gap_ns.1` (a fixed gap when both are equal).
    pub gap_ns: (u64, u64),
}

impl Default for TrafficConfig {
    fn default() -> Self {
        TrafficConfig {
            seed: FIXTURE_SEED,
            clock_hz: NOMINAL_SPEEDS_HZ[4], // 16 MHz (CLK field 4)
            devices: vec![ChipSelect(SLOT_A_DEVICE), ChipSelect(SP1_DEVICE)],
            transactions: 1_000,
            gap_ns: (2_000, 20_000),
        }
    }
}

/// A deterministic stream of synthetic transactions, generated lazily.
///
/// Each transaction goes to a random device from
/// [`TrafficConfig::devices`] and is one of: a 4-byte command with a 4-byte
/// reply, a 4-byte write with nothing on DI, an exact repeat of that
/// device's previous transaction (so runs collapse in `sp1der decode`), or
/// a short command followed by a block read. Like [`generate`], the bytes
/// do not model any real device.
#[derive(Debug, Clone)]
pub struct Traffic {
    rng: Rng,
    cfg: TrafficConfig,
    now_ns: u64,
    produced: u64,
    last: Vec<(ChipSelect, Vec<u8>, Vec<u8>)>,
}

impl Traffic {
    /// Start a stream. A reversed gap range is swapped.
    pub fn new(mut cfg: TrafficConfig) -> Self {
        if cfg.devices.is_empty() {
            cfg.devices.push(ChipSelect(SLOT_A_DEVICE));
        }
        if cfg.gap_ns.0 > cfg.gap_ns.1 {
            cfg.gap_ns = (cfg.gap_ns.1, cfg.gap_ns.0);
        }
        Traffic {
            rng: Rng::new(cfg.seed),
            cfg,
            now_ns: 0,
            produced: 0,
            last: Vec::new(),
        }
    }

    /// The configuration in use.
    pub fn config(&self) -> &TrafficConfig {
        &self.cfg
    }

    /// The header for a capture of this stream: synthetic start time and
    /// pin map, the configured clock, and a `synthetic traffic seed=N`
    /// source.
    pub fn header(&self) -> Header {
        Header {
            start_time_unix_ns: Some(SYNTH_START_UNIX_NS),
            nominal_clock_hz: Some(self.cfg.clock_hz),
            source: Some(format!("synthetic traffic seed={}", self.cfg.seed)),
            pin_map: Some(synth_pin_map()),
            ..Header::default()
        }
    }
}

impl Iterator for Traffic {
    type Item = Record;

    fn next(&mut self) -> Option<Record> {
        if self.produced >= self.cfg.transactions {
            return None;
        }
        self.produced += 1;
        let devices = &self.cfg.devices;
        let cs = devices[self.rng.range(0, devices.len() as u64) as usize];
        let previous = self.last.iter().position(|(c, _, _)| *c == cs);
        let (out, inp) = match (self.rng.range(0, 8), previous) {
            (0..=3, Some(i)) => (self.last[i].1.clone(), self.last[i].2.clone()),
            (0..=1 | 4..=5, _) => {
                let out = self.rng.bytes(IMMEDIATE_MAX_BYTES);
                (out, self.rng.bytes(IMMEDIATE_MAX_BYTES))
            }
            (2..=3 | 6, _) => (self.rng.bytes(IMMEDIATE_MAX_BYTES), Vec::new()),
            _ => {
                let out = vec![0xA0, 0x00, self.rng.range(0, 256) as u8, 0x00];
                (out, self.rng.bytes(UNVERIFIED_DMA_LENGTH_MULTIPLE_BYTES))
            }
        };
        match previous {
            Some(i) => self.last[i] = (cs, out.clone(), inp.clone()),
            None => self.last.push((cs, out.clone(), inp.clone())),
        }
        let t = Transaction {
            timestamp_ns: self.now_ns,
            clock_hz: self.cfg.clock_hz,
            cs,
            flags: 0,
            out,
            inp,
        };
        let (lo, hi) = self.cfg.gap_ns;
        let gap = if hi > lo { self.rng.range(lo, hi) } else { lo };
        self.now_ns = self
            .now_ns
            .saturating_add(duration_ns(&t))
            .saturating_add(gap);
        Some(Record::Transaction(t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_is_deterministic_and_bounded() {
        let cfg = TrafficConfig {
            transactions: 200,
            ..TrafficConfig::default()
        };
        let a: Vec<Record> = Traffic::new(cfg.clone()).collect();
        let b: Vec<Record> = Traffic::new(cfg.clone()).collect();
        assert_eq!(a.len(), 200);
        assert_eq!(a, b);
        let c: Vec<Record> = Traffic::new(TrafficConfig { seed: 2, ..cfg }).collect();
        assert_ne!(a, c);
        let ts: Vec<u64> = a.iter().filter_map(Record::timestamp_ns).collect();
        assert!(ts.windows(2).all(|w| w[0] < w[1]));
        // Repeats exist, so decode has runs to collapse.
        assert!(a.windows(2).any(|w| match (&w[0], &w[1]) {
            (Record::Transaction(x), Record::Transaction(y)) => x.same_traffic(y),
            _ => false,
        }));
    }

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
    fn edges_frame_every_chip_select_window() {
        let plain = generate(FIXTURE_SEED).records;
        let cap = generate_with_edges(FIXTURE_SEED);
        let bytes = cap.to_bytes().unwrap();
        assert_eq!(Capture::from_bytes(&bytes).unwrap().records, cap.records);
        // Without its edges, it is the plain capture.
        let stripped: Vec<Record> = cap
            .records
            .iter()
            .filter(|r| !matches!(r, Record::Edge(_)))
            .cloned()
            .collect();
        assert_eq!(stripped, plain);
        let framed = plain
            .iter()
            .filter(|r| matches!(r, Record::Transaction(t) if t.cs != ChipSelect::NONE))
            .count();
        let edges: Vec<&EdgeRecord> = cap
            .records
            .iter()
            .filter_map(|r| match r {
                Record::Edge(e) => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(edges.len(), 2 * framed + 2);
        assert_eq!(edges.iter().filter(|e| e.signal == Signal::INT).count(), 2);
        // Timestamps never go backwards.
        let ts: Vec<u64> = cap
            .records
            .iter()
            .filter_map(Record::timestamp_ns)
            .collect();
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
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
