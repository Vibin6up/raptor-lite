//! Coin selection tests (P3-B2; PLAN §6.5, spec 12 §3.12).
//!
//! Directed: fee presets and the min-relay floor; the P2PKH size formula
//! (148/34/10) and dust = 546 sat at 3,000 sat/kB; exact match (no change);
//! largest-first ordering; change ≥ dust kept with the caller's index;
//! sub-dust change dropped into the fee; insufficient funds reporting
//! `{required, available}` over spendable coins only; every exclusion
//! (`Asset`, `FutureLocked`, `Immature`, `Frozen`, `Unverified`); change
//! disabled with an unabsorbable overshoot; fee included (P6-M4b): the
//! typed total is what leaves the wallet — exact match at `total` (not
//! `total + fee`), change path with `inputs − change == total`, sub-dust
//! surplus refused as a shortfall.
//!
//! Properties (proptest): excluded coins are never selected; inputs always
//! cover `target + fee`; change is either ≥ dust or absent; branch-and-bound
//! finds an exact match whenever one exists among ≤ 20 coins; the fee is
//! within ±1 sat/B of the rate.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use proptest::prelude::*;
use rl_primitives::tx::{OutPoint, Txid};
use rl_wallet::coinselect::{
    Coin, DUST_P2PKH, FeeRate, INPUT_SIZE_P2PKH, OUTPUT_SIZE_P2PKH, SelectError, TX_OVERHEAD,
    fee_for_size, p2pkh_tx_size, select, select_fee_included,
};
use rl_wallet::ledger::{
    FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus, UtxoView,
};

/// One coin: distinct txid per index, vout 0.
fn coin(i: u8, amount: u64, status: TxStatus, flags: u32) -> Coin {
    Coin {
        outpoint: OutPoint {
            txid: Txid::from_stored([i; 32]),
            vout: 0,
        },
        amount_sat: amount,
        status,
        flags,
        input_size: rl_wallet::coinselect::INPUT_SIZE_P2PKH,
    }
}

/// The three rates the property tests sweep: 1, 2 and 5 sat/vB (P6-V06:
/// the presets are Minimum 1 and Priority 2; 5 stays as a custom rate so
/// the sweep keeps its range).
fn rates() -> [FeeRate; 3] {
    [
        FeeRate::MINIMUM,
        FeeRate::PRIORITY,
        FeeRate::custom(5_000).unwrap(),
    ]
}

// ── fees and sizes ──────────────────────────────────────────────────────────

#[test]
fn fee_presets_and_min_relay_floor() {
    // P6-V06 (finding 004, the owner, 11-22): Minimum = the min relay floor,
    // Priority = double it.
    assert_eq!(FeeRate::MINIMUM.sat_per_kb(), FeeRate::MIN_RELAY);
    assert_eq!(FeeRate::MINIMUM.sat_per_kb(), 1_000);
    assert_eq!(FeeRate::PRIORITY.sat_per_kb(), 2_000);
    // The one definition of the sat/vB range (finding 068 item 2).
    assert_eq!(FeeRate::MIN_SAT_PER_VB, 1);
    assert_eq!(FeeRate::MAX_SAT_PER_VB, 1_000);
    assert_eq!(
        u64::from(FeeRate::MAX_SAT_PER_VB) * 1_000,
        FeeRate::MAX_CUSTOM
    );
    assert_eq!(FeeRate::MIN_RELAY, 1_000);
    assert_eq!(FeeRate::DUST_RELAY, 3_000);

    assert!(matches!(
        FeeRate::custom(999),
        Err(SelectError::FeeBelowMinRelay {
            sat_per_kb: 999,
            min_relay: 1_000
        })
    ));
    assert_eq!(FeeRate::custom(1_000).unwrap(), FeeRate::MINIMUM);
    assert_eq!(FeeRate::custom(7_500).unwrap().sat_per_kb(), 7_500);
}

/// P6-V06 (finding 004, the owner, 11-22): Priority is exactly double the
/// min relay floor (2 sat/vB), so "double the minimum" holds if the floor
/// ever moves.
#[test]
fn priority_is_double_the_min_relay_floor() {
    assert_eq!(FeeRate::PRIORITY.sat_per_kb(), 2 * FeeRate::MIN_RELAY);
}

/// P6-V06: `select_all` spends exactly the coins it is given, in the given
/// order — never one more or one less — and re-prices the fee and the
/// change at the new rate. Short of the target plus fee, or holding an
/// excluded coin, it refuses instead of picking other coins.
#[test]
fn select_all_spends_exactly_the_given_coins_in_order() {
    use rl_wallet::coinselect::select_all;
    // A small coin first, then a big one: largest-first would reorder,
    // and BnB/largest-first alone would take only the big coin.
    let given = vec![
        coin(1, 30_000, TxStatus::Confirmed, 0),
        coin(2, 500_000, TxStatus::Confirmed, 0),
    ];
    let at1 = select_all(&given, 100_000, FeeRate::MINIMUM, Some(4)).unwrap();
    let at2 = select_all(&given, 100_000, FeeRate::PRIORITY, Some(4)).unwrap();
    for sel in [&at1, &at2] {
        let ops: Vec<_> = sel.coins.iter().map(|c| c.outpoint).collect();
        assert_eq!(ops, vec![given[0].outpoint, given[1].outpoint]);
        assert_eq!(sel.inputs_sat, 530_000);
        assert_eq!(sel.change_index, Some(4));
        assert_eq!(sel.inputs_sat, 100_000 + sel.fee_sat + sel.change_sat);
    }
    // 2 in, 2 out = 374 B: 374 sat at 1 sat/vB, 748 at 2 — only the fee
    // and the change move.
    assert_eq!((at1.size_bytes, at1.fee_sat), (374, 374));
    assert_eq!((at2.size_bytes, at2.fee_sat), (374, 748));
    assert_eq!(at1.change_sat - at2.change_sat, 374);

    // Short: no other coin is pulled in.
    assert!(matches!(
        select_all(&given, 529_700, FeeRate::PRIORITY, Some(4)),
        Err(SelectError::InsufficientFunds { .. })
    ));
    // An excluded coin among them: refused, never silently dropped.
    let mut frozen = given.clone();
    frozen[0].flags |= FLAG_FROZEN;
    assert!(matches!(
        select_all(&frozen, 100_000, FeeRate::PRIORITY, Some(4)),
        Err(SelectError::InsufficientFunds { .. })
    ));
    assert!(select_all(&[], 1_000, FeeRate::PRIORITY, Some(4)).is_err());
}

