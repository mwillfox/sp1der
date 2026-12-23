//! `sp1der selftest`: the firmware's generator loopback, checked bit for
//! bit against the traffic the host regenerates from the seed
//! (`sp1der_capture::pattern`).
//!
//! Hard rule 1: the generator drives the same lines as a console or a DUT.
//! Before anything is sent, the command shows the operator action and
//! refuses to run until the operator has confirmed the bench setup
//! (`--confirm-safe`). The firmware's own refusals (`ClockActivity`,
//! `DutResetUnavailable`, ...) are shown verbatim.

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sp1der_capture::exi::SP1_CS;
use sp1der_capture::pattern::{self, Pattern};
use sp1der_core::device::{
    CaptureEnd, CaptureState, Device, StopReason, duration_text, self_test_action,
};
use sp1der_core::model::Record;
use sp1der_proto::{DutSafety, SELF_TEST_WATCH_MS, SelfTestConfig};

use crate::device_cmd::{abort_bounded, parse_hz, print_operator_action};
use crate::usb::{self, SelfTestError, UsbDevice, hz_text};

/// Exit status when at least one speed failed the comparison.
pub const EXIT_FAILED: u8 = 3;
/// Exit status when the firmware refused to start the self-test.
pub const EXIT_REFUSED: u8 = 4;
/// Exit status when the operator has not confirmed the bench setup.
pub const EXIT_UNCONFIRMED: u8 = 5;

/// Default generator clocks: every nominal EXI speed up to the real
/// maximum, about 27 MHz (decision 21; the "32 MHz" setting runs at about
/// 27 MHz).
///
/// 25 MHz comes before 27 MHz because at 150 MHz its generator divider is
/// a whole number (3). At 27 MHz the divider is 2.78: the PIO dithers it,
/// and some CLK low phases last only 2 system clocks, which a console's
/// clean clock never produces. So a 27 MHz FAIL with a 25 MHz PASS points
/// at the generator's dither first, not at the sampler.
const DEFAULT_CLOCKS: &str = "1MHz,2MHz,4MHz,8MHz,16MHz,25MHz,27MHz";

/// Most clocks in one run.
const MAX_CLOCKS: usize = 16;

/// Largest `--transactions`.
const MAX_TRANSACTIONS: u32 = 1_000_000;

/// Records taken from the device per drain call.
const DRAIN_BATCH: usize = 4096;

/// How long one `wait` call may block.
const WAIT_SLICE: Duration = Duration::from_secs(1);

/// Wall-clock slack on top of the expected run time before the host gives
/// up and aborts.
const DEADLINE_GRACE: Duration = Duration::from_secs(10);

/// Clocks parsed from `--clock`.
#[derive(Debug, Clone)]
pub struct Clocks(Vec<u32>);

fn parse_clocks(s: &str) -> Result<Clocks, String> {
    let clocks = s
        .split(',')
        .map(|c| parse_hz(c.trim()))
        .collect::<Result<Vec<_>, _>>()?;
    if clocks.is_empty() || clocks.len() > MAX_CLOCKS {
        return Err(format!("expected 1 to {MAX_CLOCKS} clocks"));
    }
    Ok(Clocks(clocks))
}

fn parse_transactions(s: &str) -> Result<u32, String> {
    match s.parse::<u32>() {
        Ok(n) if (1..=MAX_TRANSACTIONS).contains(&n) => Ok(n),
        _ => Err(format!(
            "expected 1 to {MAX_TRANSACTIONS} transactions, got {s:?}"
        )),
    }
}

fn parse_mismatches(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n <= 50 => Ok(n),
        _ => Err(format!("expected 0-50 mismatch lines, got {s:?}")),
    }
}

/// What to do about a DUT during the self-test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DutArg {
    /// No DUT is fitted (the operator confirms it).
    None,
    /// The analyzer holds the fitted DUT in reset for the whole test.
    Reset,
}

/// Arguments of `sp1der selftest`.
#[derive(clap::Args, Debug)]
pub struct SelfTestArgs {
    /// USB serial number of the analyzer to use. Needed only when more
    /// than one is attached.
    #[arg(long, value_name = "SERIAL")]
    device: Option<String>,

    /// Generator clocks to test, comma-separated (e.g. 1MHz,16MHz). The
    /// default is every nominal EXI speed up to the real maximum of about
    /// 27 MHz, with 25 MHz before it. At 27 MHz the generator's clock
    /// divider is fractional and the PIO dithers it, so check a 27 MHz FAIL
    /// against 25 MHz before treating it as a sampler limit.
    #[arg(long, default_value = DEFAULT_CLOCKS, value_parser = parse_clocks)]
    clock: Clocks,

