//! The host-side device interface: what a capture backend can do.
//!
//! [`Device`] is implemented by the simulator ([`sim::SimDevice`]) and by
//! the USB backend in the `sp1der` binary. Everything here is a host-side
//! domain type, not a wire format: the USB backend translates the
//! `sp1der-proto` protocol to and from these types (AGENTS.md, hard rule 2),
//! so the CLI, the MCP server and the browser GUI work with any backend.
//!
//! # Capture flow
//!
//! 1. [`Device::arm`] with a [`CaptureRequest`]. It returns an [`Armed`]
//!    carrying an [`OperatorAction`]: the physical step a human must take
//!    (for example "Power on the console with the SD Gecko in slot A"). The
//!    MCP `arm_capture` tool returns it verbatim (AGENTS.md, hard rule 6).
//! 2. Call [`Device::wait`] with a timeout until the state is
//!    [`CaptureState::Finished`]. Each call returns within its timeout,
//!    with [`Progress`], and never blocks longer.
//! 3. Drain records with [`Device::take_records`] (bounded per call) and
//!    write them under [`Device::capture_header`].
//! 4. To stop early, call [`Device::abort`], which also takes a timeout.
//!
//! # Host-native only
//!
//! [`Device`] is synchronous: [`Device::wait`] may block the calling thread
//! for up to its timeout while it reads the transport. That suits the CLI
//! and the MCP server (which can run it on a blocking thread), but not a
//! browser, where WebUSB transfers are promises and the page's thread must
//! never block. `wait(Duration::ZERO)` is a non-blocking poll, but it still
//! needs a transport it can read synchronously. The browser GUI will
//! instead drive a sans-IO capture state machine: the page awaits WebUSB
//! transfers and feeds the received bytes in, and the same domain types
//! ([`Progress`], [`CaptureEnd`], [`Record`]) come out. That split is
//! planned, not built; see `docs/architecture.md`, "Device interface".
//!
//! Every arm carries a trigger timeout, so a trigger that never fires ends
//! the capture with [`CaptureEnd::TriggerTimeout`]. Lost data is an
//! [`Record::Overflow`] in the stream and is counted in [`Progress`].
//! Neither is ever silent.

pub mod sim;

use core::fmt;
use core::time::Duration;

use crate::model::{ChipSelect, PinAssignment, Record};
use crate::sp1cap::Header;
use crate::text;

/// How a device is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A simulated device in this process. No hardware involved.
    Simulated,
    /// An SP1der board over USB.
    Usb,
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Transport::Simulated => "simulated",
            Transport::Usb => "usb",
        })
    }
}

/// Capture modes. See `docs/architecture.md`, "Firmware".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureMode {
    /// Sample DO, DI and CS on each active clock edge; one record per
    /// transaction.
    Protocol,
}

impl fmt::Display for CaptureMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureMode::Protocol => f.write_str("protocol"),
        }
    }
}

/// What a device reports about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Human-readable name, e.g. `SP1der simulator`.
    pub name: String,
    /// How the device is reached.
    pub transport: Transport,
    /// Analyzer firmware version, if the device has firmware.
    pub firmware: Option<String>,
    /// Serial number, if the device has one.
    pub serial: Option<String>,
    /// Which analyzer GPIO samples which signal.
    pub pin_map: Vec<PinAssignment>,
    /// Capture ring buffer size in bytes, if the device has one.
    pub buffer_bytes: Option<u32>,
    /// Nominal EXI clock the device expects, in hertz, if known.
    pub nominal_clock_hz: Option<u32>,
    /// Capture modes the device supports.
    pub modes: Vec<CaptureMode>,
    /// Trigger kinds the device supports.
    pub triggers: Vec<TriggerKind>,
    /// Free-form, one-line detail (for the simulator: what it plays back).
    pub detail: Option<String>,
}

/// Maximum characters of a device-supplied string shown by
/// [`DeviceInfo::lines`].
pub const INFO_MAX_CHARS: usize = 96;

impl DeviceInfo {
    /// The name, cut to [`INFO_MAX_CHARS`] and made safe for one-line
    /// output (it comes from the device).
    pub fn display_name(&self) -> String {
        text::bounded(&self.name, INFO_MAX_CHARS)
    }