#[test]
fn size_formula_and_dust_is_546() {
    // 148 per input, 34 per output, 10 overhead (PLAN §6.5).
    assert_eq!(p2pkh_tx_size(0, 0), TX_OVERHEAD);
    assert_eq!(p2pkh_tx_size(1, 1), 192);
    assert_eq!(p2pkh_tx_size(1, 2), 226);
    assert_eq!(p2pkh_tx_size(2, 2), 374);
    assert_eq!(p2pkh_tx_size(3, 1), 488);

    // The card truth: dust for P2PKH at 3,000 sat/kB is 546 sat.
    assert_eq!(DUST_P2PKH, 546);
    assert_eq!(
        DUST_P2PKH,
        ((INPUT_SIZE_P2PKH + OUTPUT_SIZE_P2PKH) as u64) * FeeRate::DUST_RELAY / 1_000
    );

    // fee = size × rate ÷ 1,000 (truncated).
    assert_eq!(fee_for_size(FeeRate::MINIMUM, 192), 192);
    assert_eq!(fee_for_size(FeeRate::PRIORITY, 192), 384);
    assert_eq!(fee_for_size(FeeRate::custom(5_000).unwrap(), 192), 960);
}

// ── exclusions ──────────────────────────────────────────────────────────────

#[test]
fn every_exclusion_is_respected() {
    let target = 100_000u64;
    // Each excluded coin alone cannot fund the payment (it is smaller than
    // target + fee), so a selection must either be impossible or use a
    // spendable coin — never the excluded one.
    let excluded: Vec<Coin> = vec![
        coin(1, 90_000, TxStatus::Confirmed, FLAG_ASSET),
        coin(2, 90_000, TxStatus::Confirmed, FLAG_FUTURE_LOCKED),
        coin(3, 90_000, TxStatus::Confirmed, FLAG_IMMATURE),
        coin(4, 90_000, TxStatus::Confirmed, FLAG_FROZEN),
        coin(5, 90_000, TxStatus::Unverified, 0),
        // Terminal states are never spendable either.
        coin(6, 90_000, TxStatus::Conflicted, 0),
        coin(7, 90_000, TxStatus::Dropped, 0),
    ];
    for c in &excluded {
        assert!(!c.is_spendable(), "{c:?} must be excluded");
    }

    // A spendable coin funds it: the selection uses it and only it.
    let good = coin(8, 200_000, TxStatus::Confirmed, 0);
    let sel = select(
        std::slice::from_ref(&good),
        target,
        FeeRate::PRIORITY,
        Some(0),
    )
    .unwrap();
    assert_eq!(sel.coins, vec![good.clone()]);

    // Excluded coins cannot fund even if they would cover the amount: the
    // error reports only the spendable side (none here). With change
    // allowed, the shortfall is reported at the one-output requirement —
    // 100_000 + fee(44 B) @ PRIORITY = 100_088.
    let sel = select(&excluded, target, FeeRate::PRIORITY, Some(0)).unwrap_err();
    assert_eq!(
        sel,
        SelectError::InsufficientFunds {
            required: 100_088,
            available: 0,
        }
    );

    // Mixed: spendable coins fund; excluded ones never appear.
    let mut mixed: Vec<Coin> = excluded;
    mixed.push(good.clone());
    let sel = select(&mixed, target, FeeRate::PRIORITY, Some(0)).unwrap();
    assert_eq!(sel.coins, vec![good]);
}

// ── selection shapes ────────────────────────────────────────────────────────

#[test]
fn exact_match_selects_no_change() {
    // target + fee(1 input, 1 output) @ PRIORITY = 100_000 + 384.
    let coin = coin(1, 100_384, TxStatus::Confirmed, 0);
    let sel = select(&[coin], 100_000, FeeRate::PRIORITY, Some(5)).unwrap();
    assert_eq!(sel.inputs_sat, 100_384);
    assert_eq!(sel.fee_sat, 384);
    assert_eq!(sel.size_bytes, 192);
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.change_index, None);
    assert_eq!(sel.dropped_change_sat, 0);
    assert_eq!(sel.actual_fee(100_000), 384);
    assert_eq!(sel.n_outputs(), 1);
}

