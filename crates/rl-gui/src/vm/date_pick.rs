//! P6-V45 (the owner, 11-24): the date math behind the kit's rolling date picker
//! (`KitDatePicker`, `ui/components/date-picker.slint`) — days in a month, the
//! picker's clamping rule, ordering two dates, and today's UTC calendar day
//! from a clock reading. The transaction export (P6-V46) uses it for its start
//! and end dates. No chrono: plain proleptic-Gregorian arithmetic.
//!
//! The picker clamps live in Slint with the same rule as [`Ymd::clamp_to`]
//! (year first, then the month inside the bounds of that year, then the day
//! inside the month and the bounds), so a date the VM checks here is the date
//! the wheels show. Slint never reads a clock: the VM turns
//! `SystemTime::now()` into [`Ymd::from_unix_secs`] and passes it as the
//! picker's `max-*` (or sets the `KitToday` global its defaults read).

use super::onboarding_restore::Month;

/// A calendar date: `year`, `month` (1 = January … 12 = December) and `day`
/// (1…31). The field order makes the derived `Ord` chronological.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ymd {
    /// The year (e.g. 2026).
    pub year: i32,
    /// The month, 1..=12.
    pub month: i32,
    /// The day of the month, 1..=31.
    pub day: i32,
}

/// The first day the picker offers by default: Raptoreum mainnet's genesis
/// day, 2021-02-26 (block time 1614369600 = 20:00 UTC). The year and month
/// are `onboarding_restore::Month::GENESIS` (the restore birthday picker's
/// fact, with its Core citation); the day is the block time's UTC day — the
/// unit test checks it against `from_unix_secs(1614369600)`.
pub const GENESIS_DAY: Ymd = Ymd {
    year: Month::GENESIS.year,
    month: Month::GENESIS.month,
    day: 26,
};

/// Seconds in a day.
const DAY_SECS: i64 = 86_400;

/// A Gregorian leap year: every 4th year, except centuries not divisible by 400.
pub fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// The number of days in `month` of `year` (28…31). A month outside 1..=12
/// has 31 (the clamp keeps months in range before it asks).
pub fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        2 => 28 + i32::from(is_leap(year)),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `v` limited to `lo..=hi` — `max(lo, min(v, hi))`, the picker's Slint
/// expression (no panic when the bounds cross; `lo` wins, as in Slint).
fn clamp(v: i32, lo: i32, hi: i32) -> i32 {
    v.min(hi).max(lo)
}

impl Ymd {
    /// A date from its parts (not checked; see [`Ymd::is_valid`]).
    pub const fn new(year: i32, month: i32, day: i32) -> Self {
        Self { year, month, day }
    }

