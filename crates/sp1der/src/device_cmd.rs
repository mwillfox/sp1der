//! `sp1der info` and `sp1der capture`: device selection and the capture
//! flow (arm, operator action, bounded waits, write, summary).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use sp1der_core::decode::{self, DecodeFailure, DecodeOptions, format_cs};
use sp1der_core::device::sim::{SimConfig, SimDevice, SimFaults, SimSource};
use sp1der_core::device::{
    CaptureEnd, CaptureLimits, CaptureMode, CaptureRequest, CaptureState, Device, OperatorAction,
    Progress, Trigger, duration_text,
};
use sp1der_core::model::{ChipSelect, Record};
use sp1der_core::sp1cap::{CaptureReader, CaptureWriter};
use sp1der_core::synth::{FIXTURE_SEED, TrafficConfig};

/// Exit status when the trigger did not fire before `--timeout`.
pub const EXIT_TRIGGER_TIMEOUT: u8 = 3;
/// Exit status when the record stream broke off; the file holds what
/// arrived before the break.
pub const EXIT_TRUNCATED: u8 = 4;

/// Which device to use. Real USB devices are not supported yet.
#[derive(clap::Args, Debug)]
#[command(group(clap::ArgGroup::new("device").args(["sim", "sim_replay"]).multiple(false)))]
pub struct DeviceArgs {
    /// Use a simulated device playing synthetic EXI traffic.
    #[arg(long, help_heading = "Device")]
    sim: bool,

    /// Use a simulated device replaying the records of a .sp1cap file.
    #[arg(long, value_name = "FILE", help_heading = "Device")]
    sim_replay: Option<PathBuf>,

    /// Seed for synthetic traffic.
    #[arg(long, default_value_t = FIXTURE_SEED, requires = "sim", help_heading = "Simulator")]
    sim_seed: u64,

    /// Nominal clock of synthetic traffic, e.g. 16MHz, 500kHz or 4000000.
    #[arg(long, default_value = "16MHz", value_parser = parse_hz, requires = "sim", help_heading = "Simulator")]
    sim_clock: u32,

    /// Chip selects of synthetic traffic: comma-separated device numbers,
    /// "none" for traffic with no chip select.
    #[arg(long, default_value = "0,2", value_parser = parse_devices, requires = "sim", help_heading = "Simulator")]
    sim_devices: Devices,

    /// Number of synthetic transactions the simulated bus produces.
    #[arg(
        long,
        default_value_t = 2_000,
        requires = "sim",
        help_heading = "Simulator"
    )]
    sim_tx: u64,

    /// Idle gap between synthetic transactions, MIN-MAX (e.g. 2us-20us).
    #[arg(long, default_value = "2us-20us", value_parser = parse_gap, requires = "sim", help_heading = "Simulator")]
    sim_gap: (Duration, Duration),

    /// Simulated operator delay: time from arming until traffic starts.
    #[arg(long, default_value = "0s", value_parser = parse_duration, requires = "device", help_heading = "Simulator")]
    sim_delay: Duration,

    /// Fault injection: the trigger never fires.
    #[arg(long, requires = "device", help_heading = "Simulator faults")]
    sim_no_trigger: bool,

    /// Fault injection: overflow after N captured transactions.
    #[arg(
        long,
        value_name = "N",
        requires = "device",
        help_heading = "Simulator faults"
    )]
    sim_overflow_at: Option<u64>,

    /// Transactions lost in the injected overflow (0: unknown count).
    #[arg(
        long,
        value_name = "N",
        default_value_t = 5,
        requires = "sim_overflow_at",
        help_heading = "Simulator faults"
    )]
    sim_overflow_lost: u64,

    /// Fault injection: the record stream breaks off after N records.
    #[arg(
        long,
        value_name = "N",
        requires = "device",
        help_heading = "Simulator faults"
    )]
    sim_truncate_at: Option<u64>,
}