#[test]
fn change_above_dust_kept_with_caller_index() {
    // 1 input @ PRIORITY: fee(1,2) = 452. Surplus 100_500 − 100_000 − 452
    // = 48… below dust; pick a coin that overshoots by ≥ 546: surplus
    // = 200_000 − 100_000 − 452 = 99_548 ≥ dust.
    let big = coin(1, 200_000, TxStatus::Confirmed, 0);
    let sel = select(&[big], 100_000, FeeRate::PRIORITY, Some(7)).unwrap();
    assert_eq!(sel.change_sat, 99_548);
    assert_eq!(sel.change_index, Some(7));
    assert_eq!(sel.fee_sat, 452);
    assert_eq!(sel.size_bytes, 226);
    assert_eq!(sel.actual_fee(100_000), 452);
    assert_eq!(sel.n_outputs(), 2);
}

#[test]
fn sub_dust_change_is_dropped_into_the_fee() {
    // 1 input @ PRIORITY with a change output: req = 100_000 + fee(226 B)
    // = 100_452. Coin 100_472 → change 20 < 546 → dropped into the fee.
    // P6-V37 (finding 029 item 4): the number is what the miner gets
    // beyond the quoted one-output fee — the 20 plus the suppressed
    // output's 68 sat.
    let c = coin(1, 100_472, TxStatus::Confirmed, 0);
    let sel = select(&[c], 100_000, FeeRate::PRIORITY, Some(7)).unwrap();
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.change_index, None);
    assert_eq!(sel.dropped_change_sat, 88);
    assert_eq!(
        sel.dropped_change_sat,
        sel.actual_fee(100_000) - sel.fee_sat
    );
    assert_eq!(sel.fee_sat, 384); // the 1-output estimate the tx gets
    assert_eq!(sel.size_bytes, 192);
    // The tx actually pays the estimate plus the suppressed output slot
    // plus the dropped surplus.
    assert_eq!(sel.actual_fee(100_000), 472);
    assert!(sel.actual_fee(100_000) > sel.fee_sat);
    assert_eq!(sel.n_outputs(), 1);
}

// ── fee included (P6-M4b): `total` is the total sent, fee out of the
//    recipient output; `inputs − change == total` always ───────────────────

#[test]
fn fee_included_exact_match_no_change() {
    // A single coin of exactly the typed total: the no-change case needs
    // inputs == total (the fee rides entirely on the recipient output —
    // note the SAME input FAILS a plain send: `select` requires
    // total + fee = 100_384 and reports InsufficientFunds).
    let c = coin(1, 100_000, TxStatus::Confirmed, 0);
    assert!(matches!(
        select(
            std::slice::from_ref(&c),
            100_000,
            FeeRate::PRIORITY,
            Some(7)
        ),
        Err(SelectError::InsufficientFunds { .. })
    ));
    let sel = select_fee_included(&[c], 100_000, FeeRate::PRIORITY, Some(7)).unwrap();
    assert_eq!(sel.inputs_sat, 100_000);
    assert_eq!(sel.fee_sat, 384); // fee(1 in, 1 out) @ PRIORITY
    assert_eq!(sel.size_bytes, 192);
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.change_index, None);
    assert_eq!(sel.dropped_change_sat, 0);
    // The round number leaves the wallet; the recipient gets total − fee
    // (99_616 ≥ dust), and the miner gets exactly the sized fee.
    assert_eq!(sel.inputs_sat - sel.change_sat, 100_000);
    let payment = 100_000 - sel.fee_sat;
    assert!(payment >= DUST_P2PKH);
    assert_eq!(sel.actual_fee(payment), sel.fee_sat);
    assert_eq!(sel.n_outputs(), 1);
}

#[test]
fn fee_included_with_change_exactly_total_leaves() {
    // Overshoot of 100_000 → change output; the typed total still leaves
    // exactly (inputs − change == total), fee sized for the two-output tx.
    let big = coin(1, 200_000, TxStatus::Confirmed, 0);
    let sel = select_fee_included(&[big], 100_000, FeeRate::PRIORITY, Some(7)).unwrap();
    assert_eq!(sel.inputs_sat, 200_000);
    assert_eq!(sel.change_sat, 100_000);
    assert_eq!(sel.change_index, Some(7));
    assert_eq!(sel.fee_sat, 452); // fee(1 in, 2 out) @ PRIORITY
    assert_eq!(sel.size_bytes, 226);
    assert_eq!(sel.dropped_change_sat, 0);
    assert_eq!(sel.inputs_sat - sel.change_sat, 100_000);
    let payment = 100_000 - sel.fee_sat;
    assert_eq!(sel.actual_fee(payment), sel.fee_sat);
    assert_eq!(sel.n_outputs(), 2);
}

#[test]
fn fee_included_sub_dust_surplus_is_a_shortfall() {
    // Surplus 472 < dust: unlike plain `select` (which drops it into the
    // fee, changing what leaves the wallet), fee-included refuses — a
    // sub-dust change output is illegal, and absorbing it would make
    // total + 472 leave instead of total.
    let c = coin(1, 100_472, TxStatus::Confirmed, 0);
    assert_eq!(
        select_fee_included(&[c], 100_000, FeeRate::PRIORITY, Some(7)),
        Err(SelectError::InsufficientFunds {
            required: 100_000 + DUST_P2PKH,
            available: 100_472,
        })
    );
}

#[test]
fn fee_included_two_coins_change_path() {
    // 100_400 alone: surplus 400 < dust → keep taking; +500 → surplus 900
    // ≥ dust → change path with two inputs.
    let a = coin(1, 100_400, TxStatus::Confirmed, 0);
    let b = coin(2, 500, TxStatus::Confirmed, 0);
    let sel = select_fee_included(&[a, b], 100_000, FeeRate::PRIORITY, Some(3)).unwrap();
    assert_eq!(sel.inputs_sat, 100_900);
    assert_eq!(sel.change_sat, 900);
    assert_eq!(sel.change_index, Some(3));
    assert_eq!(sel.fee_sat, 748); // fee(2 in, 2 out) @ PRIORITY
    assert_eq!(sel.size_bytes, 374);
    assert_eq!(sel.inputs_sat - sel.change_sat, 100_000);
    let payment = 100_000 - sel.fee_sat;
    assert_eq!(sel.actual_fee(payment), sel.fee_sat);
    assert_eq!(sel.n_outputs(), 2);
}

