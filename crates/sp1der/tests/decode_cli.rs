//! Integration tests for `sp1der decode`, run against the committed sample
//! captures in `fixtures/`.
//!
//! The golden output `fixtures/synthetic-basic.decode.txt` is regenerated
//! after an intentional output change with:
//!
//! ```sh
//! SP1DER_BLESS=1 cargo test -p sp1der --test decode_cli
//! ```

use std::path::PathBuf;
use std::process::{Command, Output};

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

fn decode(file: &str, extra: &[&str]) -> Output {
    let path = fixture(file);
    let mut args = vec!["decode", path.to_str().unwrap()];
    args.extend_from_slice(extra);
    sp1der(&args)
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

#[test]
fn golden_output_for_synthetic_basic() {
    let out = decode("synthetic-basic.sp1cap", &[]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stderr(&out).is_empty());
    let golden = fixture("synthetic-basic.decode.txt");
    if std::env::var_os("SP1DER_BLESS").is_some_and(|v| v == "1") {
        std::fs::write(&golden, &out.stdout).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&golden).unwrap();
    assert_eq!(
        stdout(&out),
        expected,
        "decode output changed; run with SP1DER_BLESS=1 if intended"
    );
}

#[test]
fn limit_prints_continue_footer_and_offset_resumes() {
    let out = decode("synthetic-basic.sp1cap", &["--limit", "5"]);
    assert!(out.status.success());
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    // Header, 5 lines, footer.
    assert_eq!(lines.len(), 7);
    assert_eq!(
        lines[6],
        "-- limit of 5 lines reached; continue with --offset 5"
    );

    let out = decode("synthetic-basic.sp1cap", &["--limit", "2", "--offset", "5"]);
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    // Resuming inside a run: the first record prints in full, the rest of
    // the run collapses against it.
    assert!(lines[1].starts_with("#0005  ") && lines[1].contains("out 80 00 00 00"));
    assert!(lines[2].starts_with("#0006  ") && lines[2].contains("x39 identical"));
    assert_eq!(
        lines[3],
        "-- limit of 2 lines reached; continue with --offset 45"
    );
}

#[test]
fn cs_filter_and_no_collapse() {
    let out = decode("synthetic-basic.sp1cap", &["--cs", "1"]);
    let text = stdout(&out);
    let body: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(
        body,
        vec![
            "#0046  +608.062us  cs1  4.0MHz  out 20 00 | in -- --",
            "#0047  +618.178us  cs1  4.0MHz  out 20 00 | in -- --",
            "#0049  +659.565us  OVERFLOW  5 transactions lost",
            "#0053  +985.916us  cs1  2.0MHz  out 91 f5 dd 1c | in e8 56 d6 b1",
            "#0055  +1.029ms  cs1  2.0MHz  out 23 0d 5a fa | in 46 80 85 68",
        ]
    );

    let out = decode("synthetic-basic.sp1cap", &["--cs", "none"]);
    let text = stdout(&out);
    assert!(
        text.lines()
            .skip(1)
            .filter(|l| l.contains("  cs-  "))
            .count()
            == 3
    );

    let collapsed = stdout(&decode("synthetic-basic.sp1cap", &["--limit", "1000"]));
    let full = stdout(&decode(
        "synthetic-basic.sp1cap",
        &["--limit", "1000", "--no-collapse"],
    ));
    assert!(!full.contains("identical"));
    assert!(full.lines().count() > collapsed.lines().count() + 30);
}

#[test]
fn bytes_option_limits_columns() {
    let out = decode(
        "synthetic-basic.sp1cap",
        &["--offset", "50", "--limit", "1", "--bytes", "2"],
    );
    let text = stdout(&out);
    assert!(
        text.lines()
            .nth(1)
            .unwrap()
            .ends_with("out a0 00 +2 | in a0 00 +510  [truncated]"),
        "{text}"
    );
}

#[test]
fn truncated_capture_prints_what_it_can_then_fails() {
    let out = decode("synthetic-truncated.sp1cap", &[]);
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    assert!(text.lines().count() > 10);
    assert!(
        stderr(&out).contains("truncated record body at byte"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn read_error_after_limit_still_prints_continuation() {
    // Records 57-59 are identical; the truncated fixture cuts #59 short.
    let out = decode(
        "synthetic-truncated.sp1cap",
        &["--offset", "57", "--limit", "1"],
    );
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[1].starts_with("#0057  "));
    assert_eq!(
        lines[2],
        "-- limit of 1 lines reached; continue with --offset 58"
    );
    assert!(stderr(&out).contains("truncated record body"));
}

#[test]
fn offset_past_end_says_so() {
    let out = decode("synthetic-basic.sp1cap", &["--offset", "60"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert_eq!(
        text.lines().nth(1),
        Some("-- offset 60 is past the last record (60 records)")
    );
}

#[test]
fn oversized_header_prints_a_bounded_line() {
    use sp1der_core::model::{PinAssignment, Signal};
    use sp1der_core::sp1cap::{Capture, Header};

    // Fill most of the 64 KiB header limit with a long string and a long
    // pin map.
    let header = Header {
        source: Some("s".repeat(32_000)),
        pin_map: Some(
            (0..16_000)
                .map(|i| PinAssignment {
                    signal: Signal((i % 8) as u8),
                    gpio: (i % 30) as u8,
                })
                .collect(),
        ),
        ..Header::default()
    };
    let cap = Capture {
        header,
        records: vec![],
    };
    let path = std::env::temp_dir().join(format!(
        "sp1der-oversized-header-{}.sp1cap",
        std::process::id()
    ));
    std::fs::write(&path, cap.to_bytes().unwrap()).unwrap();
    let out = sp1der(&["decode", path.to_str().unwrap()]);
    let _ = std::fs::remove_file(&path);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    let first = text.lines().next().unwrap();
    assert!(first.len() < 400, "{} bytes", first.len());
    assert!(first.contains("...(+31936 bytes)"));
    assert!(first.contains(",+15984 more"));
}

#[test]
fn bad_inputs_fail_cleanly() {
    let out = decode("does-not-exist.sp1cap", &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("error: "));

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let out = sp1der(&["decode", manifest.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("bad magic"));
    assert!(out.stdout.is_empty());

    for bad in [
        &["--cs", "255"][..],
        &["--cs", "x"],
        &["--limit", "0"],
        &["--bytes", "0"],
    ] {
        let out = decode("synthetic-basic.sp1cap", bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
    }
}