    /// The info as a few bounded `key: value` lines. Strings come from the
    /// device, so each is cut to [`INFO_MAX_CHARS`].
    pub fn lines(&self) -> Vec<String> {
        let opt = |v: &Option<String>| {
            v.as_deref()
                .map(|v| text::bounded(v, INFO_MAX_CHARS))
                .unwrap_or_else(|| "-".into())
        };
        let pins = if self.pin_map.is_empty() {
            "-".to_string()
        } else {
            let shown: Vec<String> = self
                .pin_map
                .iter()
                .take(crate::decode::HEADER_MAX_PINS)
                .map(|p| match p.signal.name() {
                    Some(n) => format!("{n}:{}", p.gpio),
                    None => format!("sig{}:{}", p.signal.0, p.gpio),
                })
                .collect();
            let more = self
                .pin_map
                .len()
                .saturating_sub(crate::decode::HEADER_MAX_PINS);
            if more > 0 {
                format!("{},+{more} more", shown.join(","))
            } else {
                shown.join(",")
            }
        };
        let list = |items: Vec<String>| {
            if items.is_empty() {
                "-".to_string()
            } else {
                items.join(",")
            }
        };
        vec![
            format!("device: {}", self.display_name()),
            format!("transport: {}", self.transport),
            format!("firmware: {}", opt(&self.firmware)),
            format!("serial: {}", opt(&self.serial)),
            format!("pins: {pins}"),
            format!(
                "buffer: {}",
                self.buffer_bytes
                    .map_or_else(|| "-".into(), |b| format!("{b} bytes"))
            ),
            format!(
                "nominal clock: {}",
                self.nominal_clock_hz.map_or_else(|| "-".into(), text::hz)
            ),
            format!(
                "modes: {}",
                list(self.modes.iter().map(ToString::to_string).collect())
            ),
            format!(
                "triggers: {}",
                list(self.triggers.iter().map(ToString::to_string).collect())
            ),
            format!("detail: {}", opt(&self.detail)),
        ]
    }
}

/// The kinds of [`Trigger`], for capability lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    /// [`Trigger::Immediate`].
    Immediate,
    /// [`Trigger::CsFall`].
    CsFall,
    /// [`Trigger::Pattern`].
    Pattern,
    /// [`Trigger::IntEdge`].
    IntEdge,
}

impl fmt::Display for TriggerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TriggerKind::Immediate => "now",
            TriggerKind::CsFall => "cs",
            TriggerKind::Pattern => "pattern",
            TriggerKind::IntEdge => "int",
        })
    }
}

/// What starts a capture. See `docs/architecture.md`, "Triggers".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// Start as soon as the device is armed.
    Immediate,
    /// Start on a chip select falling edge: any device's when `None`,
    /// otherwise only this device's.
    ///
    /// On the board, only SP1's own chip select reaches the SP1 connector
    /// (`docs/exi-facts.md`, "Channels and visibility"; not verified yet),
    /// so a live capture can see one CS line. `Some(cs)` names the device
    /// number that a record's [`ChipSelect`] carries: it matters for
    /// replayed or simulated captures, which may hold several devices, and
    /// for a board whose firmware labels its CS line with a device number.
    /// It is never a promise that the board can see other devices' chip
    /// selects.
    CsFall(Option<ChipSelect>),
    /// Start on the first transaction whose first `within` DO bytes contain
    /// `bytes`.
    Pattern {
        /// The byte sequence to look for. Never empty.
        bytes: Vec<u8>,
        /// How many leading DO bytes to search.
        within: usize,
    },
    /// Start on an edge of the INT line.
    IntEdge,
}

/// Default search window for a [`Trigger::Pattern`], in bytes.
pub const DEFAULT_PATTERN_WITHIN: usize = 16;

impl Trigger {
    /// The trigger's kind.
    pub fn kind(&self) -> TriggerKind {
        match self {
            Trigger::Immediate => TriggerKind::Immediate,
            Trigger::CsFall(_) => TriggerKind::CsFall,
            Trigger::Pattern { .. } => TriggerKind::Pattern,
            Trigger::IntEdge => TriggerKind::IntEdge,
        }
    }

