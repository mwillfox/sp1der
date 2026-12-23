//! `sp1der info` and `sp1der capture`: device selection (the USB analyzer
//! or a simulated device) and the capture flow (arm, operator action,
//! bounded waits, write, summary).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sp1der_core::decode::{self, DecodeFailure, DecodeOptions, format_cs};
use sp1der_core::device::sim::{SimConfig, SimDevice, SimFaults, SimSource};
use sp1der_core::device::{
    CaptureEnd, CaptureLimits, CaptureMode, CaptureRequest, CaptureState, Device, OperatorAction,
    Progress, Trigger, duration_text, parse_device_number, validate_operator_prompt,
};
use sp1der_core::model::{ChipSelect, Record};
use sp1der_core::sp1cap::{CaptureReader, CaptureWriter, Header};
use sp1der_core::synth::{FIXTURE_SEED, TrafficConfig};

use crate::usb;

/// Exit status when the trigger did not fire before `--timeout`.
pub const EXIT_TRIGGER_TIMEOUT: u8 = 3;
/// Exit status when the record stream broke off; the file holds what
/// arrived before the break.
pub const EXIT_TRUNCATED: u8 = 4;
/// Exit status when a capture completed but lost data to overflow; the
/// file holds every record received, including the overflow records.
pub const EXIT_OVERFLOW: u8 = 5;

/// Which device to use: the USB analyzer (the default), or a simulated
/// device.
#[derive(clap::Args, Debug)]
#[command(group(clap::ArgGroup::new("device").args(["sim", "sim_replay"]).multiple(false)))]
pub struct DeviceArgs {
    /// USB serial number of the analyzer to use. Needed only when more
    /// than one is attached; with one attached it is found on its own.
    #[arg(
        long = "device",
        value_name = "SERIAL",
        conflicts_with = "device",
        help_heading = "Device"
    )]
    usb_device: Option<String>,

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
    // The default is `TrafficConfig::default().clock_hz`, from
    // `sp1der_core::exi::NOMINAL_SPEEDS_HZ`; a test checks they agree.
    #[arg(long, default_value = "16MHz", value_parser = parse_hz, requires = "sim", help_heading = "Simulator")]
    sim_clock: u32,

    /// Chip selects of synthetic traffic: comma-separated device numbers,
    /// "none" for traffic with no chip select.
    // The default is `TrafficConfig::default().devices`: slot A and SP1, from
    // `sp1der_core::exi`; a test checks they agree.
    #[arg(long, default_value = "0,2", value_parser = parse_devices, requires = "sim", help_heading = "Simulator")]
    sim_devices: Devices,

    /// Number of synthetic transactions the simulated bus produces (at most
    /// 10000000).
    #[arg(
        long,
        default_value_t = 2_000,
        value_parser = clap::value_parser!(u64).range(0..=SIM_MAX_TX),
        requires = "sim",
        help_heading = "Simulator"
    )]
    sim_tx: u64,

    /// Idle gap between synthetic transactions, MIN-MAX (e.g. 2us-20us), at
    /// most 1s.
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

    /// Transactions lost in the injected overflow (0: unknown count; at
    /// most 10000000).
    #[arg(
        long,
        value_name = "N",
        default_value_t = 5,
        value_parser = clap::value_parser!(u64).range(0..=SIM_MAX_TX),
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

