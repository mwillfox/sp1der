//! Generic EXI decoder: one compact line per transaction.
//!
//! Line format (see `docs/architecture.md`, "CLI"):
//!
//! ```text
//! #0012  +1.204ms  cs2  27.0MHz  out 00 00 00 00 | in 04 02 02 00
//! #0013  +1.209ms  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --
//! #0014  +1.215ms  cs2  x37 identical, next at +3.410ms
//! ```
//!
//! - `#0012` is the record's index in the file (0-based, counting every
//!   record), so it stays stable under filters and paging.
//! - The time is relative to the capture start.
//! - `cs2` is the chip select; `cs-` means no chip select was visible.
//! - The clock is the measured estimate; `?MHz` means unknown.
//! - DO and DI bytes line up column by column (byte `i` of each direction
//!   is clocked at the same time). The shorter side is padded with `--`
//!   (not driven or not captured). Both are cut to
//!   [`DecodeOptions::max_bytes`] columns; a side with more bytes ends in a
//!   `+N` count of the bytes not shown.
//! - A run of two or more transactions identical to the one before (see
//!   [`Transaction::same_traffic`]) collapses into one `xN identical` line,
//!   giving the time of the next shown record after the run (its index if
//!   it has no timestamp), `to end of capture` when nothing follows it, or
//!   `to end of readable data` when reading stopped on an error.
//!
//! **Edge records.** The analyzer records two chip select edges per
//! transaction. They are hidden by default ([`DecodeOptions::edges`]) and
//! counted in [`DecodeSummary::edges_hidden`], so a capture with edge
//! records decodes to the same transaction lines, and the same collapsing,
//! as one without. Shown, each is one line:
//!
//! ```text
//! #0013  +1.209ms  edge CS falling
//! ```
//!
//! Edge records never reset the collapse base, shown or hidden. When shown,
//! the CS edges between the transactions of a collapsed run fold into the
//! run line as a count (`x37 identical (74 edges), ...`); the edges before
//! the run's first transaction and after its last one print as usual, since
//! they belong to the transactions around the run. Any other shown edge
//! (INT) ends the run and prints in order, so an interrupt is never hidden
//! inside a count; the repeats after it start a new run.
//!
//! Output is bounded: at most [`DecodeOptions::limit`] lines, after which
//! [`DecodeSummary::next_offset`] says where to continue.

use std::io::Write;

use sp1der_proto::{ChipSelect, Edge, EdgeRecord, Signal, tx_flags};

use crate::exi::UNVERIFIED_CS_ASSERT_EDGE;
use crate::model::{Record, Transaction};
use crate::sp1cap::{CaptureError, Header};
use crate::text;

/// Default maximum number of output lines.
pub const DEFAULT_LIMIT: usize = 200;

/// Default maximum number of byte columns shown per direction.
pub const DEFAULT_MAX_BYTES: usize = 16;

/// Minimum number of identical repeats that collapse into one line. A
/// single repeat prints normally, since collapsing it saves nothing.
pub const MIN_COLLAPSE_RUN: u64 = 2;

/// Most edge records the decoder holds back while it waits for the next
/// transaction (to filter them by chip select, or to fold them into a
/// collapsed run). Past this many in a row, the held edges are released as
/// if a non-repeating record had arrived: they print, and a pending run
/// ends at the first of them. Two edges per transaction is normal, so this
/// is reached only by unusual captures (for example a long burst of INT
/// edges), and it bounds memory on hostile input.
pub const MAX_HELD_EDGES: usize = 64;

/// What to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeOptions {
    /// Skip records whose index is below this.
    pub offset: u64,
    /// Maximum number of lines to print. At least one line is printed when
    /// there is anything to print, even if this is 0.
    pub limit: usize,
    /// Show only transactions with this chip select. Overflow and unknown
    /// records are always shown, because they affect every device.
    ///
    /// Edge records carry a signal, not a chip select. A CS edge is kept
    /// when the transaction it bounds has this chip select: an assert edge
    /// (see [`UNVERIFIED_CS_ASSERT_EDGE`]) bounds the next transaction, a
    /// deassert edge the previous one. A CS edge with no such neighbour (at
    /// the start or end of the capture, next to an overflow, or next to a
    /// transaction with no chip select) is kept, like an overflow. Edges on
    /// other signals (INT) are not tied to a chip select and are always
    /// kept.
    pub cs: Option<ChipSelect>,
    /// Collapse runs of identical transactions.
    pub collapse: bool,
    /// Maximum byte columns per direction (at least 1).
    pub max_bytes: usize,
    /// Print edge records. When false (the default) they are skipped and
    /// counted in [`DecodeSummary::edges_hidden`].
    pub edges: bool,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        DecodeOptions {
            offset: 0,
            limit: DEFAULT_LIMIT,
            cs: None,
            collapse: true,
            max_bytes: DEFAULT_MAX_BYTES,
            edges: false,
        }
    }
}

/// What a decode run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecodeSummary {
    /// Lines written.
    pub lines: usize,
    /// Records read from the input, including skipped and filtered ones.
    pub records_read: u64,
    /// When the line limit stopped output early: the index of the first
    /// record not shown. Pass it as the next offset to continue.
    pub next_offset: Option<u64>,
    /// The requested offset (non-zero) is at or past the end of the
    /// capture, so nothing could be shown.
    pub offset_past_end: bool,
    /// Edge records skipped because [`DecodeOptions::edges`] is off. Counts
    /// only edges the chip select filter keeps and, when the limit stopped
    /// output, only those before [`DecodeSummary::next_offset`].
    pub edges_hidden: u64,
}

/// A decode that stopped on an error, with what it did before the error.
///
/// Lines decoded before the error were already written, and `summary`
/// (including [`DecodeSummary::next_offset`]) describes them, so callers can
/// still print a continuation hint before reporting the error.
#[derive(Debug)]
pub struct DecodeFailure {
    /// The read or write error.
    pub error: CaptureError,
    /// What was decoded before the error.
    pub summary: DecodeSummary,
}