    /// Parse the CLI form: `now`, `cs` (any chip select), `csN`, `int`, or
    /// `pattern:HEX[@N]` (hex bytes within the first N DO bytes, default
    /// [`DEFAULT_PATTERN_WITHIN`]).
    pub fn parse(s: &str) -> Result<Trigger, String> {
        let lower = s.to_ascii_lowercase();
        match lower.as_str() {
            "now" | "immediate" => return Ok(Trigger::Immediate),
            "cs" => return Ok(Trigger::CsFall(None)),
            "int" => return Ok(Trigger::IntEdge),
            _ => {}
        }
        if let Some(n) = lower.strip_prefix("cs") {
            return match parse_device_number(n) {
                Some(n) if ChipSelect(n) != ChipSelect::NONE => {
                    Ok(Trigger::CsFall(Some(ChipSelect(n))))
                }
                _ => Err(format!("bad chip select in trigger {s:?}")),
            };
        }
        if let Some(rest) = lower.strip_prefix("pattern:") {
            let (hex, within) = match rest.split_once('@') {
                Some((hex, n)) => match parse_decimal(n) {
                    Some(n) if n >= 1 => (hex, n),
                    _ => return Err(format!("bad search window in trigger {s:?}")),
                },
                None => (rest, DEFAULT_PATTERN_WITHIN),
            };
            let bytes = parse_hex(hex).ok_or_else(|| format!("bad hex bytes in trigger {s:?}"))?;
            if bytes.is_empty() || bytes.len() > within {
                return Err(format!(
                    "trigger {s:?}: pattern must be 1 to {within} bytes"
                ));
            }
            return Ok(Trigger::Pattern { bytes, within });
        }
        Err(format!(
            "unknown trigger {s:?}; expected now, cs, csN, int or pattern:HEX[@N]"
        ))
    }

    /// Whether a transaction record fires this trigger. INT edges are not
    /// visible in transaction records, so [`Trigger::IntEdge`] never
    /// matches here.
    pub fn matches(&self, record: &Record) -> bool {
        let Record::Transaction(t) = record else {
            return false;
        };
        match self {
            Trigger::Immediate => true,
            Trigger::CsFall(None) => t.cs != ChipSelect::NONE,
            Trigger::CsFall(Some(cs)) => t.cs == *cs,
            Trigger::Pattern { bytes, within } => {
                let head = &t.out[..t.out.len().min(*within)];
                !bytes.is_empty() && head.windows(bytes.len()).any(|w| w == bytes.as_slice())
            }
            Trigger::IntEdge => false,
        }
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Trigger::Immediate => f.write_str("now"),
            Trigger::CsFall(None) => f.write_str("cs"),
            Trigger::CsFall(Some(cs)) => write!(f, "cs{}", cs.0),
            Trigger::Pattern { bytes, within } => {
                f.write_str("pattern:")?;
                for b in bytes {
                    write!(f, "{b:02x}")?;
                }
                write!(f, "@{within}")
            }
            Trigger::IntEdge => f.write_str("int"),
        }
    }
}

/// Parse a plain decimal number: ASCII digits only, so `+2` or ` 2` are
/// rejected (Rust's integer parsing accepts a leading `+`).
fn parse_decimal<T: core::str::FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse a device (chip select) number written as plain decimal digits,
/// for example the `2` of `cs2`. Returns `None` for anything else,
/// including `+2`. Does not reject [`ChipSelect::NONE`]; callers do.
pub fn parse_device_number(s: &str) -> Option<u8> {
    parse_decimal(s)
}

fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let s: Vec<u8> = s.bytes().filter(|b| !matches!(b, b' ' | b'_')).collect();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.chunks(2)
        .map(|c| u8::from_str_radix(core::str::from_utf8(c).ok()?, 16).ok())
        .collect()
}

/// When a capture stops after it has triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLimits {
    /// Stop after this many transactions (at least 1).
    pub max_transactions: u64,
    /// Stop this long after the trigger, if set.
    pub max_duration: Option<Duration>,
}