#[test]
fn fee_included_insufficient_funds() {
    // Spendable 30_000 (a frozen 100_000 never counts) vs total 250_000:
    // no exact match, no legal change → shortfall at total + dust.
    let small = coin(1, 10_000, TxStatus::Confirmed, 0);
    let mid = coin(2, 20_000, TxStatus::Confirmed, 0);
    let frozen = coin(3, 100_000, TxStatus::Unverified, 0);
    assert_eq!(
        select_fee_included(&[small, mid, frozen], 250_000, FeeRate::PRIORITY, Some(7)),
        Err(SelectError::InsufficientFunds {
            required: 250_000 + DUST_P2PKH,
            available: 30_000,
        })
    );
}

#[test]
fn fee_included_no_change_address_refuses_overshoot() {
    // Change disabled: only an exact match can succeed; the surplus of a
    // non-exact selection has nowhere to go (absorbing it would make more
    // than the typed total leave the wallet).
    let big = coin(1, 200_000, TxStatus::Confirmed, 0);
    assert_eq!(
        select_fee_included(&[big], 100_000, FeeRate::PRIORITY, None),
        Err(SelectError::OvershootWithoutChange {
            excess_sat: 100_000
        })
    );
}

#[test]
fn fee_included_no_change_address_exact_match_ok() {
    // The exact-match path needs no change address at all.
    let c = coin(1, 100_000, TxStatus::Confirmed, 0);
    let sel = select_fee_included(&[c], 100_000, FeeRate::PRIORITY, None).unwrap();
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.fee_sat, 384);
    assert_eq!(sel.inputs_sat, 100_000);
}

#[test]
fn fee_included_exact_match_preferred_over_change() {
    // An exact single-coin match wins over the larger two-output fee.
    let exact = coin(1, 100_000, TxStatus::Confirmed, 0);
    let a = coin(2, 50_000, TxStatus::Confirmed, 0);
    let b = coin(3, 50_000, TxStatus::Confirmed, 0);
    let sel = select_fee_included(&[exact, a, b], 100_000, FeeRate::PRIORITY, Some(7)).unwrap();
    assert_eq!(sel.inputs_sat, 100_000);
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.fee_sat, 384); // not the two-output 452/748
    assert_eq!(sel.n_outputs(), 1);
}

#[test]
fn largest_first_orders_inputs_descending() {
    let coins = vec![
        coin(1, 1_000, TxStatus::Confirmed, 0),
        coin(2, 500_000, TxStatus::Confirmed, 0),
        coin(3, 200_000, TxStatus::Confirmed, 0),
        coin(4, 300_000, TxStatus::Confirmed, 0),
    ];
    // No exact match exists (checked below by the result shape): the
    // fallback takes 500k, then 300k — the smallest covering set
    // (800_000 ≥ 700_000 + fee(2 inputs) 748).
    let sel = select(&coins, 700_000, FeeRate::PRIORITY, Some(0)).expect("enough funds");
    assert_eq!(
        sel.coins.iter().map(|c| c.amount_sat).collect::<Vec<_>>(),
        vec![500_000, 300_000]
    );
    // Surplus = 800_000 − 700_000 − 748.
    assert_eq!(sel.change_sat, 99_252);
    assert!(sel.change_sat >= DUST_P2PKH);
}

#[test]
fn insufficient_funds_reports_required_and_available() {
    let spendable: Vec<Coin> = vec![
        coin(1, 10_000, TxStatus::Confirmed, 0),
        coin(2, 20_000, TxStatus::Pending, 0),
    ];
    let frozen = coin(3, 100_000, TxStatus::Confirmed, FLAG_FROZEN);
    let target = 250_000u64;
    let err = select(
        &[spendable[0].clone(), spendable[1].clone(), frozen],
        target,
        FeeRate::PRIORITY,
        Some(0),
    )
    .unwrap_err();
    // required = target + fee for spending every SPENDABLE coin (2 inputs,
    // 1 output — the one-output requirement, the minimum); available counts
    // the frozen coin's 100k NOT.
    let required = target + fee_for_size(FeeRate::PRIORITY, p2pkh_tx_size(2, 1));
    assert_eq!(required, 250_680);
    assert_eq!(
        err,
        SelectError::InsufficientFunds {
            required,
            available: 30_000
        }
    );
}

#[test]
fn change_disabled_overshoot_is_rejected() {
    // Overshoot 200_000 − 100_000 − fee(1,1)=384 = 99_616 ≥ dust, and no
    // exact subset exists → refused when change is disabled.
    let big = coin(1, 200_000, TxStatus::Confirmed, 0);
    let err = select(&[big], 100_000, FeeRate::PRIORITY, None).unwrap_err();
    assert_eq!(
        err,
        SelectError::OvershootWithoutChange { excess_sat: 99_616 }
    );

    // …but a sub-dust overshoot is fine without a change address: it is
    // simply absorbed into the fee. req = 100_000 + fee(192 B) = 100_384;
    // coin 100_404 → surplus 20 < 546.
    let sub = coin(2, 100_404, TxStatus::Confirmed, 0);
    let sel = select(&[sub], 100_000, FeeRate::PRIORITY, None).unwrap();
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.dropped_change_sat, 20);

    // And an exact match needs no change address at all.
    let exact = coin(3, 100_384, TxStatus::Confirmed, 0);
    let sel = select(&[exact], 100_000, FeeRate::PRIORITY, None).unwrap();
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.dropped_change_sat, 0);
}

