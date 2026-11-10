//! `vm::format` unit tests (P5-B1-1 decision 4): 0, 1 sat, 1 RTM, 21 M RTM,
//! negative nets, percent rounding, height grouping — through the crate's
//! public API (the home VM calls these; the screen binds their output).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use rl_core::api::{FiatPrice, SyncPhase};
use rl_gui::vm::format::{
    SATS_PER_RTM, amount_string, fiat_line, group_digits, net_amount, relative_time, rtm_amount,
    sync_percent, sync_text,
};

#[test]
fn amounts_per_decision_4() {
    // 0, 1 sat, 1 RTM, 21 M RTM (decision 4).
    assert_eq!(rtm_amount(0), ("0".to_owned(), "RTM"));
    assert_eq!(rtm_amount(1), ("0.00000001".to_owned(), "RTM"));
    assert_eq!(rtm_amount(SATS_PER_RTM), ("1".to_owned(), "RTM"));
    assert_eq!(
        rtm_amount(21_000_000 * SATS_PER_RTM),
        ("21,000,000".to_owned(), "RTM")
    );
    // Trailing zeros trimmed, separators kept.
    assert_eq!(rtm_amount(1_250_000_000), ("12.5".to_owned(), "RTM"));
    assert_eq!(rtm_amount(99_999_999), ("0.99999999".to_owned(), "RTM"));
    assert_eq!(amount_string(1_250_000_000), "12.5 RTM");
    assert_eq!(amount_string(0), "0 RTM");
}

#[test]
fn negative_nets_per_decision_4() {
    assert_eq!(net_amount(150_000_000), "+1.5 RTM");
    assert_eq!(net_amount(-40_000_000), "-0.4 RTM");
    assert_eq!(net_amount(0), "0 RTM");
    assert_eq!(net_amount(-1), "-0.00000001 RTM");
    // i64::MIN must not panic (unsigned_abs).
    assert_eq!(net_amount(i64::MIN), "-92,233,720,368.54775808 RTM");
}

#[test]
fn percent_rounding_per_decision_4() {
    assert_eq!(sync_percent(624, 1000), 62); // 62.4 → 62
    assert_eq!(sync_percent(625, 1000), 63); // 62.5 → 63 (half-up)
    assert_eq!(sync_percent(0, 1000), 0);
    assert_eq!(sync_percent(1000, 1000), 100);
    assert_eq!(sync_percent(1500, 1000), 100); // clamped, target lag
    assert_eq!(sync_percent(0, 0), 0); // no target yet
    assert_eq!(sync_percent(5, 0), 100); // target unknown but moving
}

#[test]
fn height_grouping_per_decision_4() {
    assert_eq!(group_digits(0), "0");
    assert_eq!(group_digits(999), "999");
    assert_eq!(group_digits(1000), "1,000");
    assert_eq!(group_digits(1_458_817), "1,458,817");
    assert_eq!(group_digits(1_000_000_000), "1,000,000,000");
}

#[test]
fn sync_text_shape_per_decision_2() {
    assert_eq!(
        sync_text(SyncPhase::SteadyState, 1_458_817, 1_458_817),
        ("Synced · #1,458,817".to_owned(), false)
    );
    assert_eq!(
        sync_text(SyncPhase::Headers, 624, 1000),
        ("Syncing 62 %".to_owned(), true)
    );
    assert_eq!(
        sync_text(SyncPhase::Scanning, 5, 0),
        ("Syncing 100 %".to_owned(), true)
    );
    assert_eq!(
        sync_text(SyncPhase::Idle, 0, 0),
        ("Syncing 0 %".to_owned(), true)
    );
}

#[test]
fn relative_time_buckets() {
    let now = 1_700_000_000; // 2023-11-14 22:13:20 UTC (checked against `date -u`)
    assert_eq!(relative_time(0, now), "—");
    assert_eq!(relative_time(-5, now), "—");
    assert_eq!(relative_time(now + 100, now), "just now"); // clock skew
    assert_eq!(relative_time(now - 59, now), "just now");
    assert_eq!(relative_time(now - 300, now), "5 min ago");
    assert_eq!(relative_time(now - 3599, now), "59 min ago");
    assert_eq!(relative_time(now - 3600, now), "1 h ago");
    assert_eq!(relative_time(now - 3 * 3600, now), "3 h ago");
    assert_eq!(relative_time(now - 2 * 86_400, now), "2 d ago");
    // Beyond a week: month + day (same year as `now`).
    assert_eq!(relative_time(now - 60 * 86_400, now), "Sep 15");
    assert_eq!(relative_time(now - 40 * 86_400, now), "Oct 5");
    // Different year: the year is appended.
    assert_eq!(relative_time(now - 400 * 86_400, now), "Oct 10, 2022");
}

#[test]
fn fiat_lines_per_decision_1() {
    assert_eq!(
        fiat_line(
            1_250_000_000,
            &FiatPrice {
                price: 0.96,
                currency: "usd".into()
            }
        ),
        "≈ $12.00"
    );
    assert_eq!(
        fiat_line(
            SATS_PER_RTM,
            &FiatPrice {
                price: 0.0042,
                currency: "eur".into()
            }
        ),
        "≈ €0.0042"
    );
    assert_eq!(
        fiat_line(
            SATS_PER_RTM,
            &FiatPrice {
                price: 3.1,
                currency: "xaf".into()
            }
        ),
        "≈ XAF 3.10"
    );
    // A zero balance shows the zero line, not the hidden state (the HIDE
    // decision is the VM's: `fiat_price` returned None → no line at all).
    assert_eq!(
        fiat_line(
            0,
            &FiatPrice {
                price: 0.96,
                currency: "usd".into()
            }
        ),
        "≈ $0.00"
    );
}
