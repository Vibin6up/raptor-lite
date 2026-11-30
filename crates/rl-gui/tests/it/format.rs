//! `vm::format` unit tests (P5-B1-1 decision 4): 0, 1 sat, 1 RTM, 21 M RTM,
//! negative nets, percent rounding, height grouping — through the crate's
//! public API (the home VM calls these; the screen binds their output).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use rl_core::Txid;
use rl_core::api::{FiatPrice, FutureDirection, FutureLock, SyncPhase, SyncProgress};
use rl_gui::vm::format::{
    SATS_PER_RTM, TimeZone, amount_string, countdown, fiat_line, group_digits, net_amount,
    relative_time_in, rtm_amount, sync_percent, sync_text,
};

/// A future-lock fixture for the countdown tests (P5-B1-R finding 2).
fn lock(
    maturity: Option<i32>,
    lock_time: Option<i32>,
    confirmed_height: Option<u32>,
    confirmed_time: Option<i64>,
    spendable: bool,
) -> FutureLock {
    FutureLock {
        txid: Txid::of(&[1]),
        amount_sats: 100,
        maturity,
        lock_time,
        confirmed_height,
        confirmed_time,
        spendable,
        direction: FutureDirection::Incoming,
        recipient: None,
    }
}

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
        sync_text(SyncPhase::SteadyState, 1_458_817, 1_458_817, None, None),
        ("Synced · #1,458,817".to_owned(), false)
    );
    assert_eq!(
        sync_text(SyncPhase::Headers, 624, 1000, None, None),
        ("Syncing 62 %".to_owned(), true)
    );
    assert_eq!(
        sync_text(SyncPhase::Scanning, 5, 0, None, None),
        ("Syncing 100 %".to_owned(), true)
    );
    assert_eq!(
        sync_text(SyncPhase::Idle, 0, 0, None, None),
        ("Syncing 0 %".to_owned(), true)
    );
}

/// Fable 016 (D3): while a scan start sits below the header store's base,
/// nothing reports synced — the pill shows the one-line incomplete message
/// even in a `SteadyState` left over from an earlier startup.
#[test]
fn sync_text_uncovered_range_is_incomplete() {
    assert_eq!(
        sync_text(SyncPhase::Scanning, 624, 1000, Some(1_458_000), None),
        // The CLI's exact wording (ungrouped) — the pill says the same.
        (
            "incomplete: history below 1458000 not scanned yet".to_owned(),
            true
        )
    );
    // A SteadyState phase is NOT synced while the range is uncovered.
    assert_eq!(
        sync_text(
            SyncPhase::SteadyState,
            1_458_817,
            1_458_817,
            Some(1_458_000),
            None
        ),
        (
            "incomplete: history below 1458000 not scanned yet".to_owned(),
            true
        )
    );
    // Cleared → the phase decides again.
    assert_eq!(
        sync_text(SyncPhase::SteadyState, 1_458_817, 1_458_817, None, None),
        ("Synced · #1,458,817".to_owned(), false)
    );
}