    /// Transactions generated per clock.
    #[arg(long, default_value = "1000", value_parser = parse_transactions)]
    transactions: u32,

    /// Seed of the generated traffic.
    #[arg(long, default_value_t = 1)]
    seed: u32,

    /// DUT handling: none (no DUT fitted) or reset (the analyzer holds the
    /// DUT in reset; refused by hardware that cannot).
    #[arg(long, value_enum, default_value = "none")]
    dut: DutArg,

    /// The operator has confirmed the setup in the operator action: the
    /// self-test jumpers are fitted, the board is not in a console, and no
    /// DUT is fitted (or, with --dut reset, it is one the analyzer holds in
    /// reset). Without it, the command only prints the operator action.
    #[arg(long)]
    confirm_safe: bool,

    /// Mismatched transactions listed per clock (0-50).
    #[arg(long, default_value = "5", value_parser = parse_mismatches)]
    mismatches: usize,
}

/// One transaction that differs from the expected traffic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// Index of the transaction in the generated traffic, from 0.
    pub index: u64,
    /// What differs, one line.
    pub detail: String,
}

/// The result of comparing a self-test capture with the expected traffic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    /// Transactions generated.
    pub expected: u64,
    /// Transactions received.
    pub received: u64,
    /// Received transactions equal to the expected one, bit for bit.
    pub matched: u64,
    /// Received transactions that differ.
    pub mismatched: u64,
    /// Expected transactions never received (only known while the stream
    /// stayed aligned).
    pub missing: u64,
    /// Transactions received beyond the expected count.
    pub extra: u64,
    /// Overflow records: data was lost, and the comparison stops at the
    /// first one, because the alignment after it is unknown.
    pub overflows: u64,
    /// Transactions received after the first overflow, not compared.
    pub unchecked: u64,
    /// The first mismatches, at most the limit given to [`Comparator`].
    pub first: Vec<Mismatch>,
}

impl Comparison {
    /// Whether every expected transaction arrived bit for bit, with nothing
    /// lost, missing or extra.
    pub fn is_exact(&self) -> bool {
        self.matched == self.expected
            && self.received == self.expected
            && self.mismatched == 0
            && self.missing == 0
            && self.extra == 0
            && self.overflows == 0
    }
}

/// Compares records with the expected traffic as they arrive, so a run of
/// any length needs no record buffer.
#[derive(Debug)]
pub struct Comparator {
    pattern: Pattern,
    limit: usize,
    aligned: bool,
    c: Comparison,
}

fn hex(b: &[u8]) -> String {
    let parts: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
    if parts.is_empty() {
        "(none)".into()
    } else {
        parts.join(" ")
    }
}

impl Comparator {
    /// Expect `transactions` transactions from `seed`; keep the first
    /// `limit` mismatches.
    pub fn new(seed: u32, transactions: u32, limit: usize) -> Self {
        Comparator {
            pattern: Pattern::new(seed, transactions),
            limit,
            aligned: true,
            c: Comparison {
                expected: u64::from(transactions),
                ..Comparison::default()
            },
        }
    }

    /// Check one record. Records other than transactions and overflows
    /// (CS edge records, for example) are skipped.
    pub fn push(&mut self, r: &Record) {
        match r {
            Record::Overflow(_) => {
                self.c.overflows += 1;
                self.aligned = false;
            }
            Record::Edge(_) | Record::Unknown { .. } => {}
            Record::Transaction(t) => {
                self.c.received += 1;
                if !self.aligned {
                    self.c.unchecked += 1;
                    return;
                }
                let Some(want) = self.pattern.next() else {
                    self.c.extra += 1;
                    return;
                };
                let index = self.c.received - 1;
                let (out, inp) = (&want.out[..want.len], &want.inp[..want.len]);
                let mut diffs = Vec::new();
                if t.cs != SP1_CS {
                    diffs.push(format!("cs {} (expected {})", t.cs.0, SP1_CS.0));
                }
                if t.flags != 0 {
                    diffs.push(format!("flags {:#04x}", t.flags));
                }
                if t.out != out {
                    diffs.push(format!("DO {} (expected {})", hex(&t.out), hex(out)));
                }
                if t.inp != inp {
                    diffs.push(format!("DI {} (expected {})", hex(&t.inp), hex(inp)));
                }
                if diffs.is_empty() {
                    self.c.matched += 1;
                } else {
                    self.c.mismatched += 1;
                    if self.c.first.len() < self.limit {
                        self.c.first.push(Mismatch {
                            index,
                            detail: diffs.join(", "),
                        });
                    }
                }
            }
        }
    }