impl std::fmt::Display for DecodeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for DecodeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// What follows a collapsed run.
enum RunEnd {
    /// Another shown record, at this index and (if it has one) timestamp.
    Next { index: u64, ts: Option<u64> },
    /// The capture ended cleanly.
    EndOfCapture,
    /// Reading stopped on an error; there may be more data we can't read.
    EndOfReadable,
}

/// Format one transaction line.
pub fn format_transaction(index: u64, t: &Transaction, max_bytes: usize) -> String {
    let mut s = format!(
        "#{index:04}  {}  {}  {}  ",
        text::rel_time(t.timestamp_ns),
        format_cs(t.cs),
        text::hz(t.clock_hz)
    );
    let n = t.out.len().max(t.inp.len());
    if n == 0 {
        s.push_str("(no data)");
    } else {
        let shown = n.min(max_bytes.max(1));
        s.push_str("out ");
        text::hex_cols(&mut s, &t.out, shown);
        if t.out.len() > shown {
            s.push_str(&format!(" +{}", t.out.len() - shown));
        }
        s.push_str(" | in ");
        text::hex_cols(&mut s, &t.inp, shown);
        if t.inp.len() > shown {
            s.push_str(&format!(" +{}", t.inp.len() - shown));
        }
    }
    if t.flags & tx_flags::TRUNCATED != 0 {
        s.push_str("  [truncated]");
    }
    let unknown = t.flags & !tx_flags::TRUNCATED;
    if unknown != 0 {
        s.push_str(&format!("  [flags {unknown:#04x}]"));
    }
    s
}

/// Format a chip select as `cs2`, or `cs-` for none.
pub fn format_cs(cs: ChipSelect) -> String {
    match cs.device() {
        Some(n) => format!("cs{n}"),
        None => "cs-".to_string(),
    }
}

/// Format one edge line: `#0013  +1.209ms  edge CS falling`. A signal id
/// with no name prints as `sigN`.
pub fn format_edge(index: u64, e: &EdgeRecord) -> String {
    let signal = match e.signal.name() {
        Some(name) => name.to_string(),
        None => format!("sig{}", e.signal.0),
    };
    let dir = match e.edge {
        Edge::Falling => "falling",
        Edge::Rising => "rising",
    };
    format!(
        "#{index:04}  {}  edge {signal} {dir}",
        text::rel_time(e.timestamp_ns)
    )
}

/// Format any record as one line.
pub fn format_record(index: u64, record: &Record, max_bytes: usize) -> String {
    match record {
        Record::Transaction(t) => format_transaction(index, t, max_bytes),
        Record::Overflow(o) => {
            let what = if o.lost == 0 {
                "unknown number of transactions lost".to_string()
            } else {
                format!("{} transactions lost", o.lost)
            };
            format!(
                "#{index:04}  {}  OVERFLOW  {what}",
                text::rel_time(o.timestamp_ns)
            )
        }
        Record::Edge(e) => format_edge(index, e),
        Record::Unknown { kind, body } => {
            format!(
                "#{index:04}  unknown record kind {kind:#04x} ({} bytes), skipped",
                body.len()
            )
        }
    }
}

/// The footer line that says how many edge records were hidden:
/// `-- 120 edge records hidden; --edges shows them`.
pub fn edges_hidden_line(hidden: u64) -> String {
    let what = if hidden == 1 { "record" } else { "records" };
    format!("-- {hidden} edge {what} hidden; --edges shows them")
}

/// Maximum characters shown from a header string (source, firmware).
pub const HEADER_MAX_CHARS: usize = 64;

/// Maximum pin map entries shown in the header line.
pub const HEADER_MAX_PINS: usize = 16;

/// One-line summary of a capture header, starting with `#`.
///
/// Headers are untrusted input, so the line is bounded: strings are cut to
/// [`HEADER_MAX_CHARS`] characters and the pin map to [`HEADER_MAX_PINS`]
/// entries, each with a count of what was left out.
pub fn header_line(version: (u16, u16), h: &Header) -> String {
    let mut s = format!("# sp1cap {}.{}", version.0, version.1);
    let opt = |v: &Option<String>| {
        v.as_deref()
            .map(|v| text::bounded(v, HEADER_MAX_CHARS))
            .unwrap_or_else(|| "-".into())
    };
    s.push_str(&format!("  source={}", opt(&h.source)));
    s.push_str(&format!("  fw={}", opt(&h.firmware)));
    match h.nominal_clock_hz {
        Some(hz) => s.push_str(&format!("  nominal={}", text::hz(hz))),
        None => s.push_str("  nominal=-"),
    }
    match h.start_time_unix_ns {
        Some(t) => s.push_str(&format!("  start={}", text::utc(t))),
        None => s.push_str("  start=-"),
    }
    if let Some(pin_map) = h.pin_map.as_ref().filter(|p| !p.is_empty()) {
        let mut pins: Vec<String> = pin_map
            .iter()
            .take(HEADER_MAX_PINS)
            .map(|p| match p.signal.name() {
                Some(name) => format!("{name}:{}", p.gpio),
                None => format!("sig{}:{}", p.signal.0, p.gpio),
            })
            .collect();
        if pin_map.len() > HEADER_MAX_PINS {
            pins.push(format!("+{} more", pin_map.len() - HEADER_MAX_PINS));
        }
        s.push_str(&format!("  pins={}", pins.join(",")));
    }
    if !h.unknown_fields.is_empty() {
        s.push_str(&format!("  unknown_fields={}", h.unknown_fields.len()));
    }
    s
}

struct Run {
    first_index: u64,
    first: Transaction,
    count: u64,
    /// Shown CS edge records folded into the run line.
    edges: u64,
    /// [`DecodeSummary::edges_hidden`] when the run started. If output
    /// stops at the run, edges hidden after its start are not counted:
    /// they come after the continuation offset.
    hidden_before: u64,
}