#[test]
fn change_allowed_falls_back_to_no_change() {
    // P3-B2-R finding 1: the two-output requirement (2 inputs, 2 outputs
    // @ PRIORITY) is 100_000 + 748 = 100_748 > total 100_500, but with
    // change allowed the wallet must still pay: the smallest largest-first
    // prefix covering the one-output requirement (100_000 + 384 = 100_384 ≤
    // 100_400), no change output, surplus 16 dropped into the fee.
    let coins = [
        coin(1, 100_400, TxStatus::Confirmed, 0),
        coin(2, 100, TxStatus::Confirmed, 0),
    ];
    let sel = select(&coins, 100_000, FeeRate::PRIORITY, Some(0)).unwrap();
    assert_eq!(sel.inputs_sat, 100_400);
    assert_eq!(sel.fee_sat, 384);
    assert_eq!(sel.size_bytes, 192);
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.change_index, None);
    assert_eq!(sel.dropped_change_sat, 16);
    assert_eq!(sel.n_outputs(), 1);
    assert_eq!(sel.coins, vec![coins[0].clone()]);
}

#[test]
fn no_change_fallback_at_high_custom_rate() {
    // At 20_000 sat/kB the two-output requirement (226 B → 4_520) is
    // 104_520 > 104_440; the one-output requirement (192 B → 3_840) is
    // 103_840 ≤ 104_440. The surplus 600 is ≥ dust, but a plain retry with
    // `change = None` would wrongly refuse with OvershootWithoutChange —
    // change was allowed, so the surplus simply drops into the fee.
    let big = coin(1, 104_440, TxStatus::Confirmed, 0);
    let sel = select(&[big], 100_000, FeeRate::custom(20_000).unwrap(), Some(0)).unwrap();
    assert_eq!(sel.fee_sat, 3_840);
    assert_eq!(sel.size_bytes, 192);
    assert_eq!(sel.change_sat, 0);
    assert_eq!(sel.change_index, None);
    assert_eq!(sel.dropped_change_sat, 600);
    assert_eq!(sel.n_outputs(), 1);
}

#[test]
fn coin_from_utxo_view_lifts_ledger_row() {
    let view = UtxoView {
        txid: Txid::from_stored([9; 32]),
        vout: 2,
        address: "RTest".to_string(),
        amount_sat: 12_345,
        status: TxStatus::Confirmed,
        height: Some(100),
        is_coinbase: false,
        spent_by: None,
        flags: FLAG_FROZEN,
        asset_id: None,
        asset_amount: None,
        asset_unique_id: None,
    };
    let c: Coin = (&view).into();
    assert_eq!(c.outpoint.txid, Txid::from_stored([9; 32]));
    assert_eq!(c.outpoint.vout, 2);
    assert_eq!(c.amount_sat, 12_345);
    assert_eq!(c.status, TxStatus::Confirmed);
    assert_eq!(c.flags, FLAG_FROZEN);
    assert!(!c.is_spendable());
}

#[test]
fn selection_is_deterministic() {
    let coins: Vec<Coin> = (0u8..10)
        .map(|i| {
            coin(
                i,
                10_000 + (i as u64).wrapping_mul(7_777),
                TxStatus::Final,
                0,
            )
        })
        .collect();
    let a = select(&coins, 55_000, FeeRate::custom(5_000).unwrap(), Some(1)).unwrap();
    let b = select(&coins, 55_000, FeeRate::custom(5_000).unwrap(), Some(1)).unwrap();
    assert_eq!(a, b);
}

// ── properties ──────────────────────────────────────────────────────────────