/// Parsed `--sim-devices`.
#[derive(Debug, Clone)]
pub struct Devices(Vec<ChipSelect>);

fn parse_devices(s: &str) -> Result<Devices, String> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.eq_ignore_ascii_case("none") {
            out.push(ChipSelect::NONE);
            continue;
        }
        match part.parse::<u8>() {
            Ok(n) if ChipSelect(n) != ChipSelect::NONE => out.push(ChipSelect(n)),
            _ => {
                return Err(format!(
                    "expected device numbers 0-254 or \"none\", got {part:?}"
                ));
            }
        }
    }
    if out.len() > 16 {
        return Err("at most 16 devices".into());
    }
    Ok(Devices(out))
}

/// Parse a duration: a number with unit ns, us, ms, s, m or h (bare
/// numbers are seconds).
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("expected a duration like 30s or 500ms, got {s:?}"))?;
    let d = match unit {
        "ns" => Duration::from_nanos(n),
        "us" => Duration::from_micros(n),
        "ms" => Duration::from_millis(n),
        "" | "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.saturating_mul(60)),
        "h" => Duration::from_secs(n.saturating_mul(3600)),
        _ => {
            return Err(format!(
                "unknown duration unit in {s:?}; use ns, us, ms, s, m or h"
            ));
        }
    };
    Ok(d)
}

/// Like [`parse_duration`], but at least 1 ms and at most 24 h, so every
/// wait is bounded.
fn parse_timeout(s: &str) -> Result<Duration, String> {
    let d = parse_duration(s)?;
    if d < Duration::from_millis(1) || d > Duration::from_secs(24 * 3600) {
        return Err(format!("expected a duration from 1ms to 24h, got {s:?}"));
    }
    Ok(d)
}

fn parse_gap(s: &str) -> Result<(Duration, Duration), String> {
    let (lo, hi) = s.split_once('-').unwrap_or((s, s));
    let (lo, hi) = (parse_duration(lo)?, parse_duration(hi)?);
    if lo > hi {
        return Err(format!("gap minimum exceeds maximum in {s:?}"));
    }
    if hi > Duration::from_secs(1) {
        return Err(format!("gap must be at most 1s, got {s:?}"));
    }
    Ok((lo, hi))
}

fn parse_hz(s: &str) -> Result<u32, String> {
    let lower = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = lower.strip_suffix("mhz") {
        (n, 1_000_000.0)
    } else if let Some(n) = lower.strip_suffix("khz") {
        (n, 1_000.0)
    } else {
        (lower.strip_suffix("hz").unwrap_or(&lower), 1.0)
    };
    match num.trim().parse::<f64>() {
        Ok(v) if v > 0.0 && v * mult <= 1e9 => Ok((v * mult).round() as u32),
        _ => Err(format!(
            "expected a clock like 16MHz (up to 1GHz), got {s:?}"
        )),
    }
}

fn parse_trigger(s: &str) -> Result<Trigger, String> {
    Trigger::parse(s)
}

fn parse_max_tx(s: &str) -> Result<u64, String> {
    match s.parse::<u64>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "expected a transaction count of at least 1, got {s:?}"
        )),
    }
}

fn parse_preview(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n <= 200 => Ok(n),
        _ => Err(format!("expected 0-200 preview lines, got {s:?}")),
    }
}

/// Arguments of `sp1der capture`.
#[derive(clap::Args, Debug)]
pub struct CaptureArgs {
    #[command(flatten)]
    device: DeviceArgs,

    /// What starts the capture: now, cs (any chip select), csN, pattern:HEX
    /// (bytes in the first 16 DO bytes) or pattern:HEX@N (first N bytes).
    #[arg(long, default_value = "cs", value_parser = parse_trigger)]
    trigger: Trigger,

    /// How long to wait for the trigger (e.g. 30s, 500ms, 2m).
    #[arg(long, default_value = "30s", value_parser = parse_timeout)]
    timeout: Duration,

