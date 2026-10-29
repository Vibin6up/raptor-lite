//! Birthday computation (PLAN §6.9, spec 13): a restored wallet scans from
//! **earliest key creation time − 1 day**. For WIF-only imports the WIF
//! timestamp drives it; standalone WIFs take a user-given date or full
//! history — never "now" (this module has no clock call).
//!
//! Timestamps are Core's `FormatISO8601DateTime` shape:
//! `YYYY-MM-DDTHH:MM:SSZ` (UTC, whole seconds).

use super::errors::ImportError;

/// One day in seconds — the birthday margin.
pub const DAY_SECONDS: i64 = 86_400;

/// Seconds in a 400-year Gregorian cycle (used by the civil-date math).
const DAYS_PER_400Y: i64 = 146_097;

/// Hinnant `days_from_civil`: calendar date → days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = ((153 * mp + 2) / 5) as i64 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * DAYS_PER_400Y + doe - 719_468
}

/// Hinnant `civil_from_days`: days since 1970-01-01 → calendar date.
///
/// The closed form can overshoot by exactly one day at a 400-year cycle
/// boundary (the last day of the cycle, `doe == 146096`, e.g. 2000-02-29),
/// so the result is verified against [`days_from_civil`] and stepped back
/// one calendar day when it overshoots.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let (y, m, d) = civil_from_days_approx(z);
    if days_from_civil(y, m, d) <= z {
        return (y, m, d);
    }
    // One-day overshoot: step back to the previous calendar day.
    if d > 1 {
        return (y, m, d - 1);
    }
    let m2 = if m > 1 { m - 1 } else { 12 };
    let y2 = if m == 1 { y - 1 } else { y };
    (y2, m2, days_in_month(y2, m2))
}

fn civil_from_days_approx(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 3652400) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2); // Jan/Feb belong to the following year
    (y, m as u32, d)
}

/// Parse Core's ISO-8601 dump timestamp (`YYYY-MM-DDTHH:MM:SSZ`) into
/// unix seconds. Typed error on any deviation — the line context is added
/// by the caller via [`ImportError::Timestamp`].
pub fn parse_iso8601(s: &str) -> Result<i64, ImportError> {
    let b = s.as_bytes();
    let need = |want: &[u8], pos: usize| -> Result<(), ImportError> {
        if b.get(pos..pos + want.len()) == Some(want) {
            Ok(())
        } else {
            Err(ImportError::Timestamp {
                line: 0,
                ts: s.to_string(),
                detail: format!("expected {:?} at byte {pos}", String::from_utf8_lossy(want)),
            })
        }
    };
    if b.len() != 20 {
        return Err(ImportError::Timestamp {
            line: 0,
            ts: s.to_string(),
            detail: format!("length {} — expected 20 (YYYY-MM-DDTHH:MM:SSZ)", b.len()),
        });
    }
    need(b"Z".as_slice(), 19)?;
    need(b"T".as_slice(), 10)?;
    need(b"-".as_slice(), 4)?;
    need(b"-".as_slice(), 7)?;
    need(b":".as_slice(), 13)?;
    need(b":".as_slice(), 16)?;
    let num = |lo: usize, hi: usize| -> Result<u32, ImportError> {
        for x in &b[lo..hi] {
            if !x.is_ascii_digit() {
                return Err(ImportError::Timestamp {
                    line: 0,
                    ts: s.to_string(),
                    detail: "non-digit in date/time field".into(),
                });
            }
        }
        let v = std::str::from_utf8(&b[lo..hi])
            .map_err(|_| ImportError::Timestamp {
                line: 0,
                ts: s.to_string(),
                detail: "undecodable field".into(),
            })?
            .parse::<u32>()
            .map_err(|_| ImportError::Timestamp {
                line: 0,
                ts: s.to_string(),
                detail: "field out of range".into(),
            })?;
        Ok(v)
    };
    let year = num(0, 4)? as i64;
    let month = num(5, 7)?;
    let day = num(8, 10)?;
    let hour = num(11, 13)?;
    let minute = num(14, 16)?;
    let second = num(17, 19)?;
    if !(1..=9999).contains(&year) {
        return Err(ImportError::Timestamp {
            line: 0,
            ts: s.to_string(),
            detail: format!("year {year} outside 1..=9999"),
        });
    }
    if !(1..=12).contains(&month) {
        return Err(ImportError::Timestamp {
            line: 0,
            ts: s.to_string(),
            detail: format!("month {month} outside 1..=12"),
        });
    }
    let dim = days_in_month(year, month);
    if day < 1 || day > dim {
        return Err(ImportError::Timestamp {
            line: 0,
            ts: s.to_string(),
            detail: format!("day {day} outside 1..={dim} for {year:04}-{month:02}"),
        });
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err(ImportError::Timestamp {
            line: 0,
            ts: s.to_string(),
            detail: format!("time {hour:02}:{minute:02}:{second:02} out of range"),
        });
    }
    Ok(days_from_civil(year, month, day) * 86_400
        + hour as i64 * 3_600
        + minute as i64 * 60
        + second as i64)
}