#[test]
fn relative_time_buckets() {
    let now = 1_700_000_000; // 2023-11-14 22:13:20 UTC (checked against `date -u`)
    // P6-V30b: `relative_time` reads the local zone; pinned to UTC here so
    // the day names hold on every machine.
    let relative_time = |ts, now| relative_time_in(ts, now, &TimeZone::UTC);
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

// ── countdown (P5-B1-R finding 2: mirror the ledger's future_mature) ─────────

#[test]
fn countdown_blocks_only() {
    // confirmed 100, maturity 10, tip 105 → 10 - (105 + 1 - 100) = 4 blocks
    // left (review C3: the spend lands in the NEXT block).
    let l = lock(Some(10), None, Some(100), Some(1_700_000_000), false);
    assert_eq!(countdown(&l, Some(105), 1_700_001_000), "in 4 blocks");
    // Tip past maturity but the flag says no: the floor is the smallest step
    // ("in 1 block"), never "in 0 blocks" (review C3).
    assert_eq!(countdown(&l, Some(150), 1_700_001_000), "in 1 block");
    // No tip seen yet: the block trigger is off (mirrors future_mature).
    assert_eq!(countdown(&l, None, 1_700_001_000), "Locked");
}

#[test]
fn countdown_time_only() {
    // lock_time 7200, confirmed at 1_700_000_000, now 1800 s later → 5400 s.
    let l = lock(None, Some(7200), Some(100), Some(1_700_000_000), false);
    assert_eq!(countdown(&l, Some(105), 1_700_001_800), "in 1 h 30 min");
    // Elapsed past the lock time (flag still no): clamped at zero.
    assert_eq!(countdown(&l, Some(105), 1_700_009_000), "in 0 s");
}

#[test]
fn countdown_both_triggers_whichever_first() {
    // maturity 10 from confirmed 100; lock_time 7200 from confirmed 1 h ago.
    // At tip 105: 4 blocks vs 5400 s (45 block-equivalents) → the block
    // countdown wins (the time trigger is far away).
    let l = lock(Some(10), Some(7200), Some(100), Some(1_700_000_000), false);
    assert_eq!(countdown(&l, Some(105), 1_700_001_800), "in 4 blocks");
    // At tip 109: 1 block vs 5400 s → the block countdown (singular form,
    // P5-A3-F1 decision 5).
    assert_eq!(countdown(&l, Some(109), 1_700_001_800), "in 1 block");
    // Time first: 5 blocks left vs 70 s left (70/120 < 5) → the seconds
    // countdown (70 s humanises to minutes).
    let l2 = lock(Some(10), Some(90), Some(100), Some(1_700_000_000), false);
    assert_eq!(countdown(&l2, Some(105), 1_700_000_020), "in 1 min");
}

#[test]
fn countdown_confirmed_time_none_disables_the_time_trigger() {
    // The blocker: the header time AND the stored time may both be absent
    // (rl-wallet/src/ledger/mod.rs:836). The ledger's future_mature never
    // fires the time trigger then — the countdown must not either (it would
    // compute against the epoch and read "in 0 s" for a permanently locked
    // coin).
    // Time-only lock, unknown confirmation time → the waiting state.
    let time_only = lock(None, Some(7200), Some(100), None, false);
    assert_eq!(
        countdown(&time_only, Some(105), 1_700_001_000),
        "waiting for confirmation time",
        "never 'in 0 s' against the epoch"
    );
    // Both triggers, unknown confirmation time → the block countdown.
    let both = lock(Some(10), Some(7200), Some(100), None, false);
    assert_eq!(countdown(&both, Some(105), 1_700_001_000), "in 4 blocks");
    // Unconfirmed (no confirming block at all) still waits on confirmation.
    let unconfirmed = lock(Some(10), Some(7200), None, None, false);
    assert_eq!(
        countdown(&unconfirmed, Some(105), 1_700_001_000),
        "waiting for confirmation"
    );
}

#[test]
fn countdown_already_mature_is_the_flag() {
    // Both triggers long elapsed — Core's flag decides "Spendable"; the
    // countdown never recomputes maturity.
    let l = lock(Some(10), Some(7200), Some(100), Some(1_700_000_000), true);
    assert_eq!(countdown(&l, Some(200), 1_800_000_000), "Spendable");
    // Flag no, triggers elapsed: the one-block floor, not "Spendable".
    let l2 = lock(Some(10), Some(7200), Some(100), Some(1_700_000_000), false);
    assert_eq!(countdown(&l2, Some(200), 1_800_000_000), "in 1 block");
}

// ── P6-V15 (finding 024): Home's peers pill ──────────────────────────────────────

fn peers(connected: u32, limit: u32, groups: u32) -> Option<rl_core::api::PeerSummary> {
    Some(rl_core::api::PeerSummary {
        connected,
        limit,
        distinct_subnets: groups,
    })
}

/// A `SyncProgress` fixture for the peers-pill tests: only the phase and the
/// failing flag (backoff) matter to the chip.
fn sp(phase: SyncPhase, failing: Option<&str>) -> SyncProgress {
    SyncProgress {
        phase,
        height: 0,
        target_height: 0,
        peers: 0,
        eta_secs: None,
        last_error: failing.map(str::to_owned),
        next_retry_secs: failing.map(|_| 8),
        uncovered_below: None,
    }
}

#[test]
fn peers_pill_text_and_tone_for_limit_8() {
    use rl_gui::StatusTone::{Bad, Good, Off, Warn};
    use rl_gui::vm::format::peers_pill;
    // The owner's bands with the limit 8: 6-8 green, 3-5 yellow, 1-2 red, 0 grey.
    for (n, groups, tone) in [
        (1, 1, Bad),
        (2, 2, Bad),
        (3, 2, Warn),
        (5, 3, Warn),
        (6, 4, Good),
        (8, 5, Good),
    ] {
        let (text, t, _) = peers_pill(peers(n, 8, groups), Some(sp(SyncPhase::SteadyState, None)));
        assert_eq!(t, tone, "{n} of 8");
        // P6-X38 (the owner, 11-26): "Peers" stays plural, "Subnet" is singular for 1.
        let sw = if groups == 1 { "Subnet" } else { "Subnets" };
        assert_eq!(text, format!("{n}/8 Peers - {groups} {sw}"));
    }
    let (text, tone, label) = peers_pill(peers(8, 8, 5), Some(sp(SyncPhase::SteadyState, None)));
    assert_eq!(text, "8/8 Peers - 5 Subnets");
    assert_eq!(tone, Good);
    assert_eq!(label, "8 of 8 peers connected, 5 subnets");
    let (text, _, label) = peers_pill(peers(1, 8, 1), Some(sp(SyncPhase::SteadyState, None)));
    assert_eq!(text, "1/8 Peers - 1 Subnet");
    assert_eq!(label, "1 of 8 peers connected, 1 subnet");
    // Zero past the connect/header steps (steady state): "No peers", grey —
    // never "0/8 Peers - 0 Subnets".
    let (text, tone, label) = peers_pill(peers(0, 8, 0), Some(sp(SyncPhase::SteadyState, None)));
    assert_eq!((text.as_str(), tone), ("No peers", Off));
    assert_eq!(label, "No peers connected");
    // P6-X136 item 5: a zero count during the connect (Idle) or header (Headers)
    // step says "Connecting…" — the count simply hasn't arrived yet.
    for phase in [SyncPhase::Idle, SyncPhase::Headers] {
        let (text, tone, label) = peers_pill(peers(0, 8, 0), Some(sp(phase, None)));
        assert_eq!((text.as_str(), tone), ("Connecting…", Off), "{phase:?}");
        assert_eq!(label, "Connecting to peers", "{phase:?}");
    }
    // A zero count in the header step while that step is FAILING (backoff) is
    // offline, not "connecting": "No peers" (the offline-backoff Home case).
    let (text, tone, label) = peers_pill(
        peers(0, 8, 0),
        Some(sp(SyncPhase::Headers, Some("no peer handshake"))),
    );
    assert_eq!((text.as_str(), tone), ("No peers", Off));
    assert_eq!(label, "No peers connected");
    // A real count in the header step is shown normally (not "Connecting…").
    let (text, _, label) = peers_pill(peers(5, 8, 3), Some(sp(SyncPhase::Headers, None)));
    assert_eq!(text, "5/8 Peers - 3 Subnets");
    assert_eq!(label, "5 of 8 peers connected, 3 subnets");
    // Before the first pass (no summary at all): "Connecting…", grey.
    let (text, tone, label) = peers_pill(None, None);
    assert_eq!((text.as_str(), tone), ("Connecting…", Off));
    assert_eq!(label, "Connecting to peers");
}

#[test]
fn peers_pill_bands_follow_the_limit() {
    use rl_gui::StatusTone::{Bad, Good, Off, Warn};
    use rl_gui::vm::format::peers_pill;
    // limit 4: ≥ 75 % (3-4) green, ≥ 37 % (2) yellow, 1 red, 0 grey.
    for (n, tone) in [(0, Off), (1, Bad), (2, Warn), (3, Good), (4, Good)] {
        assert_eq!(
            peers_pill(peers(n, 4, 1), Some(sp(SyncPhase::SteadyState, None))).1,
            tone,
            "{n} of 4"
        );
    }
}
