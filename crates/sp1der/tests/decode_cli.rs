//! Integration tests for `sp1der decode`, run against the committed sample
//! captures in `fixtures/`.
//!
//! The golden outputs `fixtures/*.decode*.txt` are regenerated after an
//! intentional output change with:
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

/// Check `sp1der decode FILE ARGS` against a golden output file.
fn check_golden(file: &str, args: &[&str], golden: &str) {
    let out = decode(file, args);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stderr(&out).is_empty());
    let golden = fixture(golden);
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
fn golden_output_for_synthetic_basic() {
    check_golden("synthetic-basic.sp1cap", &[], "synthetic-basic.decode.txt");
}

#[test]
fn golden_output_for_synthetic_edges() {
    check_golden("synthetic-edges.sp1cap", &[], "synthetic-edges.decode.txt");
    check_golden(
        "synthetic-edges.sp1cap",
        &["--edges"],
        "synthetic-edges.decode-edges.txt",
    );
}

/// Decoded lines without the header line, the `#NNNN` record index and any
/// footer line, for comparing captures whose record indexes differ.
fn body_without_index(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter(|l| !l.starts_with("-- "))
        .map(|l| {
            let (index, rest) = l.split_once("  ").unwrap();
            assert!(index.starts_with('#'), "{l}");
            rest.to_string()
        })
        .collect()
}

#[test]
fn edge_records_do_not_change_transaction_lines() {
    // Hidden edges leave the same transactions, collapsed the same way.
    for args in [&[][..], &["--cs", "2"], &["--cs", "1"], &["--no-collapse"]] {
        let mut args = args.to_vec();
        args.extend_from_slice(&["--limit", "1000"]);
        let plain = stdout(&decode("synthetic-basic.sp1cap", &args));
        let edges = stdout(&decode("synthetic-edges.sp1cap", &args));
        assert_eq!(
            body_without_index(&edges),
            body_without_index(&plain),
            "{args:?}"
        );
        assert!(!edges.contains("  edge "), "{args:?}");
    }
}

#[test]
fn hidden_edges_are_counted_in_the_footer() {
    let text = stdout(&decode("synthetic-edges.sp1cap", &[]));
    // 56 transactions with a chip select, two CS edges each, and one INT
    // pulse.
    assert_eq!(
        text.lines().last(),
        Some("-- 114 edge records hidden; --edges shows them")
    );
    // Only edges up to where the limit stopped output are counted, before
    // the continuation line.
    let text = stdout(&decode("synthetic-edges.sp1cap", &["--limit", "5"]));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[6..],
        [
            "-- 5 edge records hidden; --edges shows them",
            "-- limit of 5 lines reached; continue with --offset 10",
        ]
    );
    // The filter decides first: edges of other devices are not counted.
    let text = stdout(&decode("synthetic-edges.sp1cap", &["--cs", "1"]));
    assert_eq!(
        text.lines().last(),
        Some("-- 10 edge records hidden; --edges shows them")
    );
    // Nothing hidden, no footer.
    let text = stdout(&decode("synthetic-edges.sp1cap", &["--edges"]));
    assert!(!text.contains("hidden"));
}

#[test]
fn edges_follow_the_cs_filter() {
    let text = stdout(&decode("synthetic-edges.sp1cap", &["--edges", "--cs", "1"]));
    let body: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(
        body[..8],
        [
            "#0132  +608.062us  edge CS falling",
            "#0133  +608.062us  cs1  4.0MHz  out 20 00 | in -- --",
            "#0134  +612.062us  edge CS rising",
            "#0135  +618.178us  edge CS falling",
            "#0136  +618.178us  cs1  4.0MHz  out 20 00 | in -- --",
            "#0137  +622.178us  edge CS rising",
            // INT edges belong to no chip select, so the filter keeps them.
            "#0138  +622.678us  edge INT falling",
            "#0139  +623.678us  edge INT rising",
        ]
    );
    // Every CS edge shown is next to a cs1 transaction.
    for (i, l) in body.iter().enumerate() {
        if l.contains("edge CS falling") {
            assert!(body[i + 1].contains("  cs1  "), "{l}");
        } else if l.contains("edge CS rising") {
            assert!(body[i - 1].contains("  cs1  "), "{l}");
        }
    }
    let text = stdout(&decode(
        "synthetic-edges.sp1cap",
        &["--edges", "--cs", "none"],
    ));
    assert!(!text.contains("edge CS"), "{text}");
}

#[test]
fn edges_with_no_collapse_print_in_file_order() {
    let text = stdout(&decode(
        "synthetic-edges.sp1cap",
        &["--edges", "--no-collapse", "--limit", "1000"],
    ));
    let indexes: Vec<u64> = text
        .lines()
        .skip(1)
        .map(|l| l[1..5].parse().unwrap())
        .collect();
    assert_eq!(indexes, (0..174).collect::<Vec<_>>());
}

#[test]
fn edges_page_like_other_records() {
    let full = stdout(&decode(
        "synthetic-edges.sp1cap",
        &["--edges", "--limit", "1000"],
    ));
    let full: Vec<&str> = full.lines().skip(1).collect();
    // Page through 7 lines at a time and join the pages back up.
    let mut paged = Vec::new();
    let mut offset = 0u64;
    loop {
        let off = offset.to_string();
        let text = stdout(&decode(
            "synthetic-edges.sp1cap",
            &["--edges", "--limit", "7", "--offset", &off],
        ));
        let mut next = None;
        for l in text.lines().skip(1) {
            if let Some(n) = l.strip_prefix("-- limit of 7 lines reached; continue with --offset ")
            {
                next = Some(n.parse().unwrap());
            } else {
                paged.push(l.to_string());
            }
        }
        match next {
            Some(n) => offset = n,
            None => break,
        }
    }
    // Resuming inside a run prints its first record in full, so compare
    // only record indexes: every line of the full output is on some page.
    let index = |l: &str| l[1..5].to_string();
    let paged: std::collections::BTreeSet<String> = paged.iter().map(|l| index(l)).collect();
    for l in &full {
        assert!(paged.contains(&index(l)), "{l} missing from the pages");
    }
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
        &["--edges", "yes"],
        &["--limit", "0"],
        &["--bytes", "0"],
    ] {
        let out = decode("synthetic-basic.sp1cap", bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
    }
}