/// Default for [`CaptureLimits::max_transactions`].
pub const DEFAULT_MAX_TRANSACTIONS: u64 = 1_000;

impl Default for CaptureLimits {
    fn default() -> Self {
        CaptureLimits {
            max_transactions: DEFAULT_MAX_TRANSACTIONS,
            max_duration: None,
        }
    }
}

/// Everything needed to arm a capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    /// Capture mode.
    pub mode: CaptureMode,
    /// What starts the capture.
    pub trigger: Trigger,
    /// How long to wait for the trigger, measured from arming. Required:
    /// a trigger that never fires ends the capture with
    /// [`CaptureEnd::TriggerTimeout`].
    pub trigger_timeout: Duration,
    /// When to stop after the trigger.
    pub limits: CaptureLimits,
    /// The physical step the operator should take, in the caller's words
    /// (for example "Power on the console with the SD Gecko in slot A").
    /// The caller knows the experiment; the device does not. `None` gives a
    /// generic instruction derived from the trigger.
    pub operator_prompt: Option<String>,
}

impl CaptureRequest {
    /// A protocol-mode request with default limits and no operator prompt.
    pub fn new(trigger: Trigger, trigger_timeout: Duration) -> Self {
        CaptureRequest {
            mode: CaptureMode::Protocol,
            trigger,
            trigger_timeout,
            limits: CaptureLimits::default(),
            operator_prompt: None,
        }
    }
}

/// Maximum characters of [`CaptureRequest::operator_prompt`]. Longer
/// prompts are rejected by [`validate_request`], not cut, so a human never
/// sees half an instruction.
pub const OPERATOR_PROMPT_MAX_CHARS: usize = 200;

/// Check an operator prompt: at most [`OPERATOR_PROMPT_MAX_CHARS`]
/// characters, not empty, and on one line (no control or invisible
/// formatting characters).
pub fn validate_operator_prompt(p: &str) -> Result<(), String> {
    if p.trim().is_empty() {
        return Err("operator prompt is empty".into());
    }
    if p.chars().count() > OPERATOR_PROMPT_MAX_CHARS {
        return Err(format!(
            "operator prompt is longer than {OPERATOR_PROMPT_MAX_CHARS} characters"
        ));
    }
    if text::bounded(p, OPERATOR_PROMPT_MAX_CHARS) != p {
        return Err(
            "operator prompt must be one line, without control or invisible characters".into(),
        );
    }
    Ok(())
}

/// What kind of physical step an [`OperatorAction`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorActionKind {
    /// Make the console produce the traffic the trigger waits for (power
    /// it on, start the software under test, ...).
    ProduceTraffic,
    /// Set up the bench for the loopback self-test and confirm it is safe:
    /// the self-test jumpers fitted, the board out of any console, and no
    /// DUT fitted (or the DUT held in reset). See [`self_test_action`].
    ConfirmBenchSetup,
    /// Nothing to do: the capture starts on its own (immediate trigger, or
    /// a simulated device).
    None,
}

impl OperatorActionKind {
    /// Stable snake_case name, for structured (MCP) output.
    pub fn as_str(self) -> &'static str {
        match self {
            OperatorActionKind::ProduceTraffic => "produce_traffic",
            OperatorActionKind::ConfirmBenchSetup => "confirm_bench_setup",
            OperatorActionKind::None => "none",
        }
    }
}

/// A physical step for the human operator (AGENTS.md, hard rule 6).
///
/// Returned by [`Device::arm`]. An agent shows it to the human exactly as
/// returned, then waits. The MCP `arm_capture` tool returns it verbatim as
/// `operator_action`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorAction {
    /// What kind of step this is.
    pub kind: OperatorActionKind,
    /// Whether a human must act before the capture can trigger. `false`
    /// for immediate triggers and simulated devices.
    pub required: bool,
    /// The instruction, one sentence.
    pub instruction: String,
    /// Extra facts the operator needs, one short sentence each.
    pub notes: Vec<String>,
    /// The step must happen within this time of arming, or the capture
    /// ends with [`CaptureEnd::TriggerTimeout`].
    pub deadline: Duration,
}