/// Days in a civil month (Gregorian, leap-year aware).
#[inline]
pub fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// Format unix seconds as Core's `YYYY-MM-DDTHH:MM:SSZ` (UTC). The inverse
/// of [`parse_iso8601`]; supports pre-epoch seconds (year ≥ 1).
pub fn format_iso8601(t: i64) -> String {
    let (whole, rem) = div_rem_floor(t, 86_400);
    let (year, month, day) = civil_from_days(whole);
    let (h, rem2) = div_rem_floor(rem, 3_600);
    let (mi, s) = div_rem_floor(rem2, 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Floor division for possibly-negative dividends (unix seconds may be
/// negative before 1970).
fn div_rem_floor(a: i64, b: i64) -> (i64, i64) {
    let q = a / b;
    let r = a % b;
    if r < 0 { (q - 1, r + b) } else { (q, r) }
}

/// Birthday for a set of key creation times: **earliest − 1 day**, clamped
/// at zero (a negative birthday would be meaningless to a scanner). An
/// empty set yields `None` — no timestamps, so the wallet
/// scans full history instead.
pub fn birthday_from_times(times: &[i64]) -> Option<i64> {
    let earliest = times.iter().copied().min()?;
    Some(earliest.saturating_sub(DAY_SECONDS).max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trip() {
        for t in [
            0i64,
            86_399,
            86_400,
            1_000_000_000,
            1_700_000_000,
            4_102_444_800,
        ] {
            assert_eq!(
                parse_iso8601(&format_iso8601(t)).expect("round-trip"),
                t,
                "t={t}"
            );
        }
    }

    #[test]
    fn iso_known_values() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z").expect("epoch"), 0);
        assert_eq!(
            parse_iso8601("2018-01-01T00:00:00Z").expect("2018"),
            1_514_764_800
        );
        assert_eq!(
            parse_iso8601("2026-10-29T05:00:00Z").expect("recent"),
            1_793_250_000
        );
        assert_eq!(format_iso8601(1_793_250_000), "2026-10-29T05:00:00Z");
    }

    #[test]
    fn iso_rejects_malformed() {
        for bad in [
            "",
            "not a timestamp",
            "2026-10-29 05:00:00Z", // space, not T
            "2026-10-29T05:00:00",  // missing Z
            "2026-10-29T05:00:00z", // lowercase z
            "2026-13-01T00:00:00Z", // month 13
            "2026-02-30T00:00:00Z", // Feb 30
            "2025-02-29T00:00:00Z", // non-leap Feb 29
            "2024-02-29T00:00:00Zx",
            "2026-10-29T24:00:00Z", // hour 24
            "2026-10-29T05:60:00Z", // minute 60
            "2026-10-29T05:00:61Z", // second 61
            "0000-01-01T00:00:00Z", // year 0
            "2026-00-29T05:00:00Z", // month 0
            "2026-10-00T05:00:00Z", // day 0
            "2026-10-29T05:00:00Z1",
            "26-10-29T05:00:00Z",
        ] {
            let e = parse_iso8601(bad).expect_err(&format!("{bad:?} must fail"));
            assert!(
                matches!(e, ImportError::Timestamp { .. }),
                "{bad:?} → {e:?}"
            );
        }
        // leap day parses
        assert!(parse_iso8601("2024-02-29T00:00:00Z").is_ok());
    }

    #[test]
    fn birthday_edge_cases() {
        // empty → full history
        assert_eq!(birthday_from_times(&[]), None);
        // single WIF → its timestamp − 1 day
        assert_eq!(
            birthday_from_times(&[1_000_000_000]),
            Some(1_000_000_000 - DAY_SECONDS)
        );
        // mixed → min over all keys
        assert_eq!(birthday_from_times(&[3_000, 1_500, 2_000]), Some(0));
        // clamp at zero — a pre-epoch min still yields birthday 0, never negative
        assert_eq!(birthday_from_times(&[1_000]), Some(0));
    }

    #[test]
    fn civil_math_matches_python_utc() {
        // 2000-02-29 (leap century) and 1900-01-01 (non-leap century)
        assert_eq!(
            parse_iso8601("2000-02-29T12:00:00Z").expect("leap century"),
            951_825_600
        );
        assert_eq!(
            parse_iso8601("1900-01-01T00:00:00Z").expect("1900"),
            -2_208_988_800
        );
        assert_eq!(
            format_iso8601(-2_208_988_800),
            "1900-01-01T00:00:00Z",
            "pre-epoch round-trip"
        );
        // 400-year cycle boundary (doe == 146096): the closed form
        // overshoots here; the step-back must land on Feb 29 exactly.
        assert_eq!(
            format_iso8601(951_825_600 - 12 * 3_600),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            parse_iso8601("1900-02-28T00:00:00Z").expect("1900 feb"),
            -2_203_977_600
        );
    }
}