/// Whether to go on decoding. `Stop` means the line limit was reached and
/// [`DecodeSummary::next_offset`] is set.
#[derive(PartialEq, Eq)]
enum Flow {
    Go,
    Stop,
}

/// Decoder state. Records flow through two holding areas, both bounded by
/// [`MAX_HELD_EDGES`] and both holding only edge records:
///
/// - `waiting`: edges whose chip select is not known yet. Under a chip
///   select filter a CS assert edge waits for the transaction after it,
///   and the edges after it queue behind it to keep their order.
/// - `held`: shown edges after the collapse base. If the next shown
///   transaction repeats the base, they fold into the run; otherwise they
///   print before it.
struct Decoder<'a, W> {
    out: &'a mut W,
    opts: &'a DecodeOptions,
    summary: &'a mut DecodeSummary,
    /// Last transaction printed (or collapsed into), for repeat detection.
    base: Option<Transaction>,
    run: Option<Run>,
    /// Chip select of the record before the waiting edges, when it is a
    /// transaction with a chip select.
    prev_cs: Option<ChipSelect>,
    waiting: Vec<(u64, EdgeRecord)>,
    held: Vec<(u64, EdgeRecord)>,
}

impl<W: Write> Decoder<'_, W> {
    /// Write a line for record `index` unless the limit is reached, in
    /// which case `index` becomes the continuation offset.
    fn line(&mut self, index: u64, s: &str) -> Result<Flow, CaptureError> {
        if self.summary.lines >= self.opts.limit.max(1) {
            self.summary.next_offset = Some(index);
            return Ok(Flow::Stop);
        }
        writeln!(self.out, "{s}")?;
        self.summary.lines += 1;
        Ok(Flow::Go)
    }

    /// Print the pending run, if any, then the held edges.
    fn release(&mut self, end: RunEnd) -> Result<Flow, CaptureError> {
        if let Some(run) = self.run.take() {
            let end = match self.held.first() {
                Some((index, e)) => RunEnd::Next {
                    index: *index,
                    ts: Some(e.timestamp_ns),
                },
                None => end,
            };
            if self.flush_run(run, end)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        for (index, e) in std::mem::take(&mut self.held) {
            if self.line(index, &format_edge(index, &e))? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::Go)
    }

    /// Print a run as one line (or, for a single repeat, as itself).
    fn flush_run(&mut self, run: Run, end: RunEnd) -> Result<Flow, CaptureError> {
        if run.count < MIN_COLLAPSE_RUN {
            // Only one repeat: print it as a normal line.
            let line = format_transaction(run.first_index, &run.first, self.opts.max_bytes);
            return self.run_line(&run, &line);
        }
        let tail = match end {
            RunEnd::Next { ts: Some(ts), .. } => format!("next at {}", text::rel_time(ts)),
            RunEnd::Next { index, ts: None } => format!("next at #{index:04}"),
            RunEnd::EndOfCapture => "to end of capture".to_string(),
            RunEnd::EndOfReadable => "to end of readable data".to_string(),
        };
        let edges = match run.edges {
            0 => String::new(),
            1 => " (1 edge)".to_string(),
            n => format!(" ({n} edges)"),
        };
        let line = format!(
            "#{:04}  {}  {}  x{} identical{edges}, {tail}",
            run.first_index,
            text::rel_time(run.first.timestamp_ns),
            format_cs(run.first.cs),
            run.count,
        );
        self.run_line(&run, &line)
    }

    fn run_line(&mut self, run: &Run, line: &str) -> Result<Flow, CaptureError> {
        let flow = self.line(run.first_index, line)?;
        if flow == Flow::Stop {
            self.summary.edges_hidden = run.hidden_before;
        }
        Ok(flow)
    }

    /// Whether the chip select filter keeps an edge, given the chip selects
    /// of the transactions before and after it (`None` when unknown).
    fn keeps(&self, e: &EdgeRecord, next_cs: Option<ChipSelect>) -> bool {
        let Some(filter) = self.opts.cs else {
            return true;
        };
        if e.signal != Signal::CS {
            return true;
        }
        let owner = if e.edge == UNVERIFIED_CS_ASSERT_EDGE {
            next_cs
        } else {
            self.prev_cs
        };
        owner.is_none_or(|cs| cs == filter)
    }

    /// Whether an edge must wait for the next transaction before the chip
    /// select filter can decide on it.
    fn must_wait(&self, e: &EdgeRecord) -> bool {
        self.opts.cs.is_some() && e.signal == Signal::CS && e.edge == UNVERIFIED_CS_ASSERT_EDGE
    }

    fn edge(&mut self, index: u64, e: EdgeRecord) -> Result<Flow, CaptureError> {
        if self.waiting.is_empty() && !self.must_wait(&e) {
            let keep = self.keeps(&e, None);
            return self.filtered_edge(index, e, keep);
        }
        self.waiting.push((index, e));
        if self.waiting.len() > MAX_HELD_EDGES {
            return self.resolve_waiting(None);
        }
        Ok(Flow::Go)
    }

    /// Decide on the waiting edges, now that the transaction after them is
    /// known (`next_cs`), or that none follows directly (`None`).
    fn resolve_waiting(&mut self, next_cs: Option<ChipSelect>) -> Result<Flow, CaptureError> {
        for (index, e) in std::mem::take(&mut self.waiting) {
            let keep = self.keeps(&e, next_cs);
            if self.filtered_edge(index, e, keep)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::Go)
    }

    /// An edge the chip select filter has decided on.
    fn filtered_edge(
        &mut self,
        index: u64,
        e: EdgeRecord,
        keep: bool,
    ) -> Result<Flow, CaptureError> {
        if !keep {
            return Ok(Flow::Go);
        }
        if !self.opts.edges {
            self.summary.edges_hidden += 1;
            return Ok(Flow::Go);
        }
        if self.opts.collapse && self.base.is_some() {
            self.held.push((index, e));
            // Only CS edges fold into a run: any other edge (an interrupt)
            // ends it and prints, in order, with the edges held before it.
            if e.signal != Signal::CS || self.held.len() > MAX_HELD_EDGES {
                return self.release(RunEnd::EndOfCapture);
            }
            return Ok(Flow::Go);
        }
        self.line(index, &format_edge(index, &e))
    }

    fn transaction(&mut self, index: u64, t: Transaction) -> Result<Flow, CaptureError> {
        let cs = (t.cs != ChipSelect::NONE).then_some(t.cs);
        if self.resolve_waiting(cs)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        self.prev_cs = cs;
        if self.opts.cs.is_some_and(|f| f != t.cs) {
            return Ok(Flow::Go);
        }
        if self.opts.collapse && self.base.as_ref().is_some_and(|b| t.same_traffic(b)) {
            match &mut self.run {
                Some(r) => {
                    r.count += 1;
                    r.edges += self.held.len() as u64;
                    self.held.clear();
                }
                None => {
                    // The edges between the base and its first repeat
                    // belong to those two printed transactions: print them.
                    if self.release(RunEnd::EndOfCapture)? == Flow::Stop {
                        return Ok(Flow::Stop);
                    }
                    self.run = Some(Run {
                        first_index: index,
                        first: t,
                        count: 1,
                        edges: 0,
                        hidden_before: self.summary.edges_hidden,
                    });
                }
            }
            return Ok(Flow::Go);
        }
        let end = RunEnd::Next {
            index,
            ts: Some(t.timestamp_ns),
        };
        if self.release(end)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        let line = format_transaction(index, &t, self.opts.max_bytes);
        if self.line(index, &line)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        self.base = Some(t);
        Ok(Flow::Go)
    }

    /// An overflow or unknown record: always shown, and it breaks a run.
    fn other(&mut self, index: u64, record: &Record) -> Result<Flow, CaptureError> {
        if self.resolve_waiting(None)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        self.prev_cs = None;
        let end = RunEnd::Next {
            index,
            ts: record.timestamp_ns(),
        };
        if self.release(end)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        let line = format_record(index, record, self.opts.max_bytes);
        if self.line(index, &line)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        self.base = None;
        Ok(Flow::Go)
    }

    /// No more records: print what is pending.
    fn finish(&mut self, end: RunEnd) -> Result<Flow, CaptureError> {
        if self.resolve_waiting(None)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        self.release(end)
    }
}