impl OperatorAction {
    /// The action for a request on a device. `simulated` marks devices that
    /// need no human.
    pub fn for_request(req: &CaptureRequest, simulated: bool) -> OperatorAction {
        let immediate = req.trigger == Trigger::Immediate;
        let instruction = match &req.operator_prompt {
            // validate_request rejects long or multi-line prompts; bound
            // here too, for callers that skip validation.
            Some(p) => text::bounded(p, OPERATOR_PROMPT_MAX_CHARS),
            None if immediate => "None: the capture starts as soon as it is armed.".into(),
            None => format!(
                "Make the console produce the EXI traffic that fires trigger {} \
                 (for example, power it on).",
                req.trigger
            ),
        };
        let mut notes = Vec::new();
        if !immediate {
            notes.push(crate::exi::UNVERIFIED_SLOT_A_NOTE.into());
        }
        if simulated {
            notes.push("Simulated device: no human action is needed.".into());
        }
        let required = !simulated && !immediate;
        OperatorAction {
            kind: if immediate && req.operator_prompt.is_none() {
                OperatorActionKind::None
            } else {
                OperatorActionKind::ProduceTraffic
            },
            required,
            instruction,
            notes,
            deadline: req.trigger_timeout,
        }
    }
}

/// The operator action before a loopback self-test (AGENTS.md, hard rules 1
/// and 6).
///
/// The self-test generator drives the same lines a console or a DUT
/// drives. The firmware refuses to start when it sees EXI clock activity,
/// but a console that is on and idle shows no clock, and a bare Pico 2
/// cannot sense SP1's supply or a DUT's. So a human confirms the setup
/// before every run.
///
/// `hold_dut_in_reset` says whether the analyzer will hold a fitted DUT in
/// reset. `confirmed` says whether the operator has already confirmed; the
/// action is then still shown, but no longer required. The deadline is
/// zero: nothing waits for the step, the self-test simply does not start
/// until it is confirmed.
pub fn self_test_action(hold_dut_in_reset: bool, confirmed: bool) -> OperatorAction {
    let dut = if hold_dut_in_reset {
        "any fitted DUT is one the analyzer can hold in reset"
    } else {
        "no DUT is fitted"
    };
    OperatorAction {
        kind: OperatorActionKind::ConfirmBenchSetup,
        required: !confirmed,
        instruction: format!(
            "Confirm the board is not in a console and {dut}, then fit the self-test jumpers."
        ),
        notes: vec![
            SELF_TEST_NEVER_NOTE.into(),
            "Jumper wiring: crates/sp1der-fw/README.md, \"Pins\" (bench loopback).".into(),
        ],
        deadline: Duration::ZERO,
    }
}

/// The safety note every self-test operator action carries.
pub const SELF_TEST_NEVER_NOTE: &str = "Never run the self-test with the board in a console \
     (on or off), and never with a DUT fitted unless the analyzer holds it in reset: the \
     generator drives the same lines.";

/// The result of arming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Armed {
    /// What the operator must do now.
    pub operator_action: OperatorAction,
}

/// Why a triggered capture stopped normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// [`CaptureLimits::max_transactions`] reached.
    MaxTransactions,
    /// [`CaptureLimits::max_duration`] elapsed.
    MaxDuration,
    /// The device has no more data (a simulated or replayed source ran
    /// out).
    EndOfSource,
}

/// How a capture ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The capture triggered and stopped normally. It may still contain
    /// overflow records; see [`Progress::overflows`].
    Complete(StopReason),
    /// The trigger did not fire within [`CaptureRequest::trigger_timeout`].
    /// Nothing was captured.
    TriggerTimeout,
    /// [`Device::abort`] was called.
    Aborted,
    /// The record stream broke off (device lost, corrupt data). Records
    /// received before the break are kept.
    Truncated {
        /// What went wrong, one line.
        detail: String,
    },
}

impl CaptureEnd {
    /// Whether the capture produced a complete, trustworthy stream.
    pub fn is_complete(&self) -> bool {
        matches!(self, CaptureEnd::Complete(_))
    }
}