    /// The month is 1..=12 and the day exists in it.
    pub fn is_valid(self) -> bool {
        (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
    }

    /// The picker's clamping rule: the year into `min.year..=max.year`; the
    /// month into the months of that year inside the bounds; the day into
    /// that month (a day past the month's end becomes its last day — Jan 31
    /// → Feb 28/29) and inside the bounds. With `min <= max` the result is
    /// always a valid date in `min..=max`.
    pub fn clamp_to(self, min: Ymd, max: Ymd) -> Ymd {
        let year = clamp(self.year, min.year, max.year);
        let month_lo = if year == min.year { min.month } else { 1 };
        let month_hi = if year == max.year { max.month } else { 12 };
        let month = clamp(self.month, month_lo, month_hi);
        let day_lo = if (year, month) == (min.year, min.month) {
            min.day
        } else {
            1
        };
        let day_hi = days_in_month(year, month).min(if (year, month) == (max.year, max.month) {
            max.day
        } else {
            31
        });
        Ymd {
            year,
            month,
            day: clamp(self.day, day_lo, day_hi),
        }
    }

    /// The UTC calendar day of a Unix time in seconds (Howard Hinnant's
    /// `civil_from_days`). The VM passes `from_unix_secs(now)` as "today".
    pub fn from_unix_secs(secs: i64) -> Ymd {
        let z = secs.div_euclid(DAY_SECS) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097; // [0, 146096]
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
        let mp = (5 * doy + 2) / 153; // [0, 11]
        let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
        let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
        let year = yoe + era * 400 + i64::from(month <= 2);
        // month and day are in 1..=12 / 1..=31 by construction.
        Ymd {
            year: i32::try_from(year).unwrap_or(i32::MAX),
            month: i32::try_from(month).unwrap_or(1),
            day: i32::try_from(day).unwrap_or(1),
        }
    }

    /// 00:00 UTC of this date as a Unix time in seconds (Hinnant's
    /// `days_from_civil`) — the inclusive start of a day range; the day after
    /// an end date gives the exclusive end.
    pub fn unix_start(self) -> i64 {
        let m = i64::from(self.month);
        let y = i64::from(self.year) - i64::from(m <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400; // [0, 399]
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
        (era * 146_097 + doe - 719_468) * DAY_SECS
    }
}

/// Two dates in order: `(earlier, later)` — a start and an end picked in
/// either order give the same range.
pub fn ordered(a: Ymd, b: Ymd) -> (Ymd, Ymd) {
    if b < a { (b, a) } else { (a, b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_in_month_follows_the_month_and_leap_years() {
        assert_eq!(days_in_month(2024, 2), 29, "2024 is a leap year");
        assert_eq!(days_in_month(2025, 2), 28);
        assert_eq!(days_in_month(2100, 2), 28, "a century not divisible by 400");
        assert_eq!(days_in_month(2000, 2), 29, "divisible by 400");
        for m in [1, 3, 5, 7, 8, 10, 12] {
            assert_eq!(days_in_month(2025, m), 31, "month {m}");
        }
        for m in [4, 6, 9, 11] {
            assert_eq!(days_in_month(2025, m), 30, "month {m}");
        }
    }

    #[test]
    fn genesis_day_is_the_genesis_block_times_utc_day() {
        assert_eq!(GENESIS_DAY, Ymd::new(2021, 2, 26));
        assert_eq!(GENESIS_DAY.year, Month::GENESIS.year);
        assert_eq!(GENESIS_DAY.month, Month::GENESIS.month);
        assert_eq!(Ymd::from_unix_secs(1_614_369_600), GENESIS_DAY);
    }

    #[test]
    fn unix_days_round_trip() {
        assert_eq!(Ymd::from_unix_secs(0), Ymd::new(1970, 1, 1));
        assert_eq!(Ymd::from_unix_secs(-1), Ymd::new(1969, 12, 31));
        // 2024-02-29 00:00 and 23:59:59 UTC, then the next day.
        assert_eq!(Ymd::from_unix_secs(1_709_164_800), Ymd::new(2024, 2, 29));
        assert_eq!(Ymd::from_unix_secs(1_709_251_199), Ymd::new(2024, 2, 29));
        assert_eq!(Ymd::from_unix_secs(1_709_251_200), Ymd::new(2024, 3, 1));
        assert_eq!(Ymd::new(2024, 2, 29).unix_start(), 1_709_164_800);
        assert_eq!(GENESIS_DAY.unix_start(), 1_614_369_600 - 20 * 3600);
        let mut d = GENESIS_DAY.unix_start();
        let mut prev = GENESIS_DAY;
        // Every day from genesis for ~6 years: valid, increasing, round-trips.
        for _ in 0..2200 {
            let ymd = Ymd::from_unix_secs(d);
            assert!(ymd.is_valid(), "{ymd:?}");
            assert_eq!(ymd.unix_start(), d, "{ymd:?}");
            assert!(ymd >= prev);
            prev = ymd;
            d += DAY_SECS;
        }
    }

    #[test]
    fn clamp_to_keeps_the_day_inside_the_month_and_the_bounds() {
        let max = Ymd::new(2026, 11, 24);
        // Jan 31 → Feb clamps to the month's last day.
        assert_eq!(
            Ymd::new(2024, 2, 31).clamp_to(GENESIS_DAY, max),
            Ymd::new(2024, 2, 29)
        );
        assert_eq!(
            Ymd::new(2025, 2, 31).clamp_to(GENESIS_DAY, max),
            Ymd::new(2025, 2, 28)
        );
        assert_eq!(
            Ymd::new(2025, 4, 31).clamp_to(GENESIS_DAY, max),
            Ymd::new(2025, 4, 30)
        );
        // Field by field, as the wheels clamp: a year before genesis becomes
        // 2021 and keeps its month and day where 2021 allows them.
        assert_eq!(
            Ymd::new(2020, 6, 1).clamp_to(GENESIS_DAY, max),
            Ymd::new(2021, 6, 1)
        );
        assert_eq!(
            Ymd::new(2020, 1, 15).clamp_to(GENESIS_DAY, max),
            GENESIS_DAY
        );
        // Before genesis in 2021: January becomes February (its 31st → the
        // 28th), and a February day before the 26th becomes the 26th.
        assert_eq!(
            Ymd::new(2021, 1, 31).clamp_to(GENESIS_DAY, max),
            Ymd::new(2021, 2, 28)
        );
        assert_eq!(
            Ymd::new(2021, 1, 10).clamp_to(GENESIS_DAY, max),
            GENESIS_DAY
        );
        assert_eq!(Ymd::new(2021, 2, 3).clamp_to(GENESIS_DAY, max), GENESIS_DAY);
        // After max: the year becomes max's, then the month and day clamp.
        assert_eq!(
            Ymd::new(2027, 1, 1).clamp_to(GENESIS_DAY, max),
            Ymd::new(2026, 1, 1)
        );
        assert_eq!(Ymd::new(2027, 12, 31).clamp_to(GENESIS_DAY, max), max);
        assert_eq!(
            Ymd::new(2026, 12, 5).clamp_to(GENESIS_DAY, max),
            Ymd::new(2026, 11, 5)
        );
        assert_eq!(Ymd::new(2026, 11, 30).clamp_to(GENESIS_DAY, max), max);
        // Inside: unchanged.
        assert_eq!(
            Ymd::new(2023, 7, 14).clamp_to(GENESIS_DAY, max),
            Ymd::new(2023, 7, 14)
        );
        // Every date in a wide box clamps to a valid date inside the bounds.
        for y in 2019..2029 {
            for m in 0..14 {
                for d in 0..33 {
                    let c = Ymd::new(y, m, d).clamp_to(GENESIS_DAY, max);
                    assert!(c.is_valid(), "{y}-{m}-{d} → {c:?}");
                    assert!(c >= GENESIS_DAY && c <= max, "{y}-{m}-{d} → {c:?}");
                }
            }
        }
    }

    #[test]
    fn ordered_puts_the_earlier_date_first() {
        let a = Ymd::new(2024, 2, 29);
        let b = Ymd::new(2024, 3, 1);
        assert_eq!(ordered(a, b), (a, b));
        assert_eq!(ordered(b, a), (a, b));
        assert_eq!(ordered(a, a), (a, a));
        assert!(Ymd::new(2023, 12, 31) < Ymd::new(2024, 1, 1));
        assert!(Ymd::new(2024, 1, 31) < Ymd::new(2024, 2, 1));
    }
}
