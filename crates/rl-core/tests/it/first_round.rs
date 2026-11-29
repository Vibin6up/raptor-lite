//! P6-A2q — the first steady round after startup doesn't redo the startup's
//! header pass or mempool step.
//!
//! The per-round decision lives in [`rl_core::live::round_plan`] (extracted
//! from `LiveSide::pump` so it is pure over the round's observable inputs).
//! These scripted tests drive it directly and COUNT which steps run — no live
//! net, no peers, deterministic. They pin the owner's choice B
//! (docs/perf/P6-NEWWALLET.md §2 rows 9–11): the startup ends with its own
//! header pass + mempool settle, then `rl-cli sync` runs one steady round
//! before it exits; that round must reuse the startup's work instead of
//! re-running the ~4 s audit slice and the ~10 s settle (~14 s saved).
//!
//! Scenario map (the card's item 4):
//!   (a) `first_round_after_startup_runs_no_header_pass_and_no_mempool` — fails on main
//!   (b) `first_round_with_a_higher_announced_tip_still_runs_the_pass`
//!   (c) `a_pump_with_no_startup_before_it_still_forces_its_pass`
//!   (d) `a_round_after_the_mempool_window_runs_the_mempool_step`
//!   (e) `a_grown_watch_set_runs_the_mempool_in_the_first_round`

use std::time::Duration;

use rl_core::live::{RoundPlan, round_plan};

/// A quiet first round whose startup already ran a header pass and a mempool
/// settle 5 s earlier in the same process, over an unchanged watch set.
fn fresh_startup_round() -> RoundPlan {
    round_plan(
        /* first_round */ true,
        /* startup_headers_done */ true,
        /* startup_mempool_age */ Some(Duration::from_secs(5)),
        /* announced */ None, // no peer announced above the stored tip
        /* stored */ 1_473_963,
        /* watch_changed */ false,
    )
}

/// (a) The first round after a completed startup runs NEITHER a header pass
/// (the startup's audit slice already ran) NOR a mempool step (the startup
/// settled it seconds earlier). On main the first round forced both — this is
/// the assertion that fails there.
#[test]
fn first_round_after_startup_runs_no_header_pass_and_no_mempool() {
    let plan = fresh_startup_round();
    assert!(!plan.header_pass, "the startup already ran the header pass");
    assert!(
        !plan.mempool_step,
        "the startup already settled the mempool < 30 s ago"
    );
}

/// (b) A higher ANNOUNCED tip in that same first round still runs the pass
/// (detection is unchanged — an advance fires on any announced tip above the
/// stored one), while the still-fresh, still-unchanged mempool stays skipped.
#[test]
fn first_round_with_a_higher_announced_tip_still_runs_the_pass() {
    let plan = round_plan(
        true,
        true,
        Some(Duration::from_secs(5)),
        /* announced */ Some(1_473_964), // above the stored tip
        1_473_963,
        false,
    );
    assert!(
        plan.header_pass,
        "an announced tip above stored forces the pass"
    );
    assert!(!plan.mempool_step, "the mempool is still fresh + unchanged");
}

/// (c) A pump with no completed startup pass before it keeps today's forced
/// first pass (a fresh mesh verifies its tip once) and runs its mempool step
/// (there is no startup settle to reuse).
#[test]
fn a_pump_with_no_startup_before_it_still_forces_its_pass() {
    let plan = round_plan(
        true, /* startup_headers_done */ false,
        /* startup_mempool_age */
        None, // the startup had no mempool phase before the pump
        None, 1_473_963, false,
    );
    assert!(
        plan.header_pass,
        "a fresh mesh with no startup pass verifies its tip once"
    );
    assert!(
        plan.mempool_step,
        "no startup settle to reuse — the step runs"
    );
}