    /// Stop after this many transactions.
    #[arg(long, default_value = "1000", value_parser = parse_max_tx)]
    max_tx: u64,

    /// Stop this long after the trigger, even if --max-tx is not reached.
    #[arg(long, default_value = "60s", value_parser = parse_timeout)]
    max_duration: Duration,

    /// The physical step to ask the operator for, e.g. "Power on the
    /// console with the SD Gecko in slot A".
    #[arg(long, value_name = "TEXT")]
    operator: Option<String>,

    /// Output .sp1cap file. Written only if the trigger fires.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,

    /// Decoded lines of the capture to print at the end (0 for none).
    #[arg(long, default_value = "10", value_parser = parse_preview)]
    preview: usize,
}

/// Arguments of `sp1der info`.
#[derive(clap::Args, Debug)]
pub struct InfoArgs {
    #[command(flatten)]
    device: DeviceArgs,
}

fn open_device(args: &DeviceArgs) -> Result<SimDevice, String> {
    let source = if let Some(path) = &args.sim_replay {
        load_replay(path)?
    } else if args.sim {
        SimSource::Synthetic(TrafficConfig {
            seed: args.sim_seed,
            clock_hz: args.sim_clock,
            devices: args.sim_devices.0.clone(),
            transactions: args.sim_tx,
            gap_ns: (
                u64::try_from(args.sim_gap.0.as_nanos()).unwrap_or(u64::MAX),
                u64::try_from(args.sim_gap.1.as_nanos()).unwrap_or(u64::MAX),
            ),
        })
    } else {
        return Err(
            "no device selected: USB devices are not supported yet; use --sim or --sim-replay FILE"
                .into(),
        );
    };
    Ok(SimDevice::new(SimConfig {
        source,
        operator_delay: args.sim_delay,
        faults: SimFaults {
            no_trigger: args.sim_no_trigger,
            overflow_at: args.sim_overflow_at,
            overflow_lost: args.sim_overflow_lost,
            truncate_after: args.sim_truncate_at,
        },
    }))
}

/// Read a capture for replay. Records up to a read error are kept, and the
/// error makes the replay end as a broken stream.
fn load_replay(path: &Path) -> Result<SimSource, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let reader =
        CaptureReader::new(BufReader::new(file)).map_err(|e| format!("{}: {e}", path.display()))?;
    let header = reader.header().clone();
    let mut records = Vec::new();
    let mut error = None;
    for r in reader {
        match r {
            Ok(r) => records.push(r),
            Err(e) => {
                error = Some(format!("{e} (replay of {})", path.display()));
                break;
            }
        }
    }
    Ok(SimSource::Replay {
        header,
        records,
        error,
    })
}

