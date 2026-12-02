//! Integration tests for `sp1der info` and `sp1der capture` against the
//! simulated device. No hardware involved.

use std::path::PathBuf;
use std::process::{Command, Output};

use sp1der_core::model::Record;
use sp1der_core::sp1cap::Capture;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
}

fn sp1der(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sp1der"))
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
    assert!(lines[0].starts_with("# sp1cap 1.0  source=sp1der-sim synthetic traffic seed=1"));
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
    assert!(run.status.success(), "{}", stderr(&run));
    assert!(stdout(&run).contains("OVERFLOW: 1 overflow records, 3 transactions lost"));
    assert!(stderr(&run).contains("warning: OVERFLOW"));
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
    assert!(run.status.success(), "{}", stderr(&run));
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
fn replay_with_trigger_starts_at_the_trigger() {
    let out = TempOut::new("replay-trigger");
    let src = fixture("synthetic-basic.sp1cap");
    let run = capture(
        &out,
        &["--sim-replay", src.to_str().unwrap(), "--trigger", "cs1"],
    );
    assert!(run.status.success(), "{}", stderr(&run));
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

    let run = sp1der(&["info"]);
    assert_eq!(run.status.code(), Some(1));
    assert!(stderr(&run).contains("USB devices are not supported yet"));

    let out = TempOut::new("usage");
    for bad in [
        &["--sim", "--sim-replay", "x"][..],
        &["--sim-seed", "3"],
        &["--sim", "--trigger", "bogus"],
        &["--sim", "--timeout", "0s"],
        &["--sim", "--max-tx", "0"],
        &["--sim", "--trigger", "int"],
    ] {
        let run = capture(&out, bad);
        let want = if bad.contains(&"int") { 1 } else { 2 };
        assert_eq!(run.status.code(), Some(want), "{bad:?}: {}", stderr(&run));
    }
}
