//! Small text formatting helpers shared by the decoder and header summary.

use std::fmt::Write as _;

/// Format a time offset in nanoseconds as `+850ns`, `+412.345us`,
/// `+1.204ms` or `+12.345678s`. Digits are truncated, not rounded.
pub(crate) fn rel_time(ns: u64) -> String {
    if ns < 1_000 {
        format!("+{ns}ns")
    } else if ns < 1_000_000 {
        format!("+{}.{:03}us", ns / 1_000, ns % 1_000)
    } else if ns < 1_000_000_000 {
        format!("+{}.{:03}ms", ns / 1_000_000, (ns / 1_000) % 1_000)
    } else {
        format!("+{}.{:06}s", ns / 1_000_000_000, (ns / 1_000) % 1_000_000)
    }
}

/// Format a frequency as `27.0MHz` or `500.0kHz`, rounded to one decimal.
/// Zero means unknown and prints as `?MHz`.
pub(crate) fn hz(hz: u32) -> String {
    let hz = u64::from(hz);
    if hz == 0 {
        "?MHz".to_string()
    } else if hz >= 999_950 {
        // Pick the unit after rounding, so 999,950 Hz is 1.0MHz, not
        // 1000.0kHz.
        let tenths = (hz + 50_000) / 100_000;
        format!("{}.{}MHz", tenths / 10, tenths % 10)
    } else {
        let tenths = (hz + 50) / 100;
        format!("{}.{}kHz", tenths / 10, tenths % 10)
    }
}

/// Format Unix time in nanoseconds as an ISO 8601 UTC timestamp with
/// second resolution, e.g. `2026-11-30T00:00:00Z`.
pub(crate) fn utc(unix_ns: i64) -> String {
    let secs = unix_ns.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        sod / 3_600,
        (sod / 60) % 60,
        sod % 60
    )
}

/// Whether a character could break or disguise one-line output: control
/// characters, Unicode line and paragraph separators, and Unicode format
/// characters (category Cf: bidi overrides and isolates, zero-width
/// characters, soft hyphen, tag characters and similar).
fn is_unsafe_char(c: char) -> bool {
    if c.is_control() {
        return true;
    }
    matches!(
        u32::from(c),
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Make an untrusted string (for example from a capture header) safe for
/// one-line output: unsafe characters (see [`is_unsafe_char`]) become `?`,
/// and anything after `max_chars` characters is replaced by
/// `...(+N bytes)`, where N counts the UTF-8 bytes not shown.
pub(crate) fn bounded(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (count, (i, c)) in s.char_indices().enumerate() {
        if count == max_chars {
            let _ = write!(out, "...(+{} bytes)", s.len() - i);
            break;
        }
        out.push(if is_unsafe_char(c) { '?' } else { c });
    }
    out
}

/// Append space-separated hex bytes, padding to `width` entries with `--`.
pub(crate) fn hex_cols(out: &mut String, bytes: &[u8], width: usize) {
    for i in 0..width {
        if i > 0 {
            out.push(' ');
        }
        match bytes.get(i) {
            Some(b) => {
                let _ = write!(out, "{b:02x}");
            }
            None => out.push_str("--"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_time_units() {
        assert_eq!(rel_time(0), "+0ns");
        assert_eq!(rel_time(850), "+850ns");
        assert_eq!(rel_time(412_345), "+412.345us");
        assert_eq!(rel_time(1_204_999), "+1.204ms");
        assert_eq!(rel_time(12_345_678_901), "+12.345678s");
    }

    #[test]
    fn hz_format() {
        assert_eq!(hz(0), "?MHz");
        assert_eq!(hz(27_000_000), "27.0MHz");
        assert_eq!(hz(26_960_000), "27.0MHz");
        assert_eq!(hz(1_000_000), "1.0MHz");
        assert_eq!(hz(500_000), "500.0kHz");
        assert_eq!(hz(999_949), "999.9kHz");
        assert_eq!(hz(999_950), "1.0MHz");
        assert_eq!(hz(999_999), "1.0MHz");
        assert_eq!(hz(1), "0.0kHz");
        assert_eq!(hz(u32::MAX), "4295.0MHz");
    }

    #[test]
    fn utc_format() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_795_996_800_000_000_000), "2026-11-30T00:00:00Z");
        assert_eq!(
            utc(951_782_400_000_000_000 + 3_723_000_000_000),
            "2000-02-29T01:02:03Z"
        );
        assert_eq!(utc(-1_000_000_000), "1969-12-31T23:59:59Z");
        // Extremes must not panic.
        let _ = utc(i64::MIN);
        let _ = utc(i64::MAX);
    }

    #[test]
    fn bounded_strips_unsafe_and_caps_length() {
        assert_eq!(bounded("a\nb\tc", 64), "a?b?c");
        assert_eq!(bounded("ab\u{202E}cd\u{200B}e\u{2028}", 64), "ab?cd?e?");
        assert_eq!(bounded("", 4), "");
        assert_eq!(bounded("abcd", 4), "abcd");
        assert_eq!(bounded("abcdef", 4), "abcd...(+2 bytes)");
        // Multi-byte characters count once and the remainder is in bytes.
        assert_eq!(bounded("ééééé", 3), "ééé...(+4 bytes)");
        assert_eq!(
            bounded(&"x".repeat(60_000), 64).len(),
            64 + "...(+59936 bytes)".len()
        );
    }

    #[test]
    fn hex_padding() {
        let mut s = String::new();
        hex_cols(&mut s, &[0x04, 0xab], 4);
        assert_eq!(s, "04 ab -- --");
    }
}