    /// The result. Expected transactions still outstanding count as
    /// missing while the stream stayed aligned.
    pub fn finish(mut self) -> Comparison {
        if self.aligned {
            self.c.missing = self.pattern.count() as u64;
        }
        self.c
    }
}

/// A generous bound on one self-test's run time: the firmware's own bound
/// (64 data bits plus the gap per transaction at the generator clock, one
/// 100 µs feed interval per transaction, plus a second), plus the clock
/// watch.
fn expected_duration(transactions: u32, clock_hz: u32) -> Duration {
    let bits = u64::from(transactions) * (pattern::MAX_BYTES as u64 * 8 + 32);
    let feed_us = u64::from(transactions) * 100;
    Duration::from_millis(1000 + u64::from(SELF_TEST_WATCH_MS))
        + Duration::from_micros(feed_us)
        + Duration::from_nanos(bits.saturating_mul(1_000_000_000) / u64::from(clock_hz.max(1)))
}

/// A note for a failed clock whose generator divider is fractional: the
/// generator state machine runs two cycles per bit, so its divider is
/// `sys / (2 x clock)`. A fractional divider is dithered by the PIO, so
/// some CLK phases are a system clock shorter than others, which a
/// console's clock never does. Such a FAIL is checked against an
/// integer-divider clock before it is taken as a sampler limit.
fn dither_note(sys_hz: u32, clock_hz: u32) -> Option<String> {
    let div2 = 2 * u64::from(clock_hz);
    if sys_hz == 0 || clock_hz == 0 || u64::from(sys_hz).is_multiple_of(div2) {
        return None;
    }
    let hundredths = u64::from(sys_hz) * 100 / div2;
    Some(format!(
        "the generator's clock divider is fractional here ({}.{:02} at {} system clock), so the generator's CLK dithers; check against a clock with a whole divider (e.g. 25MHz at 150MHz) before treating this as a sampler limit",
        hundredths / 100,
        hundredths % 100,
        hz_text(sys_hz)
    ))
}

/// The outcome of one clock.
enum Outcome {
    Done(CaptureEnd, Comparison),
    Refused(String),
    Error(String),
}

fn run_one(dev: &mut UsbDevice<usb::NusbTransport>, args: &SelfTestArgs, clock_hz: u32) -> Outcome {
    let cfg = SelfTestConfig {
        clock_hz,
        transactions: args.transactions,
        seed: args.seed,
        dut: match args.dut {
            DutArg::None => DutSafety::NoDutFitted,
            DutArg::Reset => DutSafety::HoldDutInReset,
        },
    };
    match dev.self_test(cfg) {
        Ok(()) => {}
        Err(e @ SelfTestError::Refused { .. }) => return Outcome::Refused(e.to_string()),
        Err(e) => return Outcome::Error(format!("self-test did not start: {e}")),
    }
    let mut cmp = Comparator::new(args.seed, args.transactions, args.mismatches);
    let deadline = expected_duration(args.transactions, clock_hz) + DEADLINE_GRACE;
    let started = Instant::now();
    loop {
        let mut p = match dev.wait(WAIT_SLICE) {
            Ok(p) => p,
            Err(e) => return Outcome::Error(format!("wait failed: {e}")),
        };
        loop {
            let batch = dev.take_records(DRAIN_BATCH);
            if batch.is_empty() {
                break;
            }
            for r in &batch {
                cmp.push(r);
            }
        }
        if !p.is_finished() && started.elapsed() > deadline {
            eprintln!(
                "error: the self-test did not finish within {} (wall clock); aborting",
                duration_text(deadline)
            );
            p = match abort_bounded(dev) {
                Ok(p) => p,
                Err(e) => return Outcome::Error(e),
            };
            for r in dev.take_records(usize::MAX) {
                cmp.push(&r);
            }
        }
        if let CaptureState::Finished(end) = p.state {
            return Outcome::Done(end, cmp.finish());
        }
    }
}