/// `sp1der info`.
pub fn run_info(args: &InfoArgs) -> ExitCode {
    let dev = match open_device(&args.device) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut out = io::stdout().lock();
    for line in dev.info().lines() {
        if writeln!(out, "{line}").is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn print_operator_action(out: &mut impl Write, a: &OperatorAction) -> io::Result<()> {
    writeln!(
        out,
        "operator action: kind={} required={} deadline={}",
        a.kind.as_str(),
        if a.required { "yes" } else { "no" },
        duration_text(a.deadline)
    )?;
    writeln!(out, "  {}", a.instruction)?;
    for n in &a.notes {
        writeln!(out, "  note: {n}")?;
    }
    Ok(())
}

/// Maximum chip selects listed in the summary.
const SUMMARY_MAX_DEVICES: usize = 8;

/// Counts taken while draining records, for the summary.
#[derive(Default)]
struct Tally {
    records: u64,
    per_cs: BTreeMap<ChipSelect, u64>,
}

impl Tally {
    fn add(&mut self, r: &Record) {
        self.records += 1;
        if let Record::Transaction(t) = r {
            *self.per_cs.entry(t.cs).or_default() += 1;
        }
    }

    fn devices_line(&self) -> String {
        let mut parts: Vec<String> = self
            .per_cs
            .iter()
            .take(SUMMARY_MAX_DEVICES)
            .map(|(&cs, n)| format!("{}={n}", format_cs(cs)))
            .collect();
        let more = self.per_cs.len().saturating_sub(SUMMARY_MAX_DEVICES);
        if more > 0 {
            parts.push(format!("+{more} more"));
        }
        if parts.is_empty() {
            "-".into()
        } else {
            parts.join(" ")
        }
    }
}

fn state_rank(s: &CaptureState) -> u8 {
    match s {
        CaptureState::Idle => 0,
        CaptureState::WaitingForTrigger => 1,
        CaptureState::Capturing => 2,
        CaptureState::Finished(_) => 3,
    }
}

/// Records taken from the device per drain call.
const DRAIN_BATCH: usize = 4096;

/// `sp1der capture`.
pub fn run_capture(args: &CaptureArgs) -> ExitCode {
    match capture(args) {
        Ok(code) => code,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn capture(args: &CaptureArgs) -> io::Result<ExitCode> {
    let mut dev = match open_device(&args.device) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return Ok(ExitCode::FAILURE);
        }
    };
    let req = CaptureRequest {
        mode: CaptureMode::Protocol,
        trigger: args.trigger.clone(),
        trigger_timeout: args.timeout,
        limits: CaptureLimits {
            max_transactions: args.max_tx,
            max_duration: Some(args.max_duration),
        },
        operator_prompt: args.operator.clone(),
    };
    let mut out = io::stdout().lock();
    let info = dev.info();
    writeln!(
        out,
        "device: {} ({})  trigger={}  timeout={}  max-tx={}  max-duration={}",
        info.name,
        info.transport,
        req.trigger,
        duration_text(req.trigger_timeout),
        req.limits.max_transactions,
        duration_text(args.max_duration)
    )?;
    let armed = match dev.arm(&req) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: arm failed: {e}");
            return Ok(ExitCode::FAILURE);
        }
    };
    print_operator_action(&mut out, &armed.operator_action)?;

    // Every wait is bounded, and so is the whole loop: the device must
    // finish within the trigger timeout plus the capture duration, plus a
    // grace period, or the host aborts it.
    let slice = Duration::from_secs(1);
    let grace = Duration::from_secs(10);
    let overall = args.timeout + args.max_duration + grace;
    let report_every = (args.timeout / 8).max(Duration::from_secs(5));
    let mut last_report = Duration::ZERO;
    let mut last_rank = 0;
    let mut writer: Option<CaptureWriter<BufWriter<File>>> = None;
    let mut tally = Tally::default();
    let mut waited = Duration::ZERO;
    let progress: Progress = loop {
        let mut p = match dev.wait(slice) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("error: wait failed: {e}");
                let _ = dev.abort();
                return Ok(ExitCode::FAILURE);
            }
        };
        waited += slice;
        if waited > overall && !p.is_finished() {
            eprintln!(
                "error: device did not finish within {}; aborting",
                duration_text(overall)
            );
            p = dev.abort().unwrap_or(p);
        }
        if writer.is_none()
            && let Some(header) = dev.capture_header()
        {
            let file = File::create(&args.output)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", args.output.display())))?;
            writer =
                Some(CaptureWriter::new(BufWriter::new(file), &header).map_err(io::Error::other)?);
        }
        if let Some(w) = writer.as_mut() {
            loop {
                let batch = dev.take_records(DRAIN_BATCH);
                if batch.is_empty() {
                    break;
                }
                for r in &batch {
                    tally.add(r);
                    w.write_record(r).map_err(io::Error::other)?;
                }
            }
        }
        let rank = state_rank(&p.state);
        if rank != last_rank || p.elapsed >= last_report + report_every {
            writeln!(out, "progress: {}", p.line())?;
            last_rank = rank;
            last_report = p.elapsed;
        }
        if p.is_finished() {
            break p;
        }
    };

    let CaptureState::Finished(end) = &progress.state else {
        unreachable!("loop exits only when finished");
    };
    let wrote = match writer {
        Some(w) => {
            w.finish()
                .map_err(io::Error::other)?
                .flush()
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", args.output.display())))?;
            true
        }
        None => false,
    };

    writeln!(out, "result: {end}")?;
    writeln!(
        out,
        "captured: {} transactions, {} records, devices: {}",
        progress.transactions,
        tally.records,
        tally.devices_line()
    )?;
    if progress.overflows > 0 {
        let unknown = if progress.overflows_unknown_count > 0 {
            format!(
                " (plus {} overflows with unknown count)",
                progress.overflows_unknown_count
            )
        } else {
            String::new()
        };
        let msg = format!(
            "OVERFLOW: {} overflow records, {} transactions lost{unknown}",
            progress.overflows, progress.lost_transactions
        );
        writeln!(out, "{msg}")?;
        eprintln!("warning: {msg}");
    }
    if wrote {
        writeln!(out, "wrote: {}", args.output.display())?;
        if args.preview > 0 {
            preview(&mut out, &args.output, args.preview)?;
        }
    } else {
        writeln!(out, "wrote: nothing (the capture never triggered)")?;
    }
    out.flush()?;

    Ok(match end {
        CaptureEnd::Complete(_) => ExitCode::SUCCESS,
        CaptureEnd::TriggerTimeout => {
            eprintln!(
                "error: trigger {} did not fire within {}",
                req.trigger,
                duration_text(req.trigger_timeout)
            );
            ExitCode::from(EXIT_TRIGGER_TIMEOUT)
        }
        CaptureEnd::Truncated { .. } => {
            if wrote {
                eprintln!(
                    "error: capture stream broke off ({end}); {} holds the records received before the break",
                    args.output.display()
                );
            } else {
                eprintln!(
                    "error: capture stream broke off before the trigger ({end}); no file written"
                );
            }
            ExitCode::from(EXIT_TRUNCATED)
        }
        CaptureEnd::Aborted => {
            eprintln!("error: capture aborted");
            ExitCode::FAILURE
        }
    })
}

