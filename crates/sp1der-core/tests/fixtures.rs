//! Checks that the committed sample captures in `fixtures/` match what the
//! synthetic generator produces.
//!
//! To regenerate them after an intentional change to the generator or the
//! format, run:
//!
//! ```sh
//! SP1DER_BLESS=1 cargo test -p sp1der-core --test fixtures
//! ```

use std::path::PathBuf;

use sp1der_core::sp1cap::{Capture, CaptureError, CaptureReader};
use sp1der_core::synth;

/// How many bytes `synthetic-truncated.sp1cap` drops from the end of
/// `synthetic-basic.sp1cap`: enough to cut the last record in half.
const TRUNCATE_BYTES: usize = 7;

/// Record count of `synthetic-basic.sp1cap`, as documented in
/// `docs/sp1cap-format.md`.
const SYNTHETIC_BASIC_RECORDS: usize = 60;

/// Record count of `synthetic-edges.sp1cap`, as documented in
/// `docs/sp1cap-format.md`.
const SYNTHETIC_EDGES_RECORDS: usize = 174;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

fn bless() -> bool {
    std::env::var_os("SP1DER_BLESS").is_some_and(|v| v == "1")
}

fn check(name: &str, expected: &[u8]) {
    let path = fixtures_dir().join(name);
    if bless() {
        std::fs::create_dir_all(fixtures_dir()).unwrap();
        std::fs::write(&path, expected).unwrap();
        return;
    }
    let actual = std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with SP1DER_BLESS=1 to create it",
            path.display()
        )
    });
    assert!(
        actual == expected,
        "{} is out of date; run with SP1DER_BLESS=1 to regenerate it",
        path.display()
    );
}

fn basic_bytes() -> Vec<u8> {
    synth::generate(synth::FIXTURE_SEED).to_bytes().unwrap()
}

#[test]
fn synthetic_basic_is_up_to_date() {
    let bytes = basic_bytes();
    check("synthetic-basic.sp1cap", &bytes);
    // And it parses back to the generator's output.
    let cap = Capture::from_bytes(&bytes).unwrap();
    let generated = synth::generate(synth::FIXTURE_SEED);
    assert_eq!(cap.records, generated.records);
    assert_eq!(cap.records.len(), SYNTHETIC_BASIC_RECORDS);
    assert_eq!(cap.to_bytes().unwrap(), bytes);
}

#[test]
fn synthetic_edges_is_up_to_date() {
    let generated = synth::generate_with_edges(synth::FIXTURE_SEED);
    let bytes = generated.to_bytes().unwrap();
    check("synthetic-edges.sp1cap", &bytes);
    let cap = Capture::from_bytes(&bytes).unwrap();
    assert_eq!(cap.records, generated.records);
    assert_eq!(cap.records.len(), SYNTHETIC_EDGES_RECORDS);
}

#[test]
fn synthetic_truncated_is_up_to_date() {
    let bytes = basic_bytes();
    let cut = &bytes[..bytes.len() - TRUNCATE_BYTES];
    check("synthetic-truncated.sp1cap", cut);
    let items: Vec<_> = CaptureReader::new(cut).unwrap().collect();
    let total = synth::generate(synth::FIXTURE_SEED).records.len();
    assert_eq!(items.len(), total);
    assert!(items[..total - 1].iter().all(Result::is_ok));
    assert!(matches!(
        items[total - 1],
        Err(CaptureError::Truncated { .. })
    ));
}
