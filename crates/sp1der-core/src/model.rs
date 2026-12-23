//! Generic EXI transaction model.
//!
//! A transaction is one chip-select window (or one clock burst when no chip
//! select is visible): the bytes the console sent on DO, the bytes the device
//! sent on DI, when it started, and the measured clock. Nothing here knows
//! about specific devices; device decoders build on top of this.

pub use sp1der_proto::{
    ChipSelect, Edge, EdgeRecord, OverflowRecord, PinAssignment, Signal, tx_flags,
};

/// One EXI transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    /// Start time in nanoseconds since the capture started.
    pub timestamp_ns: u64,
    /// Measured clock frequency in hertz, or 0 if unknown.
    pub clock_hz: u32,
    /// Chip select that framed the transaction.
    pub cs: ChipSelect,
    /// Bits from [`tx_flags`]. Unknown bits are preserved.
    pub flags: u8,
    /// Bytes sent by the console (DO). Empty if not captured.
    pub out: Vec<u8>,
    /// Bytes sent by the device (DI). Empty if not driven or not captured.
    pub inp: Vec<u8>,
}

impl Transaction {
    /// Whether two transactions carry identical traffic: same chip select,
    /// flags, DO bytes and DI bytes. Timestamps and clock estimates are
    /// ignored, so repeated polls collapse even if the clock estimate
    /// jitters.
    pub fn same_traffic(&self, other: &Transaction) -> bool {
        self.cs == other.cs
            && self.flags == other.flags
            && self.out == other.out
            && self.inp == other.inp
    }
}

/// One record from a capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// An EXI transaction.
    Transaction(Transaction),
    /// Capture data was lost at this point.
    Overflow(OverflowRecord),
    /// A signal changed level. The analyzer records one for each chip
    /// select edge, so each transaction's window has exact start and end
    /// times, and one for each INT edge.
    Edge(EdgeRecord),
    /// A record kind this version does not understand. Kept so files
    /// round-trip unchanged.
    Unknown {
        /// The record kind byte.
        kind: u8,
        /// The raw body.
        body: Vec<u8>,
    },
}

impl Record {
    /// Shorthand for a transaction record with no flags.
    pub fn tx(timestamp_ns: u64, clock_hz: u32, cs: ChipSelect, out: &[u8], inp: &[u8]) -> Record {
        Record::Transaction(Transaction {
            timestamp_ns,
            clock_hz,
            cs,
            flags: 0,
            out: out.to_vec(),
            inp: inp.to_vec(),
        })
    }

    /// The record's timestamp, if it has one.
    pub fn timestamp_ns(&self) -> Option<u64> {
        match self {
            Record::Transaction(t) => Some(t.timestamp_ns),
            Record::Overflow(o) => Some(o.timestamp_ns),
            Record::Edge(e) => Some(e.timestamp_ns),
            Record::Unknown { .. } => None,
        }
    }
}
