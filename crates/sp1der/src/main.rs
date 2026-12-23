//! SP1der command-line tool.

mod device_cmd;
mod selftest;
mod usb;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use sp1der_core::decode::{
    self, DEFAULT_LIMIT, DEFAULT_MAX_BYTES, DecodeFailure, DecodeOptions, DecodeSummary,
};
use sp1der_core::model::ChipSelect;
use sp1der_core::sp1cap::{CaptureError, CaptureReader};

#[derive(Parser)]
#[command(name = "sp1der", version, about = "SP1der EXI bus analyzer tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print a capture as one line per transaction.
    ///
    /// Output is bounded: at most --limit lines, then a footer giving the
    /// --offset to continue from. Runs of identical transactions collapse
    /// into one "xN identical" line. Edge records (CS and INT) are hidden
    /// unless --edges is given; the footer counts the hidden ones.
    Decode(DecodeArgs),

    /// Show what the selected device reports about itself.
    ///
    /// Uses the attached USB analyzer (--device SERIAL picks one when
    /// several are attached), or a simulated device with --sim or
    /// --sim-replay FILE.
    Info(device_cmd::InfoArgs),

    /// Arm a capture, wait for it with a timeout, and write a .sp1cap file.
    ///
    /// Prints the operator action (the physical step a human must take),
    /// progress lines, and a bounded summary with a short decoded preview.
    /// Exit status: 0 complete with no data lost, 1 error
    /// (including stdout closing: during the capture the device is aborted
    /// and the unfinished file removed; during the summary the finished
    /// file is kept), 2 usage error, 3 trigger timeout (no file written), 4
    /// stream broke off (the file holds the records received before the
    /// break), 5 complete but data was lost to overflow (the file holds
    /// everything received, including the overflow records).
    Capture(device_cmd::CaptureArgs),

    /// Run the analyzer's loopback self-test and check the capture bit for
    /// bit at each generator clock.
    ///
    /// The generator drives the capture lines through the self-test
    /// jumpers. Never run it with the board in a console, or with a DUT
    /// fitted that is not held in reset. The command first prints an
    /// operator action and does nothing more until run with
    /// --confirm-safe. Prints one PASS or FAIL line per clock, with the
    /// first mismatches. Exit status: 0 all clocks passed, 1 error, 2 usage
    /// error, 3 at least one clock failed, 4 the firmware refused to start
    /// (its reason is printed verbatim), 5 not confirmed (--confirm-safe
    /// missing).
    Selftest(selftest::SelfTestArgs),
}

#[derive(clap::Args)]
struct DecodeArgs {
    /// The .sp1cap file to decode.
    file: PathBuf,

    /// Maximum number of transaction lines to print.
    #[arg(long, default_value_t = DEFAULT_LIMIT, value_parser = parse_limit)]
    limit: usize,

    /// Start at this record index (as printed after '#').
    #[arg(long, default_value_t = 0)]
    offset: u64,

    /// Show only this chip select (device number), or "none" for traffic
    /// with no chip select. Overflow records are always shown. With
    /// --edges, a CS edge is shown when the transaction it starts or ends
    /// has this chip select; INT edges are always shown.
    #[arg(long, value_parser = parse_cs)]
    cs: Option<ChipSelect>,

    /// Print every transaction instead of collapsing identical repeats.
    #[arg(long)]
    no_collapse: bool,

    /// Maximum byte columns shown per direction.
    #[arg(long, default_value_t = DEFAULT_MAX_BYTES, value_parser = parse_bytes)]
    bytes: usize,

    /// Also print edge records (chip select and INT edges), one line each.
    /// CS edges never break a run of identical transactions: those inside
    /// a collapsed run are counted on its line. An INT edge ends the run
    /// and prints.
    #[arg(long)]
    edges: bool,
}

fn parse_limit(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!("expected a line count of at least 1, got {s:?}")),
    }
}

fn parse_bytes(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if (1..=4096).contains(&n) => Ok(n),
        _ => Err(format!("expected 1-4096 byte columns, got {s:?}")),
    }
}

fn parse_cs(s: &str) -> Result<ChipSelect, String> {
    if s.eq_ignore_ascii_case("none") || s == "-" {
        return Ok(ChipSelect::NONE);
    }
    match s.parse::<u8>() {
        Ok(n) if ChipSelect(n) != ChipSelect::NONE => Ok(ChipSelect(n)),
        _ => Err(format!(
            "expected a device number 0-254 or \"none\", got {s:?}"
        )),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Decode(args) => run_decode(&args),
        Command::Info(args) => device_cmd::run_info(&args),
        Command::Capture(args) => device_cmd::run_capture(&args),
        Command::Selftest(args) => selftest::run_selftest(&args),
    }
}

/// Print the lines that follow the decoded records: how many edge records
/// were hidden, where to continue when the limit was hit, or that the
/// offset is past the end.
fn write_footer<W: Write>(
    out: &mut W,
    opts: &DecodeOptions,
    summary: &DecodeSummary,
) -> io::Result<()> {
    if summary.edges_hidden > 0 {
        writeln!(out, "{}", decode::edges_hidden_line(summary.edges_hidden))?;
    }
    if let Some(next) = summary.next_offset {
        writeln!(
            out,
            "-- limit of {} lines reached; continue with --offset {next}",
            opts.limit
        )?;
    }
    if summary.offset_past_end {
        writeln!(
            out,
            "-- offset {} is past the last record ({} records)",
            opts.offset, summary.records_read
        )?;
    }
    Ok(())
}

/// Exit quietly when the reader of our output goes away (e.g. `| head`).
fn is_broken_pipe(e: &CaptureError) -> bool {
    matches!(e, CaptureError::Io(io) if io.kind() == io::ErrorKind::BrokenPipe)
}

fn run_decode(args: &DecodeArgs) -> ExitCode {
    let file = match File::open(&args.file) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {}: {e}", args.file.display());
            return ExitCode::FAILURE;
        }
    };
    let reader = match CaptureReader::new(BufReader::new(file)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {}: {e}", args.file.display());
            return ExitCode::FAILURE;
        }
    };
    let opts = DecodeOptions {
        offset: args.offset,
        limit: args.limit,
        cs: args.cs,
        collapse: !args.no_collapse,
        max_bytes: args.bytes,
        edges: args.edges,
    };
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let header = decode::header_line(reader.version(), reader.header());
    let result = writeln!(out, "{header}")
        .map_err(CaptureError::Io)
        .and_then(|()| {
            // On a read error, still print the continuation footer for what
            // was decoded, then report the error.
            let (summary, error) = match decode::decode(reader, &opts, &mut out) {
                Ok(summary) => (summary, None),
                Err(DecodeFailure { error, summary }) => (summary, Some(error)),
            };
            write_footer(&mut out, &opts, &summary)?;
            error.map_or(Ok(()), Err)
        });
    let flushed = out.flush().map_err(CaptureError::Io);
    match result.and(flushed) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if is_broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}: {e}", args.file.display());
            ExitCode::FAILURE
        }
    }
}