/// Decode records into lines.
///
/// `records` yields records in file order (index = position). Lines go to
/// `out`. If `records` yields an error, lines decoded before it are written
/// first (including any pending collapsed run, which then ends "to end of
/// readable data"), and the error comes back in a [`DecodeFailure`] together
/// with the summary, so a continuation offset is never lost.
pub fn decode<I, W>(
    records: I,
    opts: &DecodeOptions,
    out: &mut W,
) -> Result<DecodeSummary, DecodeFailure>
where
    I: IntoIterator<Item = Result<Record, CaptureError>>,
    W: Write,
{
    let mut summary = DecodeSummary::default();
    let mut d = Decoder {
        out,
        opts,
        summary: &mut summary,
        base: None,
        run: None,
        prev_cs: None,
        waiting: Vec::new(),
        held: Vec::new(),
    };
    match decode_inner(records, &mut d) {
        Ok(()) => Ok(summary),
        Err(error) => Err(DecodeFailure { error, summary }),
    }
}

fn decode_inner<I, W>(records: I, d: &mut Decoder<'_, W>) -> Result<(), CaptureError>
where
    I: IntoIterator<Item = Result<Record, CaptureError>>,
    W: Write,
{
    let offset = d.opts.offset;
    for (index, item) in records.into_iter().enumerate() {
        let index = index as u64;
        let record = match item {
            Ok(r) => r,
            Err(e) => {
                d.finish(RunEnd::EndOfReadable)?;
                return Err(e);
            }
        };
        d.summary.records_read += 1;
        if index < offset {
            // Not shown, but still the context the first shown edges are
            // attributed in under a chip select filter.
            match &record {
                Record::Transaction(t) => d.prev_cs = (t.cs != ChipSelect::NONE).then_some(t.cs),
                Record::Edge(_) => {}
                _ => d.prev_cs = None,
            }
            continue;
        }
        let flow = match record {
            Record::Transaction(t) => d.transaction(index, t)?,
            Record::Edge(e) => d.edge(index, e)?,
            other => d.other(index, &other)?,
        };
        if flow == Flow::Stop {
            return Ok(());
        }
    }
    if d.finish(RunEnd::EndOfCapture)? == Flow::Stop {
        return Ok(());
    }
    d.summary.offset_past_end = offset > 0 && offset >= d.summary.records_read;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::OverflowRecord;

    fn run(records: Vec<Record>, opts: &DecodeOptions) -> (String, DecodeSummary) {
        let mut out = Vec::new();
        let s = decode(records.into_iter().map(Ok), opts, &mut out).unwrap();
        (String::from_utf8(out).unwrap(), s)
    }

    fn poll(ts: u64) -> Record {
        Record::tx(ts, 27_000_000, ChipSelect(2), &[0x80, 0, 0, 0], &[])
    }

    #[test]
    fn transaction_line_matches_architecture_example() {
        let t = Transaction {
            timestamp_ns: 1_204_000,
            clock_hz: 27_000_000,
            cs: ChipSelect(2),
            flags: 0,
            out: vec![0, 0, 0, 0],
            inp: vec![0x04, 0x02, 0x02, 0x00],
        };
        assert_eq!(
            format_transaction(12, &t, 16),
            "#0012  +1.204ms  cs2  27.0MHz  out 00 00 00 00 | in 04 02 02 00"
        );
        let t = Transaction {
            timestamp_ns: 1_209_000,
            out: vec![0x80, 0, 0, 0],
            inp: vec![],
            ..t
        };
        assert_eq!(
            format_transaction(13, &t, 16),
            "#0013  +1.209ms  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --"
        );
    }

    #[test]
    fn long_transactions_are_cut() {
        let t = Transaction {
            timestamp_ns: 0,
            clock_hz: 0,
            cs: ChipSelect::NONE,
            flags: tx_flags::TRUNCATED | 0x40,
            out: vec![0xAB; 3],
            inp: (0..10).collect(),
        };
        assert_eq!(
            format_transaction(7, &t, 4),
            "#0007  +0ns  cs-  ?MHz  out ab ab ab -- | in 00 01 02 03 +6  [truncated]  [flags 0x40]"
        );
        let empty = Transaction {
            out: vec![],
            inp: vec![],
            flags: 0,
            ..t
        };
        assert_eq!(
            format_transaction(10_000, &empty, 4),
            "#10000  +0ns  cs-  ?MHz  (no data)"
        );
    }

    #[test]
    fn collapses_runs_with_next_timestamp() {
        let mut recs = vec![poll(1_000)];
        for i in 1..=37 {
            recs.push(poll(1_000 + i * 5_000));
        }
        recs.push(Record::tx(3_410_000, 27_000_000, ChipSelect(2), &[0], &[1]));
        let (s, sum) = run(recs, &DecodeOptions::default());
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[1],
            "#0001  +6.000us  cs2  x37 identical, next at +3.410ms"
        );
        assert!(lines[2].starts_with("#0038  +3.410ms"));
        assert_eq!(sum.lines, 3);
        assert_eq!(sum.records_read, 39);
        assert_eq!(sum.next_offset, None);
    }

    #[test]
    fn single_repeat_prints_normally_and_run_at_end() {
        let (s, _) = run(
            vec![
                poll(0),
                poll(10),
                Record::tx(20, 0, ChipSelect(2), &[1], &[]),
            ],
            &DecodeOptions::default(),
        );
        assert_eq!(s.lines().count(), 3);
        assert!(
            s.lines()
                .nth(1)
                .unwrap()
                .starts_with("#0001  +10ns  cs2  27.0MHz  out 80")
        );

        let (s, _) = run(vec![poll(0), poll(10), poll(20)], &DecodeOptions::default());
        assert_eq!(
            s.lines().nth(1).unwrap(),
            "#0001  +10ns  cs2  x2 identical, to end of capture"
        );
    }

    #[test]
    fn no_collapse_prints_everything() {
        let opts = DecodeOptions {
            collapse: false,
            ..Default::default()
        };
        let (s, _) = run((0..5).map(poll).collect(), &opts);
        assert_eq!(s.lines().count(), 5);
    }

    #[test]
    fn overflow_breaks_a_run() {
        let recs = vec![
            poll(0),
            poll(1),
            Record::Overflow(OverflowRecord {
                timestamp_ns: 2,
                lost: 0,
            }),
            poll(3),
        ];
        let (s, _) = run(recs, &DecodeOptions::default());
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[2],
            "#0002  +2ns  OVERFLOW  unknown number of transactions lost"
        );
    }

    #[test]
    fn limit_and_offset_page_through() {
        let recs: Vec<Record> = (0..10)
            .map(|i| Record::tx(i, 0, ChipSelect(1), &[i as u8], &[]))
            .collect();
        let opts = DecodeOptions {
            limit: 4,
            ..Default::default()
        };
        let (s, sum) = run(recs.clone(), &opts);
        assert_eq!(s.lines().count(), 4);
        assert_eq!(sum.next_offset, Some(4));

        let opts = DecodeOptions {
            limit: 4,
            offset: 8,
            ..Default::default()
        };
        let (s, sum) = run(recs, &opts);
        assert!(s.starts_with("#0008"));
        assert_eq!(s.lines().count(), 2);
        assert_eq!(sum.next_offset, None);
    }

    #[test]
    fn limit_hit_on_collapsed_run() {
        let recs: Vec<Record> = (0..10).map(poll).collect();
        let opts = DecodeOptions {
            limit: 1,
            ..Default::default()
        };
        let (s, sum) = run(recs, &opts);
        assert_eq!(s.lines().count(), 1);
        assert_eq!(sum.next_offset, Some(1));
    }

    #[test]
    fn cs_filter_keeps_overflow() {
        let recs = vec![
            Record::tx(0, 0, ChipSelect(1), &[1], &[]),
            Record::tx(1, 0, ChipSelect(2), &[2], &[]),
            Record::Overflow(OverflowRecord {
                timestamp_ns: 2,
                lost: 3,
            }),
            Record::tx(3, 0, ChipSelect::NONE, &[3], &[]),
        ];
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            ..Default::default()
        };
        let (s, _) = run(recs.clone(), &opts);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("#0001"));
        assert!(lines[1].contains("3 transactions lost"));

        let opts = DecodeOptions {
            cs: Some(ChipSelect::NONE),
            ..Default::default()
        };
        let (s, _) = run(recs, &opts);
        assert!(s.lines().last().unwrap().starts_with("#0003  +3ns  cs-"));
    }

    #[test]
    fn error_flushes_pending_run_then_returns() {
        let items = vec![
            Ok(poll(0)),
            Ok(poll(1)),
            Ok(poll(2)),
            Err(CaptureError::Truncated {
                offset: 99,
                what: "record body",
            }),
        ];
        let mut out = Vec::new();
        let err = decode(items, &DecodeOptions::default(), &mut out).unwrap_err();
        assert!(matches!(
            err.error,
            CaptureError::Truncated { offset: 99, .. }
        ));
        assert_eq!(err.summary.lines, 2);
        assert_eq!(err.summary.next_offset, None);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s.lines().count(), 2);
        assert!(s.contains("x2 identical, to end of readable data"));
    }

    fn truncated() -> CaptureError {
        CaptureError::Truncated {
            offset: 99,
            what: "record body",
        }
    }

    #[test]
    fn error_after_limit_keeps_continuation_offset() {
        let items = vec![Ok(poll(0)), Ok(poll(1)), Ok(poll(2)), Err(truncated())];
        let opts = DecodeOptions {
            limit: 1,
            ..Default::default()
        };
        let mut out = Vec::new();
        let err = decode(items, &opts, &mut out).unwrap_err();
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 1);
        assert_eq!(err.summary.lines, 1);
        assert_eq!(err.summary.records_read, 3);
        // Records 1 and 2 were not shown: continue from 1.
        assert_eq!(err.summary.next_offset, Some(1));
    }

    #[test]
    fn unknown_record_breaks_a_run() {
        let recs = vec![
            poll(0),
            poll(1),
            poll(2),
            Record::Unknown {
                kind: 0x42,
                body: vec![1, 2, 3],
            },
            poll(4),
        ];
        let (s, _) = run(recs, &DecodeOptions::default());
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(
            lines,
            vec![
                "#0000  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                "#0001  +1ns  cs2  x2 identical, next at #0003",
                "#0003  unknown record kind 0x42 (3 bytes), skipped",
                "#0004  +4ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
            ]
        );
    }

    #[test]
    fn cs_filter_collapses_across_other_devices() {
        let other = |ts| Record::tx(ts, 0, ChipSelect(1), &[ts as u8], &[]);
        let recs = vec![poll(0), other(1), poll(2), other(3), poll(4), other(5)];
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            ..Default::default()
        };
        let (s, _) = run(recs.clone(), &opts);
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0000  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                "#0002  +2ns  cs2  x2 identical, to end of capture",
            ]
        );
        // Without the filter the other device's traffic breaks every run.
        let (s, _) = run(recs, &DecodeOptions::default());
        assert_eq!(s.lines().count(), 6);
    }

    #[test]
    fn offset_past_end_is_reported() {
        let recs: Vec<Record> = (0..3).map(poll).collect();
        let opts = DecodeOptions {
            offset: 3,
            ..Default::default()
        };
        let (s, sum) = run(recs.clone(), &opts);
        assert!(s.is_empty());
        assert!(sum.offset_past_end);
        assert_eq!(sum.records_read, 3);
        let opts = DecodeOptions {
            offset: 2,
            ..Default::default()
        };
        assert!(!run(recs.clone(), &opts).1.offset_past_end);
        assert!(!run(vec![], &DecodeOptions::default()).1.offset_past_end);
    }

    fn edge(ts: u64, signal: Signal, edge: Edge) -> Record {
        Record::Edge(EdgeRecord {
            timestamp_ns: ts,
            signal,
            edge,
        })
    }

    /// A CS-framed transaction as the analyzer records it: assert edge,
    /// transaction, deassert edge.
    fn framed(t: Record) -> Vec<Record> {
        let Record::Transaction(tx) = &t else {
            panic!("not a transaction")
        };
        let ts = tx.timestamp_ns;
        vec![
            edge(ts, Signal::CS, Edge::Falling),
            t,
            edge(ts + 1, Signal::CS, Edge::Rising),
        ]
    }

    fn edges_on() -> DecodeOptions {
        DecodeOptions {
            edges: true,
            ..Default::default()
        }
    }

    #[test]
    fn edge_line_format() {
        let e = EdgeRecord {
            timestamp_ns: 1_209_000,
            signal: Signal::CS,
            edge: Edge::Falling,
        };
        assert_eq!(format_edge(13, &e), "#0013  +1.209ms  edge CS falling");
        let e = EdgeRecord {
            signal: Signal(40),
            edge: Edge::Rising,
            ..e
        };
        assert_eq!(format_edge(13, &e), "#0013  +1.209ms  edge sig40 rising");
        assert_eq!(
            edges_hidden_line(1),
            "-- 1 edge record hidden; --edges shows them"
        );
    }

    #[test]
    fn hidden_edges_do_not_break_a_run() {
        let mut recs = Vec::new();
        for ts in [0, 10, 20, 30] {
            recs.extend(framed(poll(ts)));
        }
        recs.extend(framed(Record::tx(40, 0, ChipSelect(2), &[1], &[])));
        let (s, sum) = run(recs, &DecodeOptions::default());
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0001  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                "#0004  +10ns  cs2  x3 identical, next at +40ns",
                "#0013  +40ns  cs2  ?MHz  out 01 | in --",
            ]
        );
        assert_eq!(sum.edges_hidden, 10);
        assert_eq!(sum.records_read, 15);
    }

    #[test]
    fn shown_edges_fold_inside_a_run_only() {
        let mut recs = Vec::new();
        for ts in [0, 10, 20, 30] {
            recs.extend(framed(poll(ts)));
        }
        recs.extend(framed(Record::tx(40, 0, ChipSelect(2), &[1], &[])));
        let (s, sum) = run(recs, &edges_on());
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0000  +0ns  edge CS falling",
                "#0001  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                // The edges between the base and the run belong to them.
                "#0002  +1ns  edge CS rising",
                "#0003  +10ns  edge CS falling",
                // The 4 edges between the run's 3 transactions fold.
                "#0004  +10ns  cs2  x3 identical (4 edges), next at +31ns",
                "#0011  +31ns  edge CS rising",
                "#0012  +40ns  edge CS falling",
                "#0013  +40ns  cs2  ?MHz  out 01 | in --",
                "#0014  +41ns  edge CS rising",
            ]
        );
        assert_eq!(sum.edges_hidden, 0);
    }

    #[test]
    fn shown_edges_around_a_single_repeat_print_in_order() {
        let mut recs = Vec::new();
        recs.extend(framed(poll(0)));
        recs.extend(framed(poll(10)));
        recs.extend(framed(Record::tx(20, 0, ChipSelect(2), &[1], &[])));
        let (s, _) = run(recs.clone(), &edges_on());
        let all: Vec<String> = recs
            .iter()
            .enumerate()
            .map(|(i, r)| format_record(i as u64, r, 16))
            .collect();
        assert_eq!(s.lines().collect::<Vec<_>>(), all);
        // So does a single repeat at the end of the capture.
        let (s, _) = run(recs[..6].to_vec(), &edges_on());
        assert_eq!(s.lines().collect::<Vec<_>>(), all[..6]);
    }

    #[test]
    fn run_ends_at_its_trailing_edge_or_the_end() {
        let mut recs = Vec::new();
        for ts in [0, 10, 20] {
            recs.extend(framed(poll(ts)));
        }
        let (s, _) = run(recs.clone(), &edges_on());
        assert_eq!(
            s.lines().nth(4).unwrap(),
            "#0004  +10ns  cs2  x2 identical (2 edges), next at +21ns"
        );
        // Without the last deassert edge, nothing follows the run.
        recs.pop();
        let (s, _) = run(recs, &edges_on());
        assert_eq!(
            s.lines().last().unwrap(),
            "#0004  +10ns  cs2  x2 identical (2 edges), to end of capture"
        );
    }

    #[test]
    fn cs_filter_attributes_cs_edges_to_their_transaction() {
        let other = |ts| Record::tx(ts, 0, ChipSelect(1), &[ts as u8], &[]);
        let mut recs = Vec::new();
        recs.extend(framed(poll(0)));
        recs.extend(framed(other(10)));
        recs.push(edge(15, Signal::INT, Edge::Falling));
        recs.extend(framed(poll(20)));
        recs.extend(framed(other(30)));
        recs.extend(framed(poll(40)));
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            ..edges_on()
        };
        let (s, _) = run(recs.clone(), &opts);
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0000  +0ns  edge CS falling",
                "#0001  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                "#0002  +1ns  edge CS rising",
                // The cs1 window's edges (#0003, #0005) are filtered out;
                // INT is not tied to a chip select.
                "#0006  +15ns  edge INT falling",
                "#0007  +20ns  edge CS falling",
                "#0008  +20ns  cs2  x2 identical (2 edges), next at +41ns",
                "#0015  +41ns  edge CS rising",
            ]
        );
        // Hidden, the same edges are counted: 6 CS edges and 1 INT edge.
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            ..Default::default()
        };
        let (_, sum) = run(recs.clone(), &opts);
        assert_eq!(sum.edges_hidden, 7);
        let opts = DecodeOptions {
            cs: Some(ChipSelect(1)),
            ..Default::default()
        };
        let (_, sum) = run(recs, &opts);
        assert_eq!(sum.edges_hidden, 5);
    }

    #[test]
    fn cs_edges_with_no_neighbour_are_kept() {
        let recs = vec![
            // No transaction before this deassert edge.
            edge(0, Signal::CS, Edge::Rising),
            Record::tx(1, 0, ChipSelect(1), &[1], &[]),
            Record::Overflow(OverflowRecord {
                timestamp_ns: 2,
                lost: 0,
            }),
            // No transaction after this assert edge.
            edge(3, Signal::CS, Edge::Falling),
        ];
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            ..edges_on()
        };
        let (s, _) = run(recs, &opts);
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0000  +0ns  edge CS rising",
                "#0002  +2ns  OVERFLOW  unknown number of transactions lost",
                "#0003  +3ns  edge CS falling",
            ]
        );
    }

    #[test]
    fn too_many_held_edges_end_the_run() {
        let mut recs = vec![poll(0), poll(1), poll(2)];
        let n = MAX_HELD_EDGES as u64 + 1;
        recs.extend((0..n).map(|i| edge(3 + i, Signal::CS, Edge::Rising)));
        recs.push(poll(100));
        let (s, _) = run(recs, &edges_on());
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines[1], "#0001  +1ns  cs2  x2 identical, next at +3ns");
        assert_eq!(lines.len(), 2 + n as usize + 1);
        // The base survives the released edges: the last transaction still
        // repeats it, and prints in full only because a single repeat does.
        assert_eq!(
            *lines.last().unwrap(),
            format!(
                "#{:04}  +100ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                3 + n
            )
        );
    }

    #[test]
    fn too_many_waiting_edges_are_released_in_order() {
        let mut recs = vec![poll(0)];
        let n = MAX_HELD_EDGES as u64 + 1;
        // Assert edges wait for the next transaction under a filter.
        recs.extend((0..n).map(|i| edge(1 + i, Signal::CS, Edge::Falling)));
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            collapse: false,
            ..edges_on()
        };
        let (s, _) = run(recs, &opts);
        let idx: Vec<u64> = s.lines().map(|l| l[1..5].parse().unwrap()).collect();
        assert_eq!(idx, (0..=n).collect::<Vec<_>>());
    }

    #[test]
    fn limit_on_an_edge_line_continues_at_that_edge() {
        let mut recs = Vec::new();
        for ts in [0, 10, 20] {
            recs.extend(framed(poll(ts)));
        }
        recs.extend(framed(Record::tx(40, 0, ChipSelect(2), &[1], &[])));
        let opts = DecodeOptions {
            limit: 6,
            ..edges_on()
        };
        let (s, sum) = run(recs, &opts);
        // Lines: #0000 #0001 #0002 #0003, the run at #0004, then #0008.
        // The next line would be the edge #0009.
        assert_eq!(s.lines().count(), 6);
        assert_eq!(s.lines().last().unwrap(), "#0008  +21ns  edge CS rising");
        assert_eq!(sum.next_offset, Some(9));
    }

    #[test]
    fn hidden_count_stops_at_the_continuation_offset() {
        let mut recs = Vec::new();
        recs.extend(framed(Record::tx(0, 0, ChipSelect(2), &[1], &[])));
        for ts in [10, 20, 30, 40] {
            recs.extend(framed(poll(ts)));
        }
        let opts = DecodeOptions {
            limit: 2,
            ..Default::default()
        };
        let (s, sum) = run(recs, &opts);
        assert_eq!(s.lines().count(), 2);
        // The run from #0007 did not fit: only the edges before it count.
        assert_eq!(sum.next_offset, Some(7));
        assert_eq!(sum.edges_hidden, 5);
    }

    #[test]
    fn read_error_releases_held_edges() {
        let items = vec![
            Ok(poll(0)),
            Ok(poll(1)),
            Ok(poll(2)),
            Ok(edge(3, Signal::CS, Edge::Rising)),
            Err(truncated()),
        ];
        let mut out = Vec::new();
        let err = decode(items, &edges_on(), &mut out).unwrap_err();
        assert!(matches!(err.error, CaptureError::Truncated { .. }));
        assert_eq!(
            String::from_utf8(out)
                .unwrap()
                .lines()
                .skip(1)
                .collect::<Vec<_>>(),
            vec![
                "#0001  +1ns  cs2  x2 identical, next at +3ns",
                "#0003  +3ns  edge CS rising",
            ]
        );
    }

    #[test]
    fn paging_keeps_the_cs_context_of_skipped_records() {
        let recs = vec![
            Record::tx(0, 0, ChipSelect(2), &[1], &[]),
            Record::tx(1, 0, ChipSelect(1), &[2], &[]),
            edge(2, Signal::INT, Edge::Falling),
            // cs1's deassert edge.
            edge(3, Signal::CS, Edge::Rising),
        ];
        let opts = DecodeOptions {
            cs: Some(ChipSelect(2)),
            ..edges_on()
        };
        let (full, _) = run(recs.clone(), &opts);
        let index = |s: &str| s.lines().map(|l| l[..5].to_string()).collect::<Vec<_>>();
        assert_eq!(index(&full), vec!["#0000", "#0002"]);
        let (page1, sum) = run(
            recs.clone(),
            &DecodeOptions {
                limit: 1,
                ..opts.clone()
            },
        );
        assert_eq!(sum.next_offset, Some(2));
        let (page2, _) = run(recs, &DecodeOptions { offset: 2, ..opts });
        assert_eq!(index(&(page1 + &page2)), index(&full));
    }

    #[test]
    fn an_int_edge_ends_a_run() {
        let mut recs = Vec::new();
        for ts in [0, 10, 20] {
            recs.extend(framed(poll(ts)));
        }
        recs.push(edge(25, Signal::INT, Edge::Falling));
        recs.push(edge(26, Signal::INT, Edge::Rising));
        for ts in [30, 40, 50] {
            recs.extend(framed(poll(ts)));
        }
        let (s, _) = run(recs.clone(), &edges_on());
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0000  +0ns  edge CS falling",
                "#0001  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                "#0002  +1ns  edge CS rising",
                "#0003  +10ns  edge CS falling",
                "#0004  +10ns  cs2  x2 identical (2 edges), next at +21ns",
                "#0008  +21ns  edge CS rising",
                "#0009  +25ns  edge INT falling",
                "#0010  +26ns  edge INT rising",
                "#0011  +30ns  edge CS falling",
                "#0012  +30ns  cs2  x3 identical (4 edges), next at +51ns",
                "#0019  +51ns  edge CS rising",
            ]
        );
        // Hidden, the interrupt changes nothing: one run of 5 repeats.
        let (s, sum) = run(recs, &DecodeOptions::default());
        assert_eq!(
            s.lines().collect::<Vec<_>>(),
            vec![
                "#0001  +0ns  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --",
                "#0004  +10ns  cs2  x5 identical, to end of capture",
            ]
        );
        assert_eq!(sum.edges_hidden, 14);
    }

    #[test]
    fn header_line_is_bounded_for_hostile_headers() {
        let h = Header {
            source: Some("s".repeat(60_000)),
            firmware: Some("\u{202E}fw\n".repeat(10_000)),
            // A 64 KiB header's worth of pin map entries.
            pin_map: Some(
                (0..32_000)
                    .map(|i| sp1der_proto::PinAssignment {
                        signal: sp1der_proto::Signal((i % 256) as u8),
                        gpio: (i % 256) as u8,
                    })
                    .collect(),
            ),
            unknown_fields: (0..100).map(|t| (100 + t, vec![0; 10])).collect(),
            ..Header::default()
        };
        let line = header_line((1, 0), &h);
        assert!(line.len() < 600, "{} bytes: {line}", line.len());
        assert!(!line.contains('\n') && !line.contains('\u{202E}'));
        assert!(line.contains(&format!(
            "source={}...(+{} bytes)",
            "s".repeat(64),
            60_000 - 64
        )));
        assert!(line.contains(",+31984 more"));
        assert!(line.ends_with("  unknown_fields=100"));
    }

    #[test]
    fn header_summary() {
        let h = Header {
            start_time_unix_ns: Some(1_795_996_800_000_000_000),
            nominal_clock_hz: Some(16_000_000),
            source: Some("bench\nrun".into()),
            firmware: None,
            pin_map: Some(vec![
                sp1der_proto::PinAssignment {
                    signal: sp1der_proto::Signal::CLK,
                    gpio: 2,
                },
                sp1der_proto::PinAssignment {
                    signal: sp1der_proto::Signal(40),
                    gpio: 9,
                },
            ]),
            ..Header::default()
        };
        assert_eq!(
            header_line((1, 0), &h),
            "# sp1cap 1.0  source=bench?run  fw=-  nominal=16.0MHz  start=2026-11-30T00:00:00Z  pins=CLK:2,sig40:9"
        );
    }
}