impl fmt::Display for CaptureEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureEnd::Complete(StopReason::MaxTransactions) => {
                f.write_str("complete (transaction limit reached)")
            }
            CaptureEnd::Complete(StopReason::MaxDuration) => {
                f.write_str("complete (duration limit reached)")
            }
            CaptureEnd::Complete(StopReason::EndOfSource) => {
                f.write_str("complete (end of source data)")
            }
            CaptureEnd::TriggerTimeout => f.write_str("trigger timeout"),
            CaptureEnd::Aborted => f.write_str("aborted"),
            CaptureEnd::Truncated { detail } => {
                write!(f, "truncated: {}", text::bounded(detail, INFO_MAX_CHARS))
            }
        }
    }
}

/// Where a capture is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureState {
    /// Not armed.
    Idle,
    /// Armed; the trigger has not fired yet.
    WaitingForTrigger,
    /// Triggered; records are arriving.
    Capturing,
    /// Done. Records may still be waiting in [`Device::take_records`].
    Finished(CaptureEnd),
}

/// A snapshot of a capture, returned by every [`Device::wait`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// Where the capture is.
    pub state: CaptureState,
    /// Time since arming, on the device's clock (virtual time for the
    /// simulator).
    pub elapsed: Duration,
    /// Time from arming to the trigger, once it has fired.
    pub triggered_after: Option<Duration>,
    /// Transactions captured so far.
    pub transactions: u64,
    /// Overflow records so far.
    pub overflows: u64,
    /// Transactions reported lost by overflow records (those with a known
    /// count).
    pub lost_transactions: u64,
    /// Overflow records whose lost count is unknown.
    pub overflows_unknown_count: u64,
    /// Records captured but not yet taken with [`Device::take_records`].
    pub pending_records: u64,
}

impl Progress {
    /// Whether the capture has finished.
    pub fn is_finished(&self) -> bool {
        matches!(self.state, CaptureState::Finished(_))
    }

    /// One bounded status line, e.g.
    /// `capturing  elapsed=1.204ms  tx=12  overflows=0`.
    pub fn line(&self) -> String {
        let state = match &self.state {
            CaptureState::Idle => "idle".to_string(),
            CaptureState::WaitingForTrigger => "waiting for trigger".to_string(),
            CaptureState::Capturing => "capturing".to_string(),
            CaptureState::Finished(end) => format!("finished: {end}"),
        };
        let mut s = format!(
            "{state}  elapsed={}  tx={}",
            duration_text(self.elapsed),
            self.transactions
        );
        if let Some(t) = self.triggered_after {
            s.push_str(&format!("  triggered_after={}", duration_text(t)));
        }
        if self.overflows > 0 {
            s.push_str(&format!(
                "  OVERFLOW records={} lost={}",
                self.overflows, self.lost_transactions
            ));
            if self.overflows_unknown_count > 0 {
                s.push_str(&format!("+unknown({})", self.overflows_unknown_count));
            }
        }
        s
    }
}

/// Format a duration compactly: whole units as `30s`, `500ms` or `20us`,
/// anything else like `sp1der decode` formats times (`16.224ms`).
pub fn duration_text(d: Duration) -> String {
    let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
    match ns {
        0 => "0s".into(),
        n if n.is_multiple_of(1_000_000_000) => format!("{}s", n / 1_000_000_000),
        n if n.is_multiple_of(1_000_000) => format!("{}ms", n / 1_000_000),
        n if n.is_multiple_of(1_000) && n < 1_000_000 => format!("{}us", n / 1_000),
        n => text::rel_time(n).trim_start_matches('+').to_string(),
    }
}

/// Errors from a device call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceError {
    /// The request asks for something this device cannot do.
    Unsupported(String),
    /// The request is invalid (for example a zero timeout).
    InvalidRequest(String),
    /// A capture is already armed or running.
    Busy,
    /// The call needs an armed capture and there is none.
    NotArmed,
    /// The device is gone or stopped responding.
    Disconnected(String),
    /// The device did not confirm the call within its timeout.
    Timeout(String),
    /// The device refused the command, for example an argument it does not
    /// accept. The text says why.
    Rejected(String),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeviceError::Unsupported(s) => write!(f, "not supported: {s}"),
            DeviceError::InvalidRequest(s) => write!(f, "invalid request: {s}"),
            DeviceError::Busy => f.write_str("a capture is already armed"),
            DeviceError::NotArmed => f.write_str("no capture is armed"),
            DeviceError::Disconnected(s) => write!(f, "device disconnected: {s}"),
            DeviceError::Timeout(s) => write!(f, "timed out: {s}"),
            DeviceError::Rejected(s) => write!(f, "device rejected the command: {s}"),
        }
    }
}

