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
//! Output is bounded: at most [`DecodeOptions::limit`] lines, after which
//! [`DecodeSummary::next_offset`] says where to continue.

use std::io::Write;

use sp1der_proto::{ChipSelect, tx_flags};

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
    pub cs: Option<ChipSelect>,
    /// Collapse runs of identical transactions.
    pub collapse: bool,
    /// Maximum byte columns per direction (at least 1).
    pub max_bytes: usize,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        DecodeOptions {
            offset: 0,
            limit: DEFAULT_LIMIT,
            cs: None,
            collapse: true,
            max_bytes: DEFAULT_MAX_BYTES,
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
        Record::Unknown { kind, body } => {
            format!(
                "#{index:04}  unknown record kind {kind:#04x} ({} bytes), skipped",
                body.len()
            )
        }
    }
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
}

struct Printer<'a, W> {
    out: &'a mut W,
    opts: &'a DecodeOptions,
    lines: usize,
}

impl<W: Write> Printer<'_, W> {
    /// Write a line unless the limit is reached. Returns whether it was
    /// written.
    fn line(&mut self, s: &str) -> Result<bool, CaptureError> {
        if self.lines >= self.opts.limit.max(1) {
            return Ok(false);
        }
        writeln!(self.out, "{s}")?;
        self.lines += 1;
        Ok(true)
    }

    /// Print a pending run. Returns whether it fit.
    fn flush_run(&mut self, run: Run, end: RunEnd) -> Result<bool, CaptureError> {
        if run.count < MIN_COLLAPSE_RUN {
            // Only one repeat: print it as a normal line.
            let line = format_transaction(run.first_index, &run.first, self.opts.max_bytes);
            return self.line(&line);
        }
        let tail = match end {
            RunEnd::Next { ts: Some(ts), .. } => format!("next at {}", text::rel_time(ts)),
            RunEnd::Next { index, ts: None } => format!("next at #{index:04}"),
            RunEnd::EndOfCapture => "to end of capture".to_string(),
            RunEnd::EndOfReadable => "to end of readable data".to_string(),
        };
        let line = format!(
            "#{:04}  {}  {}  x{} identical, {tail}",
            run.first_index,
            text::rel_time(run.first.timestamp_ns),
            format_cs(run.first.cs),
            run.count,
        );
        self.line(&line)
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
    let mut p = Printer {
        out,
        opts,
        lines: 0,
    };
    let mut summary = DecodeSummary::default();
    let result = decode_inner(records, &mut p, &mut summary);
    summary.lines = p.lines;
    match result {
        Ok(()) => Ok(summary),
        Err(error) => Err(DecodeFailure { error, summary }),
    }
}

fn decode_inner<I, W>(
    records: I,
    p: &mut Printer<'_, W>,
    summary: &mut DecodeSummary,
) -> Result<(), CaptureError>
where
    I: IntoIterator<Item = Result<Record, CaptureError>>,
    W: Write,
{
    let opts = p.opts;
    // Last transaction printed (or collapsed into), for repeat detection.
    let mut base: Option<Transaction> = None;
    let mut run: Option<Run> = None;

    for (index, item) in records.into_iter().enumerate() {
        let index = index as u64;
        let record = match item {
            Ok(r) => r,
            Err(e) => {
                if let Some(r) = run.take() {
                    let first_index = r.first_index;
                    if !p.flush_run(r, RunEnd::EndOfReadable)? {
                        summary.next_offset = Some(first_index);
                    }
                }
                return Err(e);
            }
        };
        summary.records_read += 1;
        if index < opts.offset {
            continue;
        }
        if let (Some(cs), Record::Transaction(t)) = (opts.cs, &record)
            && t.cs != cs
        {
            continue;
        }

        if opts.collapse
            && let (Record::Transaction(t), Some(b)) = (&record, &base)
            && t.same_traffic(b)
        {
            match &mut run {
                Some(r) => r.count += 1,
                None => {
                    run = Some(Run {
                        first_index: index,
                        first: t.clone(),
                        count: 1,
                    })
                }
            }
            continue;
        }

        if let Some(r) = run.take() {
            let first_index = r.first_index;
            let end = RunEnd::Next {
                index,
                ts: record.timestamp_ns(),
            };
            if !p.flush_run(r, end)? {
                summary.next_offset = Some(first_index);
                return Ok(());
            }
        }
        let line = format_record(index, &record, opts.max_bytes);
        if !p.line(&line)? {
            summary.next_offset = Some(index);
            return Ok(());
        }
        base = match record {
            Record::Transaction(t) => Some(t),
            _ => None,
        };
    }

    if let Some(r) = run.take() {
        let first_index = r.first_index;
        if !p.flush_run(r, RunEnd::EndOfCapture)? {
            summary.next_offset = Some(first_index);
        }
    }
    summary.offset_past_end = opts.offset > 0 && opts.offset >= summary.records_read;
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