/// Largest `--sim-tx` and `--sim-overflow-lost`, so a simulated capture
/// does a bounded amount of work.
const SIM_MAX_TX: u64 = 10_000_000;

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
        match parse_device_number(part) {
            Some(n) if ChipSelect(n) != ChipSelect::NONE => out.push(ChipSelect(n)),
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

pub(crate) fn parse_hz(s: &str) -> Result<u32, String> {
    let lower = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = lower.strip_suffix("ghz") {
        (n, 1_000_000_000.0)
    } else if let Some(n) = lower.strip_suffix("mhz") {
        (n, 1_000_000.0)
    } else if let Some(n) = lower.strip_suffix("khz") {
        (n, 1_000.0)
    } else {
        (lower.strip_suffix("hz").unwrap_or(&lower), 1.0)
    };
    // Round first, so a tiny value that rounds to 0 Hz is rejected.
    match num.trim().parse::<f64>().map(|v| (v * mult).round()) {
        Ok(hz) if (1.0..=1e9).contains(&hz) => Ok(hz as u32),
        _ => Err(format!(
            "expected a clock from 1Hz to 1GHz, like 16MHz, got {s:?}"
        )),
    }
}

fn parse_operator(s: &str) -> Result<String, String> {
    validate_operator_prompt(s).map(|()| s.to_string())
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
    /// console with the SD Gecko in slot A". One line, at most 200
    /// characters.
    #[arg(long, value_name = "TEXT", value_parser = parse_operator)]
    operator: Option<String>,

    /// Output .sp1cap file. Written only if the trigger fires. An existing
    /// file is removed once the device is armed, so after the run FILE
    /// exists only if this run wrote it. Must not be a directory or the
    /// --sim-replay input.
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

fn open_device(args: &DeviceArgs) -> Result<Box<dyn Device>, String> {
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
        return Ok(Box::new(usb::open(args.usb_device.as_deref())?));
    };
    Ok(Box::new(SimDevice::new(SimConfig {
        source,
        operator_delay: args.sim_delay,
        faults: SimFaults {
            no_trigger: args.sim_no_trigger,
            overflow_at: args.sim_overflow_at,
            overflow_lost: args.sim_overflow_lost,
            truncate_after: args.sim_truncate_at,
        },
    })))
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

pub(crate) fn print_operator_action(out: &mut impl Write, a: &OperatorAction) -> io::Result<()> {
    writeln!(
        out,
        "operator action: kind={} required={} deadline={}",
        a.kind.as_str(),
        if a.required { "yes" } else { "no" },
        if a.deadline.is_zero() {
            "none".into()
        } else {
            duration_text(a.deadline)
        }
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

/// How long one `wait` call may block.
const WAIT_SLICE: Duration = Duration::from_secs(1);

/// Wall-clock slack on top of `--timeout` plus `--max-duration` before the
/// host gives up on the device and aborts it.
const DEADLINE_GRACE: Duration = Duration::from_secs(10);

/// Abort attempts before the host reports that the device did not stop.
const ABORT_ATTEMPTS: u32 = 3;

/// How long each abort attempt may take.
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Most periodic progress lines per phase (waiting for the trigger,
/// capturing). State changes add at most 3 more, so a capture prints at
/// most 19 progress lines whatever its duration.
const PROGRESS_LINES_PER_PHASE: u32 = 8;

/// Decides which `progress:` lines to print: every state change, plus at
/// most [`PROGRESS_LINES_PER_PHASE`] evenly spaced lines per phase, on the
/// device's clock.
struct ProgressPrinter {
    trigger_timeout: Duration,
    max_duration: Duration,
    rank: u8,
    phase_lines: u32,
    last: Duration,
}

impl ProgressPrinter {
    fn new(trigger_timeout: Duration, max_duration: Duration) -> Self {
        ProgressPrinter {
            trigger_timeout,
            max_duration,
            rank: 0,
            phase_lines: 0,
            last: Duration::ZERO,
        }
    }

    fn should_print(&mut self, p: &Progress) -> bool {
        let rank = state_rank(&p.state);
        if rank != self.rank {
            self.rank = rank;
            self.phase_lines = 0;
            self.last = p.elapsed;
            return true;
        }
        let phase = match p.state {
            CaptureState::Capturing => self.max_duration,
            _ => self.trigger_timeout,
        };
        let every = (phase / PROGRESS_LINES_PER_PHASE).max(WAIT_SLICE);
        if self.phase_lines < PROGRESS_LINES_PER_PHASE && p.elapsed >= self.last + every {
            self.phase_lines += 1;
            self.last = p.elapsed;
            return true;
        }
        false
    }
}

/// Abort the device, retrying a bounded number of times. Succeeds only once
/// the device reports the capture finished.
pub(crate) fn abort_bounded(dev: &mut dyn Device) -> Result<Progress, String> {
    let mut last = String::new();
    for _ in 0..ABORT_ATTEMPTS {
        match dev.abort(ABORT_TIMEOUT) {
            Ok(p) if p.is_finished() => return Ok(p),
            Ok(p) => last = format!("still {}", p.line()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!(
        "device did not stop after {ABORT_ATTEMPTS} abort attempts ({last}); the capture may still be running on the device"
    ))
}

/// The output file of one capture. It exists only once the capture has
/// triggered, and is removed again if the run fails before it is finished.
struct OutputFile<'a> {
    path: &'a Path,
    writer: Option<CaptureWriter<BufWriter<File>>>,
    created: bool,
    done: bool,
}

impl OutputFile<'_> {
    fn path_err(&self, e: impl std::fmt::Display, kind: io::ErrorKind) -> io::Error {
        io::Error::new(kind, format!("{}: {e}", self.path.display()))
    }

    fn create(&mut self, header: &Header) -> io::Result<()> {
        let file = File::create(self.path).map_err(|e| self.path_err(&e, e.kind()))?;
        let w = CaptureWriter::new(BufWriter::new(file), header)
            .map_err(|e| self.path_err(e, io::ErrorKind::Other))?;
        self.writer = Some(w);
        self.created = true;
        Ok(())
    }

    /// Finish the file. Returns whether one was written.
    fn finish(&mut self) -> io::Result<bool> {
        let Some(w) = self.writer.take() else {
            return Ok(false);
        };
        w.finish()
            .map_err(|e| self.path_err(e, io::ErrorKind::Other))?
            .flush()
            .map_err(|e| self.path_err(&e, e.kind()))?;
        self.done = true;
        Ok(true)
    }

    /// Remove an unfinished file after a failure.
    fn discard(&mut self) {
        self.writer = None;
        if self.created && !self.done {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// Exit status for a usage error, as clap uses.
const EXIT_USAGE: u8 = 2;

/// Reject an `-o` that is a directory or the `--sim-replay` input, before
/// anything is armed or removed: a run removes an existing `-o` file.
fn check_output(args: &CaptureArgs) -> Result<(), String> {
    let out = &args.output;
    if out.is_dir() {
        return Err(format!("-o {}: is a directory", out.display()));
    }
    if let Some(input) = &args.device.sim_replay
        && out.exists()
        && let (Ok(a), Ok(b)) = (out.canonicalize(), input.canonicalize())
        && a == b
    {
        return Err(format!(
            "-o {} is the --sim-replay input; choose another output file",
            out.display()
        ));
    }
    Ok(())
}

/// `sp1der capture`.
///
/// On any failure after arming (a device error, a host-side deadline, a
/// write error, or stdout closing), the device is aborted (bounded), an
/// unfinished output file is removed, and the exit status is 1. A file
/// already finished (stdout closing during the summary) is kept.
pub fn run_capture(args: &CaptureArgs) -> ExitCode {
    if let Err(e) = check_output(args) {
        eprintln!("error: {e}");
        return ExitCode::from(EXIT_USAGE);
    }
    let mut dev = match open_device(&args.device) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut file = OutputFile {
        path: &args.output,
        writer: None,
        created: false,
        done: false,
    };
    let mut stopped = false;
    let result = capture(args, dev.as_mut(), &mut file, &mut stopped);
    match result {
        Ok(code) => code,
        Err(e) => {
            if !stopped && let Err(abort) = abort_bounded(dev.as_mut()) {
                eprintln!("error: {abort}");
            }
            file.discard();
            if e.kind() == io::ErrorKind::BrokenPipe {
                eprintln!("error: output closed (broken pipe)");
            } else {
                eprintln!("error: {e}");
            }
            if !file.done {
                eprintln!("error: capture stopped; no file kept");
            }
            ExitCode::FAILURE
        }
    }
}

/// The capture flow. `stopped` is set once the device needs no abort
/// (never armed, finished, or abort already attempted).
fn capture(
    args: &CaptureArgs,
    dev: &mut dyn Device,
    file: &mut OutputFile<'_>,
    stopped: &mut bool,
) -> io::Result<ExitCode> {
    *stopped = true;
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
        info.display_name(),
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
    *stopped = false;

    // FILE exists after the run only if this run wrote it: a file left by
    // an earlier run must not pass for this capture's result.
    let removed_stale = match std::fs::remove_file(file.path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(file.path_err(&e, e.kind())),
    };
    print_operator_action(&mut out, &armed.operator_action)?;

    let deadline = args.timeout + args.max_duration + DEADLINE_GRACE;
    let mut printer = ProgressPrinter::new(args.timeout, args.max_duration);
    let mut tally = Tally::default();
    let progress = drive(
        dev,
        file,
        &mut out,
        &mut printer,
        &mut tally,
        deadline,
        stopped,
    )?;
    *stopped = true;

    let CaptureState::Finished(end) = &progress.state else {
        unreachable!("drive returns only when finished");
    };
    let wrote = file.finish()?;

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
        eprintln!("error: {msg}");
    }
    if wrote {
        writeln!(out, "wrote: {}", args.output.display())?;
        if args.preview > 0 {
            preview(&mut out, &args.output, args.preview)?;
        }
    } else if removed_stale {
        writeln!(
            out,
            "wrote: nothing (the capture never triggered); removed the old {}",
            args.output.display()
        )?;
    } else {
        writeln!(out, "wrote: nothing (the capture never triggered)")?;
    }
    out.flush()?;

    Ok(match end {
        CaptureEnd::Complete(_) if progress.overflows > 0 => ExitCode::from(EXIT_OVERFLOW),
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

/// Wait for the device in bounded slices, writing records as they arrive,
/// until the capture finishes. If it has not finished `deadline` after the
/// call (wall clock), abort it; if that fails too, return an error.
fn drive(
    dev: &mut dyn Device,
    file: &mut OutputFile<'_>,
    out: &mut impl Write,
    printer: &mut ProgressPrinter,
    tally: &mut Tally,
    deadline: Duration,
    stopped: &mut bool,
) -> io::Result<Progress> {
    let started = Instant::now();
    loop {
        let mut p = dev
            .wait(WAIT_SLICE)
            .map_err(|e| io::Error::other(format!("wait failed: {e}")))?;
        if !p.is_finished() && started.elapsed() > deadline {
            eprintln!(
                "error: device did not finish within {} (wall clock); aborting",
                duration_text(deadline)
            );
            *stopped = true;
            p = abort_bounded(dev).map_err(io::Error::other)?;
        }
        if file.writer.is_none()
            && let Some(header) = dev.capture_header()
        {
            file.create(&header)?;
        }
        if let Some(w) = file.writer.as_mut() {
            loop {
                let batch = dev.take_records(DRAIN_BATCH);
                if batch.is_empty() {
                    break;
                }
                for r in &batch {
                    tally.add(r);
                    w.write_record(r)
                        .map_err(|e| io::Error::other(format!("{}: {e}", file.path.display())))?;
                }
            }
        }
        if printer.should_print(&p) {
            writeln!(out, "progress: {}", p.line())?;
        }
        if p.is_finished() {
            return Ok(p);
        }
    }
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
    if summary.edges_hidden > 0 {
        let n = summary.edges_hidden;
        let what = if n == 1 { "record" } else { "records" };
        writeln!(
            out,
            "-- {n} edge {what} hidden; sp1der decode --edges shows them"
        )?;
    }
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
        assert_eq!(parse_hz("1GHz"), Ok(1_000_000_000));
        assert!(parse_hz("0").is_err());
        assert!(parse_hz("0.0001Hz").is_err());
        assert!(parse_hz("1.1GHz").is_err());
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
        assert!(parse_devices("+2").is_err());
    }

    /// The `--sim-clock` and `--sim-devices` defaults are strings, so check
    /// them against the `sp1der_core::exi` constants behind `TrafficConfig`.
    #[test]
    fn sim_defaults_match_traffic_config() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            device: DeviceArgs,
        }
        let cli = Cli::try_parse_from(["sp1der", "--sim"]).unwrap();
        let traffic = TrafficConfig::default();
        assert_eq!(cli.device.sim_clock, traffic.clock_hz);
        assert_eq!(cli.device.sim_devices.0, traffic.devices);
    }

    /// A device that never finishes; abort fails unless `abort_works`.
    struct Stuck {
        abort_works: bool,
        aborts: u32,
        finished: bool,
    }

    impl Device for Stuck {
        fn info(&self) -> sp1der_core::device::DeviceInfo {
            unimplemented!()
        }
        fn arm(
            &mut self,
            _: &CaptureRequest,
        ) -> Result<sp1der_core::device::Armed, sp1der_core::device::DeviceError> {
            unimplemented!()
        }
        fn wait(&mut self, _: Duration) -> Result<Progress, sp1der_core::device::DeviceError> {
            Ok(self.progress())
        }
        fn take_records(&mut self, _: usize) -> Vec<Record> {
            Vec::new()
        }
        fn capture_header(&self) -> Option<Header> {
            None
        }
        fn abort(&mut self, _: Duration) -> Result<Progress, sp1der_core::device::DeviceError> {
            self.aborts += 1;
            if self.abort_works {
                self.finished = true;
                Ok(self.progress())
            } else {
                Err(sp1der_core::device::DeviceError::Timeout(
                    "no answer".into(),
                ))
            }
        }
    }

    impl Stuck {
        fn progress(&self) -> Progress {
            Progress {
                state: if self.finished {
                    CaptureState::Finished(CaptureEnd::Aborted)
                } else {
                    CaptureState::WaitingForTrigger
                },
                elapsed: Duration::ZERO,
                triggered_after: None,
                transactions: 0,
                overflows: 0,
                lost_transactions: 0,
                overflows_unknown_count: 0,
                pending_records: 0,
            }
        }
    }

    fn drive_stuck(dev: &mut Stuck) -> (io::Result<Progress>, bool) {
        let path = PathBuf::from("unused.sp1cap");
        let mut file = OutputFile {
            path: &path,
            writer: None,
            created: false,
            done: false,
        };
        let mut out = Vec::new();
        let mut printer = ProgressPrinter::new(Duration::from_secs(1), Duration::from_secs(1));
        let mut stopped = false;
        let r = drive(
            dev,
            &mut file,
            &mut out,
            &mut printer,
            &mut Tally::default(),
            Duration::ZERO,
            &mut stopped,
        );
        (r, stopped)
    }

    #[test]
    fn host_deadline_aborts_a_stuck_device() {
        let mut dev = Stuck {
            abort_works: true,
            aborts: 0,
            finished: false,
        };
        let (r, stopped) = drive_stuck(&mut dev);
        assert_eq!(
            r.unwrap().state,
            CaptureState::Finished(CaptureEnd::Aborted)
        );
        assert!(stopped);
        assert_eq!(dev.aborts, 1);
    }

    #[test]
    fn failed_aborts_are_bounded_and_reported() {
        let mut dev = Stuck {
            abort_works: false,
            aborts: 0,
            finished: false,
        };
        let (r, stopped) = drive_stuck(&mut dev);
        let e = r.unwrap_err().to_string();
        assert!(e.contains("did not stop after 3 abort attempts"), "{e}");
        assert!(e.contains("no answer"), "{e}");
        assert!(stopped);
        assert_eq!(dev.aborts, ABORT_ATTEMPTS);
    }

    #[test]
    fn progress_lines_are_bounded_per_phase() {
        let day = Duration::from_secs(24 * 3600);
        let mut printer = ProgressPrinter::new(day, day);
        let mut p = Stuck {
            abort_works: true,
            aborts: 0,
            finished: false,
        }
        .progress();
        let mut lines = 0;
        for state in [CaptureState::WaitingForTrigger, CaptureState::Capturing] {
            p.state = state;
            for _ in 0..day.as_secs() {
                p.elapsed += Duration::from_secs(1);
                lines += u32::from(printer.should_print(&p));
            }
        }
        p.state = CaptureState::Finished(CaptureEnd::Aborted);
        lines += u32::from(printer.should_print(&p));
        assert!(lines <= 3 + 2 * PROGRESS_LINES_PER_PHASE, "{lines}");
        assert!(lines >= 2 * PROGRESS_LINES_PER_PHASE, "{lines}");
    }
}