/// Write the result lines of one clock. Returns whether it passed.
fn report(
    out: &mut impl Write,
    clock_hz: u32,
    end: &CaptureEnd,
    c: &Comparison,
    damage: &[String],
) -> io::Result<bool> {
    let complete = *end == CaptureEnd::Complete(StopReason::EndOfSource);
    let pass = complete && c.is_exact();
    let clock = hz_text(clock_hz);
    if pass {
        writeln!(
            out,
            "selftest {clock}: PASS {}/{} transactions bit-exact",
            c.matched, c.expected
        )?;
        return Ok(true);
    }
    let mut line = format!(
        "selftest {clock}: FAIL {}/{} bit-exact, {} mismatched, {} missing, {} extra",
        c.matched, c.expected, c.mismatched, c.missing, c.extra
    );
    if c.overflows > 0 {
        line.push_str(&format!(
            ", {} overflows (data lost; {} transactions after it not compared)",
            c.overflows, c.unchecked
        ));
    }
    if !complete {
        line.push_str(&format!("; run ended: {end}"));
    }
    writeln!(out, "{line}")?;
    for m in &c.first {
        writeln!(out, "  #{}: {}", m.index, m.detail)?;
    }
    let more = c.mismatched.saturating_sub(c.first.len() as u64);
    if more > 0 {
        writeln!(out, "  ... {more} more mismatched transactions not shown")?;
    }
    for d in damage {
        writeln!(out, "  stream damage: {d}")?;
    }
    Ok(false)
}