impl std::error::Error for DeviceError {}

/// A capture backend: the simulator, or the USB board.
///
/// Calls never block past their timeout; calls without one
/// ([`Device::info`], [`Device::take_records`], [`Device::capture_header`])
/// never block at all, because they only read state the backend already
/// holds. Implementations must report overflow as [`Record::Overflow`]
/// records in the stream and count them in [`Progress`].
///
/// The trait is synchronous and meant for host-native backends (CLI, MCP
/// server). It cannot be implemented over WebUSB in a browser; see the
/// module docs, "Host-native only".
pub trait Device {
    /// Describe the device. Infallible and non-blocking: a USB backend
    /// fetches the info once when it opens the device and caches it, so a
    /// device that fails to answer fails at open, not here.
    fn info(&self) -> DeviceInfo;

    /// Arm a capture. Fails with [`DeviceError::Busy`] if one is armed or
    /// running; a finished capture is replaced (its untaken records are
    /// dropped).
    fn arm(&mut self, req: &CaptureRequest) -> Result<Armed, DeviceError>;

    /// Wait up to `timeout` for the capture to finish, then report where it
    /// is. Returns early when it finishes, and may return early at any time
    /// (callers loop until finished). Once finished, returns the same final
    /// state immediately. `wait(Duration::ZERO)` is a non-blocking poll.
    ///
    /// This is where a backend pumps its transport: it reads incoming
    /// records into the buffer that [`Device::take_records`] drains. A
    /// transport failure surfaces here: as a `DeviceError`, or as a capture
    /// that finishes with [`CaptureEnd::Truncated`].
    fn wait(&mut self, timeout: Duration) -> Result<Progress, DeviceError>;

    /// Take up to `max` captured records, oldest first. Records are kept
    /// until taken, also after the capture finishes.
    ///
    /// This only drains records already received: by [`Device::wait`], or
    /// by [`Device::arm`] and [`Device::abort`] while they wait for their
    /// replies. It never reads the transport, so it cannot fail or block.
    /// Call `wait` to receive more and to learn about stream errors.
    fn take_records(&mut self, max: usize) -> Vec<Record>;

    /// The header for the capture file, once the capture has triggered.
    /// Its start time is the trigger time, and record timestamps count from
    /// it.
    fn capture_header(&self) -> Option<Header>;

    /// Stop the capture, waiting at most `timeout` for the device to
    /// confirm. A running capture finishes with [`CaptureEnd::Aborted`];
    /// records captured so far stay available. A finished capture is left
    /// as it is.
    ///
    /// Returns [`DeviceError::Timeout`] if the device did not confirm in
    /// time. The capture may then still be running on the device, so the
    /// caller should report it (and may retry a bounded number of times)
    /// rather than assume it stopped.
    fn abort(&mut self, timeout: Duration) -> Result<Progress, DeviceError>;
}