proptest! {
    // Properties 1–3: never an excluded coin; inputs ≥ target + fee;
    // change either ≥ dust or absent (and the index tracks it).
    #[test]
    fn selection_invariants(
        specs in prop::collection::vec((1_000u32..300_000, 0u32..16, 0u8..7), 0..12),
        target in 10_000u64..1_000_000u64,
        rate_ix in 0usize..3,
    ) {
        let statuses = [
            TxStatus::Unverified, TxStatus::Pending, TxStatus::Instant,
            TxStatus::Confirmed, TxStatus::Final, TxStatus::Conflicted,
            TxStatus::Dropped,
        ];
        let rate = rates()[rate_ix];
        let coins: Vec<Coin> = specs.iter().enumerate().map(|(i, (amt, fl, st))| {
            coin(i as u8, *amt as u64, statuses[*st as usize], *fl)
        }).collect();

        match select(&coins, target, rate, Some(7)) {
            Err(SelectError::InsufficientFunds { required, available }) => {
                let avail: u64 = coins.iter()
                    .filter(|c| c.is_spendable())
                    .map(|c| c.amount_sat)
                    .sum();
                assert_eq!(available, avail, "available counts spendable only");
                assert!(required >= target);
            }
            Err(e) => panic!("unexpected error: {e:?}"),
            Ok(sel) => {
                assert!(!sel.coins.is_empty());
                // 1) never an excluded coin.
                for c in &sel.coins {
                    prop_assert!(c.is_spendable(), "selected an excluded coin: {c:?}");
                }
                // 2) inputs ≥ target + fee.
                assert!(sel.inputs_sat >= target + sel.fee_sat);
                // 3) change ≥ dust or absent.
                prop_assert!(sel.change_sat == 0 || sel.change_sat >= DUST_P2PKH);
                prop_assert_eq!(sel.change_index, (sel.change_sat > 0).then_some(7));
                // Consistency: inputs are the sum of the selected coins,
                // no coin twice, and the actual fee never underpays the
                // estimate.
                prop_assert_eq!(
                    sel.inputs_sat,
                    sel.coins.iter().map(|c| c.amount_sat).sum::<u64>()
                );
                let mut pts: Vec<_> = sel.coins.iter()
                    .map(|c| (c.outpoint.txid, c.outpoint.vout))
                    .collect();
                pts.sort();
                pts.dedup();
                prop_assert_eq!(pts.len(), sel.coins.len());
                prop_assert!(sel.actual_fee(target) >= sel.fee_sat);
            }
        }
    }

    // Property 4: branch-and-bound finds an exact match whenever one exists
    // among ≤ 20 coins. Change disabled: with change allowed a cheaper
    // largest-first pick with change now wins over a costlier exact match
    // (P6-V37, Addendum-1 A rule 2; `coinselect_edges` covers that side).
    #[test]
    fn exact_match_found_among_at_most_20_coins(
        specs in prop::collection::vec((100_000u64..1_000_000u64, any::<bool>()), 1..=20),
        rate_ix in 0usize..3,
    ) {
        let rate = rates()[rate_ix];
        prop_assume!(specs.iter().any(|(_, picked)| *picked));

        let coins: Vec<Coin> = specs.iter().enumerate()
            .map(|(i, (amt, _))| coin(i as u8, *amt, TxStatus::Confirmed, 0))
            .collect();
        let k = specs.iter().filter(|(_, picked)| *picked).count();
        let picked_sum: u64 = specs.iter()
            .filter(|(_, picked)| *picked)
            .map(|(amt, _)| *amt)
            .sum();
        let target = picked_sum - fee_for_size(rate, p2pkh_tx_size(k, 1));

        let sel = select(&coins, target, rate, None)
            .unwrap_or_else(|e| panic!("an exact match exists; got {e:?}"));
        // An exact match was found: no change, nothing dropped, inputs hit
        // target + fee exactly.
        prop_assert_eq!(sel.change_sat, 0);
        prop_assert_eq!(sel.dropped_change_sat, 0);
        prop_assert_eq!(sel.inputs_sat, target + sel.fee_sat);
    }

    // Property 5: the fee is within ±1 sat/B of the rate (it matches the
    // size formula exactly — truncated division loses < 1 sat/B).
    #[test]
    fn fee_within_one_sat_per_byte(
        specs in prop::collection::vec(1_000u64..500_000u64, 1..15),
        target in 10_000u64..500_000u64,
        rate_ix in 0usize..3,
    ) {
        let rate = rates()[rate_ix];
        let coins: Vec<Coin> = specs.iter().enumerate()
            .map(|(i, amt)| coin(i as u8, *amt, TxStatus::Confirmed, 0))
            .collect();
        if let Ok(sel) = select(&coins, target, rate, Some(0)) {
            let ideal = (sel.size_bytes as u128) * (rate.sat_per_kb() as u128) / 1_000;
            let fee = sel.fee_sat as u128;
            prop_assert!(fee <= ideal);
            prop_assert!(ideal - fee < sel.size_bytes as u128,
                "fee {fee} off by ≥ 1 sat/B (ideal {ideal})");
            // The stated conversion is exact for a given size.
            prop_assert_eq!(sel.fee_sat, fee_for_size(rate, sel.size_bytes));
        }
    }

    // Property 6: change allowed never fails what the changeless run pays.
    // At each preset and at 20,000 sat/kB — well past the point where the
    // no-change fallback's surplus can reach dust — whenever
    // `select(.., None)` is Ok, `select(.., Some(0))` is Ok for the same
    // coins and target.
    #[test]
    fn change_allowed_never_worse_than_changeless(
        specs in prop::collection::vec(1_000u64..300_000u64, 0..12),
        target in 10_000u64..1_000_000u64,
        rate_ix in 0usize..4,
    ) {
        let rates = [
            FeeRate::MINIMUM,
            FeeRate::PRIORITY,
            FeeRate::custom(5_000).unwrap(),
            FeeRate::custom(20_000).unwrap(),
        ];
        let rate = rates[rate_ix];
        let coins: Vec<Coin> = specs.iter().enumerate()
            .map(|(i, amt)| coin(i as u8, *amt, TxStatus::Confirmed, 0))
            .collect();
        if select(&coins, target, rate, None).is_ok() {
            let sel = select(&coins, target, rate, Some(0))
                .unwrap_or_else(|e| panic!("change allowed must not fail: {e:?}"));
            // Whatever path took it, the selection still covers the bill.
            prop_assert!(sel.inputs_sat >= target + sel.fee_sat);
            prop_assert_eq!(sel.change_index, (sel.change_sat > 0).then_some(0));
        }
    }
}

// ── P6-V03 (findings 025, 026a, 029a): real input sizes, the 100,000-byte
// limit, the compact-size prefixes, the three-way branch-and-bound ────────

mod v03 {
    use super::*;
    use rl_primitives::encoding::{Encodable, Encoder};
    use rl_primitives::tx::{RawTx, TxIn, TxOut};
    use rl_wallet::coinselect::{
        INPUT_SIZE_P2PKH_UNCOMPRESSED, MAX_STANDARD_TX_SIZE, coins_tx_size, compact_prefix_len,
        select_future, tx_size,
    };

