//! Integration tests for `sp1der info` and `sp1der capture` against the
//! simulated device. No hardware involved.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use sp1der_core::model::Record;
use sp1der_core::sp1cap::Capture;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
}

fn sp1der(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sp1der"))
        // Never open an analyzer that happens to be attached.
        .env("SP1DER_NO_USB", "1")
        .args(args)
        .output()
        .expect("run sp1der")
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

/// A fresh output path, removed when dropped.
struct TempOut(PathBuf);

impl TempOut {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "sp1der-capture-{name}-{}.sp1cap",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        TempOut(p)
    }

    fn s(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn read(&self) -> Capture {
        Capture::from_bytes(&std::fs::read(&self.0).unwrap()).unwrap()
    }
}

impl Drop for TempOut {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn capture(out: &TempOut, extra: &[&str]) -> Output {
    let mut args = vec!["capture", "-o", out.s()];
    args.extend_from_slice(extra);
    sp1der(&args)
}

#[test]
fn capture_sim_then_decode_end_to_end() {
    let out = TempOut::new("e2e");
    let run = capture(
        &out,
        &[
            "--sim",
            "--max-tx",
            "50",
            "--trigger",
            "cs2",
            "--operator",
            "Power on the console with the SD Gecko in slot A",
        ],
    );
    assert!(run.status.success(), "{}", stderr(&run));
    let text = stdout(&run);
    assert!(text.contains("operator action: kind=produce_traffic required=no deadline=30s"));
    assert!(text.contains("\n  Power on the console with the SD Gecko in slot A\n"));
    assert!(text.contains("result: complete (transaction limit reached)"));
    assert!(text.contains("captured: 50 transactions, 50 records"));
    assert!(text.contains("#0000  +0ns  cs2  16.0MHz"), "{text}");

    let dec = sp1der(&["decode", out.s(), "--no-collapse", "--limit", "1000"]);
    assert!(dec.status.success(), "{}", stderr(&dec));
    let text = stdout(&dec);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("# sp1cap 1.1  source=sp1der-sim synthetic traffic seed=1"));
    assert_eq!(lines.len(), 51);
    assert!(lines[1].starts_with("#0000  +0ns  cs2  "));
}

#[test]
fn capture_is_deterministic() {
    let a = TempOut::new("det-a");
    let b = TempOut::new("det-b");
    for o in [&a, &b] {
        let run = capture(o, &["--sim", "--sim-seed", "9", "--max-tx", "200"]);
        assert!(run.status.success(), "{}", stderr(&run));
    }
    assert_eq!(std::fs::read(&a.0).unwrap(), std::fs::read(&b.0).unwrap());
}

#[test]
fn trigger_timeout_is_reported_and_writes_nothing() {
    let out = TempOut::new("timeout");
    let run = capture(&out, &["--sim", "--sim-no-trigger", "--timeout", "2m"]);
    assert_eq!(run.status.code(), Some(3), "{}", stderr(&run));
    let text = stdout(&run);
    assert!(text.contains("progress: waiting for trigger"));
    assert!(text.contains("result: trigger timeout"));
    assert!(text.contains("wrote: nothing"));
    // Periodic progress is bounded: at most about 8 lines per timeout.
    assert!(text.lines().count() < 20, "{text}");
    assert!(stderr(&run).contains("error: trigger cs did not fire within 120s"));
    assert!(!out.0.exists());

    // An operator who takes longer than the timeout also times out.
    let run = capture(&out, &["--sim", "--sim-delay", "5s", "--timeout", "3s"]);
    assert_eq!(run.status.code(), Some(3));
    assert!(!out.0.exists());
}

#[test]
fn overflow_is_reported_and_kept_in_the_file() {
    let out = TempOut::new("overflow");
    let run = capture(
        &out,
        &[
            "--sim",
            "--max-tx",
            "40",
            "--sim-overflow-at",
            "10",
            "--sim-overflow-lost",
            "3",
        ],
    );
    assert_eq!(run.status.code(), Some(5), "{}", stderr(&run));
    assert!(stdout(&run).contains("OVERFLOW: 1 overflow records, 3 transactions lost"));
    assert!(stderr(&run).contains("error: OVERFLOW"));
    let cap = out.read();
    assert_eq!(cap.records.len(), 41);
    assert!(matches!(&cap.records[10], Record::Overflow(o) if o.lost == 3));

    let dec = sp1der(&["decode", out.s(), "--offset", "10", "--limit", "1"]);
    assert!(stdout(&dec).contains("OVERFLOW  3 transactions lost"));
}

#[test]
fn truncated_stream_keeps_what_arrived() {
    let out = TempOut::new("trunc");
    let run = capture(&out, &["--sim", "--sim-truncate-at", "20"]);
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
    assert!(stdout(&run).contains("result: truncated: simulated stream break after 20 records"));
    assert!(stderr(&run).contains("capture stream broke off"));
    assert_eq!(out.read().records.len(), 20);
    let dec = sp1der(&["decode", out.s()]);
    assert!(dec.status.success());

    // Replaying a truncated file ends the same way.
    let src = fixture("synthetic-truncated.sp1cap");
    let run = capture(
        &out,
        &["--sim-replay", src.to_str().unwrap(), "--trigger", "now"],
    );
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
    assert!(stderr(&run).contains("truncated record body"));
    assert_eq!(out.read().records.len(), 59);
}

#[test]
fn replay_is_faithful() {
    let out = TempOut::new("replay");
    let src = fixture("synthetic-basic.sp1cap");
    let run = capture(
        &out,
        &[
            "--sim-replay",
            src.to_str().unwrap(),
            "--trigger",
            "now",
            "--max-tx",
            "100000",
        ],
    );
    // The fixture holds an overflow record, so a faithful replay exits 5.
    assert_eq!(run.status.code(), Some(5), "{}", stderr(&run));
    assert!(stdout(&run).contains("result: complete (end of source data)"));
    let original = Capture::from_bytes(&std::fs::read(&src).unwrap()).unwrap();
    let replayed = out.read();
    assert_eq!(replayed.records, original.records);
    assert_eq!(
        replayed.header.start_time_unix_ns,
        original.header.start_time_unix_ns
    );
    assert_eq!(replayed.header.pin_map, original.header.pin_map);

    // Decoded lines match the golden output, apart from the header line.
    let dec = stdout(&sp1der(&["decode", out.s()]));
    let golden = std::fs::read_to_string(fixture("synthetic-basic.decode.txt")).unwrap();
    assert_eq!(
        dec.lines().skip(1).collect::<Vec<_>>(),
        golden.lines().skip(1).collect::<Vec<_>>()
    );
}

#[test]
fn replay_keeps_edge_records_and_the_preview_hides_them() {
    let out = TempOut::new("replay-edges");
    let src = fixture("synthetic-edges.sp1cap");
    let run = capture(
        &out,
        &[
            "--sim-replay",
            src.to_str().unwrap(),
            "--trigger",
            "now",
            "--preview",
            "10",
        ],
    );
    assert_eq!(run.status.code(), Some(5), "{}", stderr(&run));
    let original = Capture::from_bytes(&std::fs::read(&src).unwrap()).unwrap();
    assert_eq!(out.read().records, original.records);
    // The preview shows transactions only, and says edges were hidden.
    let text = stdout(&run);
    let preview: Vec<&str> = text
        .lines()
        .skip_while(|l| !l.starts_with("preview "))
        .skip(1)
        .collect();
    assert!(!text.contains(" edge CS "), "{text}");
    assert!(preview[..10].iter().all(|l| l.starts_with('#')), "{text}");
    assert!(
        preview[10].starts_with("-- ")
            && preview[10].ends_with(" edge records hidden; sp1der decode --edges shows them"),
        "{text}"
    );
    assert!(preview[11].starts_with("-- more: sp1der decode "), "{text}");
}

#[test]
fn replay_with_trigger_starts_at_the_trigger() {
    let out = TempOut::new("replay-trigger");
    let src = fixture("synthetic-basic.sp1cap");
    let run = capture(
        &out,
        &["--sim-replay", src.to_str().unwrap(), "--trigger", "cs1"],
    );
    // The fixture's overflow record is replayed too, so the run exits 5.
    assert_eq!(run.status.code(), Some(5), "{}", stderr(&run));
    let cap = out.read();
    match &cap.records[0] {
        Record::Transaction(t) => {
            assert_eq!(t.cs.0, 1);
            assert_eq!(t.timestamp_ns, 0);
        }
        other => panic!("{other:?}"),
    }
    // Records before the trigger (indexes 0-45 of the source) are gone.
    assert_eq!(cap.records.len(), 60 - 46);
}

#[test]
fn output_is_bounded_for_large_captures() {
    let out = TempOut::new("bounded");
    let run = capture(&out, &["--sim", "--sim-tx", "20000", "--max-tx", "20000"]);
    assert!(run.status.success(), "{}", stderr(&run));
    assert!(stdout(&run).lines().count() < 30, "{}", stdout(&run));
    assert_eq!(out.read().records.len(), 20_000);
}

#[test]
fn info_and_device_selection() {
    let run = sp1der(&[
        "info",
        "--sim",
        "--sim-clock",
        "8MHz",
        "--sim-devices",
        "1,none",
    ]);
    assert!(run.status.success(), "{}", stderr(&run));
    let text = stdout(&run);
    assert!(text.contains("device: SP1der simulator"));
    assert!(text.contains("transport: simulated"));
    assert!(text.contains("nominal clock: 8.0MHz"));
    assert!(text.contains("detail: synthetic traffic seed=1 tx=2000 cs1,cs- 8.0MHz"));

    let src = fixture("synthetic-basic.sp1cap");
    let run = sp1der(&["info", "--sim-replay", src.to_str().unwrap()]);
    assert!(stdout(&run).contains("detail: replay of \"synthetic seed=1\", 60 records"));

    // Without --sim, the USB analyzer is used. The tests turn USB off
    // (SP1DER_NO_USB), so an attached analyzer is never opened.
    let run = sp1der(&["info"]);
    assert_eq!(run.status.code(), Some(1));
    let err = stderr(&run);
    assert!(err.contains("USB access is turned off"), "{err}");
    assert!(err.contains("--sim"), "{err}");
    let run = sp1der(&["info", "--sim", "--device", "X"]);
    assert_eq!(run.status.code(), Some(2));

    let out = TempOut::new("usage");
    for bad in [
        &["--sim", "--sim-replay", "x"][..],
        &["--sim-seed", "3"],
        &["--sim", "--trigger", "bogus"],
        &["--sim", "--timeout", "0s"],
        &["--sim", "--max-tx", "0"],
        &["--sim", "--trigger", "int"],
        &["--sim", "--trigger", "cs+2"],
        &["--sim", "--sim-devices", "+2"],
        &["--sim", "--sim-clock", "0.0001Hz"],
        &["--sim", "--sim-tx", "10000001"],
        &[
            "--sim",
            "--sim-overflow-at",
            "1",
            "--sim-overflow-lost",
            "18446744073709551615",
        ],
        &["--sim", "--operator", "two\nlines"],
        &["--sim", "--operator", &"x".repeat(201)],
    ] {
        let run = capture(&out, bad);
        let want = if bad.contains(&"int") { 1 } else { 2 };
        assert_eq!(run.status.code(), Some(want), "{bad:?}: {}", stderr(&run));
    }
}

#[test]
fn progress_is_bounded_for_day_long_captures() {
    let out = TempOut::new("day");
    // Waiting for a trigger that never fires, for a full day.
    let run = capture(
        &out,
        &[
            "--sim",
            "--sim-no-trigger",
            "--timeout",
            "24h",
            "--preview",
            "0",
        ],
    );
    assert_eq!(run.status.code(), Some(3), "{}", stderr(&run));
    assert!(stdout(&run).lines().count() < 30, "{}", stdout(&run));

    // Capturing for a full day: one transaction a second.
    let run = capture(
        &out,
        &[
            "--sim",
            "--sim-tx",
            "100000",
            "--sim-gap",
            "1s-1s",
            "--max-tx",
            "100000",
            "--max-duration",
            "24h",
            "--preview",
            "0",
        ],
    );
    assert!(run.status.success(), "{}", stderr(&run));
    let text = stdout(&run);
    assert!(
        text.contains("result: complete (duration limit reached)"),
        "{text}"
    );
    let progress = text.lines().filter(|l| l.starts_with("progress:")).count();
    assert!(progress <= 19, "{text}");
}

#[test]
fn stale_output_is_removed_when_nothing_is_captured() {
    let out = TempOut::new("stale");
    std::fs::write(&out.0, b"old capture").unwrap();
    let run = capture(&out, &["--sim", "--sim-no-trigger", "--timeout", "1s"]);
    assert_eq!(run.status.code(), Some(3), "{}", stderr(&run));
    assert!(stdout(&run).contains("wrote: nothing (the capture never triggered); removed the old"));
    assert!(!out.0.exists());

    // A failed arm leaves the file alone.
    std::fs::write(&out.0, b"old capture").unwrap();
    let run = capture(&out, &["--sim", "--trigger", "int"]);
    assert_eq!(run.status.code(), Some(1));
    assert!(out.0.exists());
}

#[test]
fn truncate_at_zero_keeps_no_records() {
    let out = TempOut::new("trunc0");
    let run = capture(&out, &["--sim", "--sim-truncate-at", "0"]);
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
    assert!(out.read().records.is_empty());
}

#[test]
fn closed_stdout_fails_and_keeps_no_file() {
    let out = TempOut::new("epipe");
    // Close the read end before the child starts, so its first write fails.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let run = Command::new(env!("CARGO_BIN_EXE_sp1der"))
        .args(["capture", "-o", out.s(), "--sim", "--max-tx", "100"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("run sp1der");
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    assert!(stderr(&run).contains("broken pipe"), "{}", stderr(&run));
    assert!(!out.0.exists());
}

#[test]
fn output_must_not_be_the_replay_input_or_a_directory() {
    let out = TempOut::new("same-file");
    std::fs::copy(fixture("synthetic-basic.sp1cap"), &out.0).unwrap();
    let before = std::fs::read(&out.0).unwrap();
    let run = sp1der(&[
        "capture",
        "--sim-replay",
        out.s(),
        "-o",
        out.s(),
        "--trigger",
        "cs9",
        "--timeout",
        "1s",
    ]);
    assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
    assert!(stderr(&run).contains("is the --sim-replay input"));
    assert_eq!(std::fs::read(&out.0).unwrap(), before);

    let dir = std::env::temp_dir();
    let run = sp1der(&["capture", "--sim", "-o", dir.to_str().unwrap()]);
    assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
    assert!(stderr(&run).contains("is a directory"));
}

#[test]
fn selftest_needs_the_operator_confirmation_first() {
    // Without --confirm-safe nothing is sent to any device: the command
    // prints the operator action and stops (hard rule 1).
    for dut in ["none", "reset"] {
        let run = sp1der(&["selftest", "--dut", dut]);
        assert_eq!(run.status.code(), Some(5), "{}", stderr(&run));
        let text = stdout(&run);
        assert!(
            text.starts_with("operator action: kind=confirm_bench_setup required=yes"),
            "{text}"
        );
        assert!(text.contains("not in a console"), "{text}");
        assert!(text.contains("Never run the self-test with the board in a console"));
        assert!(stderr(&run).contains("--confirm-safe"));
        assert!(text.lines().count() <= 4, "{text}");
    }
    for bad in [
        &["selftest", "--clock", "0Hz"][..],
        &["selftest", "--transactions", "0"],
        &["selftest", "--dut", "maybe"],
        &["selftest", "--sim"],
    ] {
        assert_eq!(sp1der(bad).status.code(), Some(2), "{bad:?}");
    }
}