/// Validate the parts of a request every device checks.
pub fn validate_request(req: &CaptureRequest) -> Result<(), DeviceError> {
    if req.trigger_timeout.is_zero() {
        return Err(DeviceError::InvalidRequest(
            "trigger timeout must be greater than zero".into(),
        ));
    }
    if req.limits.max_transactions == 0 {
        return Err(DeviceError::InvalidRequest(
            "max transactions must be at least 1".into(),
        ));
    }
    if req.limits.max_duration.is_some_and(|d| d.is_zero()) {
        return Err(DeviceError::InvalidRequest(
            "max duration must be greater than zero".into(),
        ));
    }
    if let Trigger::Pattern { bytes, within } = &req.trigger
        && (bytes.is_empty() || bytes.len() > *within)
    {
        return Err(DeviceError::InvalidRequest(
            "trigger pattern must be non-empty and fit its search window".into(),
        ));
    }
    if let Some(p) = &req.operator_prompt {
        validate_operator_prompt(p).map_err(DeviceError::InvalidRequest)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_parse_round_trips() {
        for s in ["now", "cs", "cs2", "int", "pattern:a000@4", "pattern:80@16"] {
            assert_eq!(Trigger::parse(s).unwrap().to_string(), s);
        }
        assert_eq!(
            Trigger::parse("pattern:A0 00").unwrap(),
            Trigger::Pattern {
                bytes: vec![0xA0, 0x00],
                within: DEFAULT_PATTERN_WITHIN
            }
        );
        for bad in [
            "cs255",
            "csx",
            "cs+2",
            "cs 2",
            "pattern:a0@+4",
            "pattern:",
            "pattern:a",
            "pattern:a0a0@1",
            "x",
        ] {
            assert!(Trigger::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn trigger_matching() {
        let r = Record::tx(0, 0, ChipSelect(2), &[1, 2, 0xA0, 0], &[]);
        assert!(Trigger::Immediate.matches(&r));
        assert!(Trigger::CsFall(None).matches(&r));
        assert!(Trigger::CsFall(Some(ChipSelect(2))).matches(&r));
        assert!(!Trigger::CsFall(Some(ChipSelect(1))).matches(&r));
        assert!(Trigger::parse("pattern:a000@4").unwrap().matches(&r));
        assert!(!Trigger::parse("pattern:a000@3").unwrap().matches(&r));
        let none = Record::tx(0, 0, ChipSelect::NONE, &[1], &[]);
        assert!(!Trigger::CsFall(None).matches(&none));
    }

    #[test]
    fn operator_prompts_are_validated() {
        let mut req = CaptureRequest::new(Trigger::CsFall(None), Duration::from_secs(30));
        req.operator_prompt = Some("Power on the console".into());
        assert_eq!(validate_request(&req), Ok(()));
        for bad in [
            String::new(),
            "x".repeat(OPERATOR_PROMPT_MAX_CHARS + 1),
            "line one\nline two".into(),
            "hidden\u{202e}text".into(),
        ] {
            req.operator_prompt = Some(bad.clone());
            assert!(
                matches!(validate_request(&req), Err(DeviceError::InvalidRequest(_))),
                "{bad:?}"
            );
        }
        // Unvalidated prompts are still bounded in the action.
        req.operator_prompt = Some("x".repeat(1_000));
        let a = OperatorAction::for_request(&req, false);
        assert!(a.instruction.chars().count() < OPERATOR_PROMPT_MAX_CHARS + 20);
    }

    #[test]
    fn self_test_action_says_never_in_a_console() {
        let a = self_test_action(false, false);
        assert_eq!(a.kind, OperatorActionKind::ConfirmBenchSetup);
        assert_eq!(a.kind.as_str(), "confirm_bench_setup");
        assert!(a.required);
        assert!(a.instruction.contains("not in a console"));
        assert!(a.instruction.contains("no DUT is fitted"));
        assert!(a.notes.iter().any(|n| n == SELF_TEST_NEVER_NOTE));
        let a = self_test_action(true, true);
        assert!(!a.required);
        assert!(a.instruction.contains("hold in reset"));
    }

    #[test]
    fn operator_action_uses_the_prompt() {
        let mut req = CaptureRequest::new(Trigger::CsFall(None), Duration::from_secs(30));
        req.operator_prompt = Some("Power on the console with the SD Gecko in slot A".into());
        let a = OperatorAction::for_request(&req, false);
        assert!(a.required);
        assert_eq!(a.kind, OperatorActionKind::ProduceTraffic);
        assert_eq!(
            a.instruction,
            "Power on the console with the SD Gecko in slot A"
        );
        assert_eq!(a.deadline, Duration::from_secs(30));
        let a = OperatorAction::for_request(&req, true);
        assert!(!a.required);
        let now = CaptureRequest::new(Trigger::Immediate, Duration::from_secs(1));
        assert_eq!(
            OperatorAction::for_request(&now, false).kind,
            OperatorActionKind::None
        );
    }
}