/// (d) A round after the 30 s window runs the mempool step: the startup's
/// settle is stale, so the first round settles as today (the header pass is
/// still skipped for a quiet round).
#[test]
fn a_round_after_the_mempool_window_runs_the_mempool_step() {
    let plan = round_plan(
        true,
        true,
        /* startup_mempool_age */
        Some(Duration::from_secs(31)), // older than the window
        None,
        1_473_963,
        false,
    );
    assert!(
        !plan.header_pass,
        "a quiet first round after a completed startup pass"
    );
    assert!(
        plan.mempool_step,
        "the settle is stale (> 30 s) — the step runs"
    );
}

/// (e) A grown watch set runs the mempool step in the FIRST round even when
/// the startup settle is still fresh: a new address opened by `extend_watch`
/// must have its mempool fetched again.
#[test]
fn a_grown_watch_set_runs_the_mempool_in_the_first_round() {
    let plan = round_plan(
        true,
        true,
        Some(Duration::from_secs(5)), // the settle is still fresh
        None,
        1_473_963,
        /* watch_changed */ true, // extend_watch grew the set after startup
    );
    assert!(!plan.header_pass, "still a quiet first round");
    assert!(plan.mempool_step, "the grown watch set must settle again");
}

/// "The next round runs it as today": the reuse is FIRST-round-only. Every
/// non-first round runs the mempool step unconditionally (even over a fresh
/// startup settle) and advances only on a higher announced tip.
#[test]
fn rounds_after_the_first_run_every_step_as_today() {
    for age in [
        None,
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(29)),
    ] {
        let quiet = round_plan(false, true, age, None, 1_473_963, false);
        assert!(
            !quiet.header_pass,
            "a quiet non-first round does not advance"
        );
        assert!(
            quiet.mempool_step,
            "a non-first round always runs the mempool step"
        );

        let new_tip = round_plan(false, true, age, Some(1_473_964), 1_473_963, false);
        assert!(new_tip.header_pass, "a higher announced tip still advances");
    }
}

/// An announced tip at or BELOW the stored one never advances a first round
/// (only a strictly HIGHER announced tip does).
#[test]
fn an_announced_tip_at_or_below_stored_does_not_advance_on_the_first_round() {
    for announced in [Some(1_473_963), Some(1_473_962), None] {
        let plan = round_plan(
            true,
            true,
            Some(Duration::from_secs(5)),
            announced,
            1_473_963,
            false,
        );
        assert!(
            !plan.header_pass,
            "announced {announced:?} is not above the stored tip"
        );
    }
}

/// The window is strictly "less than 30 s": just under is skipped, exactly at
/// the boundary is not (so the step runs).
#[test]
fn the_mempool_reuse_window_is_strictly_less_than_30s() {
    assert!(
        !round_plan(
            true,
            true,
            Some(Duration::from_secs(29)),
            None,
            1_473_963,
            false
        )
        .mempool_step,
        "29 s is inside the window — the step is skipped"
    );
    assert!(
        round_plan(
            true,
            true,
            Some(Duration::from_secs(30)),
            None,
            1_473_963,
            false
        )
        .mempool_step,
        "exactly 30 s is not 'less than 30 s' — the step runs"
    );
}

/// The product path as a count (docs/perf/P6-NEWWALLET.md §2): the startup
/// runs its own header pass + mempool settle, then `rl-cli sync` runs ONE
/// steady round before it exits. Counting the steps that round runs, it now
/// reuses the startup's work — zero second audit slices, zero second ~10 s
/// settles — where main counted one of each.
#[test]
fn the_product_path_counts_no_redundant_second_pass_or_settle() {
    let mut header_passes = 0u32;
    let mut mempool_steps = 0u32;

    // The single steady round `rl-cli sync` runs after the startup.
    let first = fresh_startup_round();
    header_passes += u32::from(first.header_pass);
    mempool_steps += u32::from(first.mempool_step);

    assert_eq!(header_passes, 0, "no second audit slice (row 10)");
    assert_eq!(mempool_steps, 0, "no second mempool settle (row 11)");
}