    /// A coin with a distinct txid for up to 2^32 coins and a chosen input
    /// size (148 compressed, 180 uncompressed).
    fn coin_n(i: u32, amount: u64, input_size: usize) -> Coin {
        let mut id = [0u8; 32];
        id[..4].copy_from_slice(&i.to_le_bytes());
        id[31] = 0xC3;
        Coin {
            outpoint: OutPoint {
                txid: Txid::from_stored(id),
                vout: 0,
            },
            amount_sat: amount,
            status: TxStatus::Confirmed,
            flags: 0,
            input_size,
        }
    }

    /// The serialized length of a P2PKH tx with one input per entry of
    /// `script_sig_lens` (107 = 72-byte sig push + 33-byte key push; 139
    /// with a 65-byte key) and `n_out` 25-byte P2PKH outputs.
    fn serialized_len(script_sig_lens: &[usize], n_out: usize) -> usize {
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: script_sig_lens
                .iter()
                .enumerate()
                .map(|(i, &len)| TxIn {
                    prev_out: OutPoint {
                        txid: Txid::from_stored([7; 32]),
                        vout: i as u32,
                    },
                    script_sig: vec![0x51; len],
                    sequence: 0xFFFF_FFFF,
                })
                .collect(),
            outputs: (0..n_out)
                .map(|_| TxOut {
                    value: 1_000,
                    script: vec![0x76; 25],
                })
                .collect(),
            nlocktime: 0,
            extra_payload: vec![],
        };
        let mut e = Encoder::new();
        tx.encode(&mut e).expect("encode");
        e.finish().len()
    }

    #[test]
    fn standard_size_limit_is_cores() {
        // core-src policy.h:25 `MAX_STANDARD_TX_SIZE = 100000`;
        // policy.cpp:72 refuses `sz >= MAX_STANDARD_TX_SIZE`.
        assert_eq!(MAX_STANDARD_TX_SIZE, 100_000);
        assert_eq!(INPUT_SIZE_P2PKH_UNCOMPRESSED, 180);
    }

    /// 025: one 180-byte coin at 1,000 sat/kB, two outputs ⇒ 258 bytes and
    /// a fee ≥ 258 (the old 148-byte sizing paid 226).
    #[test]
    fn uncompressed_coin_pays_its_real_size() {
        let c = coin_n(1, 1_000_000, INPUT_SIZE_P2PKH_UNCOMPRESSED);
        let one = std::slice::from_ref(&c);
        let sel = select(one, 100_000, FeeRate::MINIMUM, Some(0)).unwrap();
        assert!(sel.change_sat > 0, "{sel:?}");
        assert_eq!(sel.size_bytes, 258, "{sel:?}");
        assert!(sel.fee_sat >= 258, "{sel:?}");
        assert!(sel.actual_fee(100_000) >= 258, "{sel:?}");

        // Fee-included: the same coin, the fee sized on 258 bytes.
        let sel = select_fee_included(one, 100_000, FeeRate::MINIMUM, Some(0)).unwrap();
        assert_eq!(sel.size_bytes, 258, "{sel:?}");
        assert!(sel.fee_sat >= 258, "{sel:?}");

        // Future: 258 + the 84-byte payload + its 1-byte prefix.
        let sel = select_future(one, 100_000, FeeRate::MINIMUM, Some(0), 84).unwrap();
        assert_eq!(sel.size_bytes, 258 + 85, "{sel:?}");
        assert!(sel.fee_sat >= 343, "{sel:?}");
    }

    /// Compressed coins keep the 148-byte sizes (must not change).
    #[test]
    fn compressed_sizes_are_unchanged() {
        let c = coin_n(1, 1_000_000, INPUT_SIZE_P2PKH);
        let sel = select(std::slice::from_ref(&c), 100_000, FeeRate::MINIMUM, Some(0)).unwrap();
        assert_eq!(sel.size_bytes, 226, "{sel:?}");
        assert_eq!(sel.fee_sat, 226, "{sel:?}");
        assert_eq!(DUST_P2PKH, 546);
    }

    /// The one sizing function sums the real input sizes.
    #[test]
    fn mixed_input_sizes_are_summed_per_coin() {
        let coins = [
            coin_n(1, 1, INPUT_SIZE_P2PKH),
            coin_n(2, 1, INPUT_SIZE_P2PKH_UNCOMPRESSED),
            coin_n(3, 1, INPUT_SIZE_P2PKH_UNCOMPRESSED),
        ];
        assert_eq!(coins_tx_size(&coins, 2), 148 + 2 * 180 + 2 * 34 + 10);
        assert_eq!(tx_size(3, 508, 2, 68), 586);
        assert_eq!(p2pkh_tx_size(1, 1), 192);
    }

    /// 029 item 1: the compact-size prefix at its boundaries.
    #[test]
    fn compact_prefix_len_boundaries() {
        assert_eq!(compact_prefix_len(0), 1);
        assert_eq!(compact_prefix_len(252), 1);
        assert_eq!(compact_prefix_len(253), 3);
        assert_eq!(compact_prefix_len(65_535), 3);
        assert_eq!(compact_prefix_len(65_536), 5);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(compact_prefix_len(0xFFFF_FFFF), 5);
            assert_eq!(compact_prefix_len(0x1_0000_0000), 9);
        }
    }

    /// 029 item 1: the estimate equals the serialized length of a tx with
    /// worst-case (72-byte) signatures at 252/253 inputs and outputs.
    #[test]
    fn estimate_equals_serialized_length_at_252_and_253() {
        for (n_in, n_out) in [
            (252, 1),
            (253, 1),
            (252, 2),
            (253, 2),
            (1, 252),
            (1, 253),
            (253, 253),
        ] {
            assert_eq!(
                p2pkh_tx_size(n_in, n_out),
                serialized_len(&vec![107; n_in], n_out),
                "{n_in} inputs, {n_out} outputs"
            );
        }
        // Uncompressed inputs: 139-byte scriptSig (65-byte key push).
        for n_in in [252u32, 253] {
            let coins: Vec<Coin> = (0..n_in)
                .map(|i| coin_n(i, 1, INPUT_SIZE_P2PKH_UNCOMPRESSED))
                .collect();
            assert_eq!(
                coins_tx_size(&coins, 1),
                serialized_len(&vec![139; n_in as usize], 1),
                "{n_in} uncompressed inputs"
            );
        }
    }

    /// 026: 700 coins of 1 RTM, target 690 RTM ⇒ the typed size error,
    /// never a selection over 100,000 bytes — on all three selectors.
    #[test]
    fn too_many_inputs_is_a_typed_size_error() {
        let coins: Vec<Coin> = (0..700).map(|i| coin_n(i, 100_000_000, 148)).collect();
        let target = 690 * 100_000_000;
        let results = [
            select(&coins, target, FeeRate::PRIORITY, Some(0)),
            select_fee_included(&coins, target, FeeRate::PRIORITY, Some(0)),
            select_future(&coins, target, FeeRate::PRIORITY, Some(0), 84),
        ];
        for r in results {
            match r {
                Err(SelectError::TxTooLarge { coins: n }) => {
                    assert!((676..=700).contains(&n), "{n}")
                }
                other => panic!("expected TxTooLarge, got {other:?}"),
            }
        }
        // Under the limit the same wallet still pays (and stays < 100 kB).
        let sel = select(&coins, 600 * 100_000_000, FeeRate::PRIORITY, Some(0)).unwrap();
        assert!(sel.size_bytes < MAX_STANDARD_TX_SIZE, "{}", sel.size_bytes);
    }

    /// 029 item 2: a fee-included total equal to the whole balance of a
    /// 4,097-coin wallet (over the branch-and-bound coin guard) fails for
    /// the size limit, never for "insufficient funds".
    #[test]
    fn unsearched_whole_balance_fails_for_size_not_funds() {
        let coins: Vec<Coin> = (0..4_097).map(|i| coin_n(i, 100_000, 148)).collect();
        let total: u64 = coins.iter().map(|c| c.amount_sat).sum();
        assert_eq!(
            select_fee_included(&coins, total, FeeRate::MINIMUM, Some(0)),
            Err(SelectError::TxTooLarge { coins: 4_097 })
        );
        assert_eq!(
            select_fee_included(&coins, total, FeeRate::MINIMUM, None),
            Err(SelectError::TxTooLarge { coins: 4_097 })
        );
    }

    /// 025: branch-and-bound sizes an uncompressed coin at 180 bytes — the
    /// exact match `T + fee(180 + 34 + 10)` is found (no change), where the
    /// old 148-byte sizing missed it and spent the large coin with change.
    #[test]
    fn exact_match_with_an_uncompressed_coin() {
        let t = 1_000_000u64;
        let exact = coin_n(1, t + 224, INPUT_SIZE_P2PKH_UNCOMPRESSED);
        let big = coin_n(2, 10 * t, INPUT_SIZE_P2PKH);
        let sel = select(&[big, exact.clone()], t, FeeRate::MINIMUM, Some(0)).unwrap();
        assert_eq!(sel.coins, vec![exact], "{sel:?}");
        assert_eq!(sel.change_sat, 0, "{sel:?}");
        assert_eq!(sel.dropped_change_sat, 0, "{sel:?}");
        assert_eq!(sel.size_bytes, 224, "{sel:?}");
    }

    proptest! {
        // Property 4 with mixed input sizes: branch-and-bound still finds
        // an exact match whenever one exists among ≤ 16 coins (its prune
        // bound uses the largest input size present). Change disabled, as
        // in property 4 (P6-V37).
        #[test]
        fn exact_match_found_with_mixed_input_sizes(
            specs in prop::collection::vec(
                (100_000u64..1_000_000u64, any::<bool>(), any::<bool>()),
                1..=16,
            ),
            rate_ix in 0usize..3,
        ) {
            let rate = rates()[rate_ix];
            prop_assume!(specs.iter().any(|(_, picked, _)| *picked));
            let size_of = |u: bool| {
                if u { INPUT_SIZE_P2PKH_UNCOMPRESSED } else { INPUT_SIZE_P2PKH }
            };
            let coins: Vec<Coin> = specs.iter().enumerate()
                .map(|(i, (amt, _, u))| coin_n(i as u32, *amt, size_of(*u)))
                .collect();
            let picked: Vec<Coin> = coins.iter().zip(&specs)
                .filter(|(_, (_, p, _))| *p)
                .map(|(c, _)| c.clone())
                .collect();
            let picked_sum: u64 = picked.iter().map(|c| c.amount_sat).sum();
            let target = picked_sum - fee_for_size(rate, coins_tx_size(&picked, 1));

            let sel = select(&coins, target, rate, None)
                .unwrap_or_else(|e| panic!("an exact match exists; got {e:?}"));
            prop_assert_eq!(sel.change_sat, 0);
            prop_assert_eq!(sel.dropped_change_sat, 0);
            prop_assert_eq!(sel.inputs_sat, target + sel.fee_sat);
            prop_assert_eq!(sel.size_bytes, coins_tx_size(&sel.coins, 1));
        }
    }
}