/// `sp1der selftest`.
pub fn run_selftest(args: &SelfTestArgs) -> ExitCode {
    match selftest(args) {
        Ok(code) => code,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn selftest(args: &SelfTestArgs) -> io::Result<ExitCode> {
    let mut out = io::stdout().lock();
    let action = self_test_action(args.dut == DutArg::Reset, args.confirm_safe);
    print_operator_action(&mut out, &action)?;
    if !args.confirm_safe {
        out.flush()?;
        eprintln!(
            "error: the self-test needs the operator's confirmation; once the operator has confirmed the setup above, run again with --confirm-safe"
        );
        return Ok(ExitCode::from(EXIT_UNCONFIRMED));
    }
    let mut dev = match usb::open(args.device.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return Ok(ExitCode::FAILURE);
        }
    };
    let info = dev.info();
    writeln!(
        out,
        "device: {} ({})  firmware={}  serial={}  transactions={}  seed={}",
        info.display_name(),
        info.transport,
        info.firmware.as_deref().unwrap_or("-"),
        info.serial.as_deref().unwrap_or("-"),
        args.transactions,
        args.seed
    )?;
    let mut passed = 0usize;
    let mut failed = Vec::new();
    for &clock_hz in &args.clock.0 {
        match run_one(&mut dev, args, clock_hz) {
            Outcome::Done(end, c) => {
                if report(&mut out, clock_hz, &end, &c, dev.damage_notes())? {
                    passed += 1;
                } else {
                    if let Some(note) = dither_note(dev.sys_clock_hz(), clock_hz) {
                        writeln!(out, "  note: {note}")?;
                    }
                    failed.push(hz_text(clock_hz));
                }
            }
            Outcome::Refused(why) => {
                writeln!(out, "selftest {}: REFUSED", hz_text(clock_hz))?;
                out.flush()?;
                eprintln!("error: {why}");
                eprintln!(
                    "error: no line was driven; fix the setup (see the operator action above) before running again"
                );
                return Ok(ExitCode::from(EXIT_REFUSED));
            }
            Outcome::Error(e) => {
                writeln!(out, "selftest {}: ERROR", hz_text(clock_hz))?;
                out.flush()?;
                eprintln!("error: {e}");
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    let total = args.clock.0.len();
    if failed.is_empty() {
        writeln!(out, "selftest: PASS at all {total} clocks")?;
        out.flush()?;
        Ok(ExitCode::SUCCESS)
    } else {
        writeln!(
            out,
            "selftest: FAIL at {} ({passed} of {total} clocks passed)",
            failed.join(", ")
        )?;
        out.flush()?;
        Ok(ExitCode::from(EXIT_FAILED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sp1der_core::model::{ChipSelect, OverflowRecord, Transaction};

    fn generated(seed: u32, n: u32) -> Vec<Record> {
        Pattern::new(seed, n)
            .enumerate()
            .map(|(i, t)| {
                Record::Transaction(Transaction {
                    timestamp_ns: i as u64 * 1000,
                    clock_hz: 0,
                    cs: SP1_CS,
                    flags: 0,
                    out: t.out[..t.len].to_vec(),
                    inp: t.inp[..t.len].to_vec(),
                })
            })
            .collect()
    }

    fn compare(seed: u32, n: u32, records: &[Record]) -> Comparison {
        let mut c = Comparator::new(seed, n, 3);
        for r in records {
            c.push(r);
        }
        c.finish()
    }

    #[test]
    fn exact_traffic_passes_and_edges_are_skipped() {
        let mut records = generated(7, 50);
        records.insert(
            3,
            Record::Unknown {
                kind: 3,
                body: vec![0; 10],
            },
        );
        let c = compare(7, 50, &records);
        assert!(c.is_exact(), "{c:?}");
        assert_eq!(c.matched, 50);
    }

    #[test]
    fn mismatches_are_bounded_and_located() {
        let mut records = generated(7, 50);
        for i in [4, 9, 20, 30, 40] {
            if let Record::Transaction(t) = &mut records[i] {
                t.out[0] ^= 0x01;
            }
        }
        if let Record::Transaction(t) = &mut records[9] {
            t.cs = ChipSelect(0);
        }
        let c = compare(7, 50, &records);
        assert!(!c.is_exact());
        assert_eq!(c.mismatched, 5);
        assert_eq!(c.matched, 45);
        assert_eq!(c.first.len(), 3);
        assert_eq!(c.first[0].index, 4);
        assert!(
            c.first[0].detail.starts_with("DO "),
            "{}",
            c.first[0].detail
        );
        assert!(c.first[1].detail.starts_with("cs 0 (expected 2)"));
        let mut text = Vec::new();
        report(
            &mut text,
            16_000_000,
            &CaptureEnd::Complete(StopReason::EndOfSource),
            &c,
            &[],
        )
        .unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.starts_with("selftest 16MHz: FAIL 45/50 bit-exact, 5 mismatched"));
        assert!(text.contains("  #4: DO "));
        assert!(text.contains("... 2 more mismatched transactions not shown"));
        assert!(text.lines().count() <= 5, "{text}");
    }

    #[test]
    fn missing_extra_and_overflow() {
        let records = generated(7, 50);
        let c = compare(7, 50, &records[..40]);
        assert_eq!((c.matched, c.missing), (40, 10));
        assert!(!c.is_exact());

        let c = compare(7, 40, &records);
        assert_eq!((c.matched, c.extra), (40, 10));
        assert!(!c.is_exact());

        let mut lossy = records.clone();
        lossy.insert(
            20,
            Record::Overflow(OverflowRecord {
                timestamp_ns: 0,
                lost: 0,
            }),
        );
        let c = compare(7, 50, &lossy);
        assert_eq!(
            (c.matched, c.overflows, c.unchecked, c.missing),
            (20, 1, 30, 0)
        );
        assert!(!c.is_exact());
    }

    #[test]
    fn a_complete_but_wrong_end_fails() {
        let c = compare(7, 5, &generated(7, 5));
        let mut text = Vec::new();
        let pass = report(&mut text, 1_000_000, &CaptureEnd::Aborted, &c, &[]).unwrap();
        assert!(!pass);
        assert!(
            String::from_utf8(text)
                .unwrap()
                .contains("run ended: aborted")
        );
        let mut text = Vec::new();
        let end = CaptureEnd::Complete(StopReason::EndOfSource);
        assert!(report(&mut text, 27_000_000, &end, &c, &[]).unwrap());
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "selftest 27MHz: PASS 5/5 transactions bit-exact\n"
        );
    }

    #[test]
    fn dither_is_noted_only_for_fractional_dividers() {
        let note = dither_note(150_000_000, 27_000_000).unwrap();
        assert!(
            note.contains("fractional here (2.77 at 150MHz system clock)"),
            "{note}"
        );
        assert_eq!(dither_note(150_000_000, 25_000_000), None);
        assert_eq!(dither_note(150_000_000, 1_000_000), None);
        assert_eq!(dither_note(0, 1_000_000), None);
    }

    #[test]
    fn clock_lists() {
        assert_eq!(
            parse_clocks(DEFAULT_CLOCKS).unwrap().0,
            vec![
                1_000_000, 2_000_000, 4_000_000, 8_000_000, 16_000_000, 25_000_000, 27_000_000
            ]
        );
        assert!(parse_clocks("").is_err());
        assert!(parse_clocks("1MHz,x").is_err());
        assert!(expected_duration(1000, 1_000_000) < Duration::from_secs(2));
    }
}