/// Decode the first lines of the written file. This also proves the file
/// reads back.
fn preview(out: &mut impl Write, path: &Path, limit: usize) -> io::Result<()> {
    let file = File::open(path)?;
    let reader = CaptureReader::new(BufReader::new(file)).map_err(io::Error::other)?;
    writeln!(
        out,
        "preview (first {limit} lines; full output: sp1der decode {}):",
        path.display()
    )?;
    let opts = DecodeOptions {
        limit,
        ..DecodeOptions::default()
    };
    let summary = match decode::decode(reader, &opts, out) {
        Ok(s) => s,
        Err(DecodeFailure { error, .. }) => return Err(io::Error::other(error)),
    };
    if let Some(next) = summary.next_offset {
        writeln!(
            out,
            "-- more: sp1der decode {} --offset {next}",
            path.display()
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers() {
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(parse_duration("7"), Ok(Duration::from_secs(7)));
        assert!(parse_duration("1.5s").is_err());
        assert!(parse_duration("5d").is_err());
        assert!(parse_timeout("0s").is_err());
        assert!(parse_timeout("25h").is_err());
        assert_eq!(parse_hz("16MHz"), Ok(16_000_000));
        assert_eq!(parse_hz("500kHz"), Ok(500_000));
        assert_eq!(parse_hz("4000000"), Ok(4_000_000));
        assert!(parse_hz("0").is_err());
        assert_eq!(
            parse_gap("2us-20us"),
            Ok((Duration::from_micros(2), Duration::from_micros(20)))
        );
        assert!(parse_gap("20us-2us").is_err());
        assert_eq!(
            parse_devices("0,none").unwrap().0,
            vec![ChipSelect(0), ChipSelect::NONE]
        );
        assert!(parse_devices("255").is_err());
    }
}
