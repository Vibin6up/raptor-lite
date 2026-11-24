//! P6-V37: coin-selection edge cases (finding 029 items 2-5, Addendum-1
//! A, B and item 7).
//!
//! Directed, with the findings' own fixtures:
//! - item 3: the fee-included exact search accepts a subset only when the
//!   recipient keeps at least dust (`total − fee ≥ 546`);
//! - B: the fee-included exact match is compared with the largest-first
//!   change pick and the lower fee wins; a total of 0 is refused;
//! - item 4: `dropped_change_sat` is what the miner gets beyond the quoted
//!   one-output fee (`actual_fee − fee_sat`);
//! - item 5: largest-first stops at the first prefix that pays the
//!   one-output fee (a sub-dust surplus is dropped, no extra input);
//! - A: the exact search leaves out coins worth no more than their own
//!   input fee, and an exact match is compared with largest-first plus
//!   change (the lower fee wins);
//! - item 7: `FeeRate::custom` refuses a rate above 1,000 sat/vB.
//!
//! Properties against a brute-force oracle (every subset of ≤ 12 coins):
//! `select` is valid, pays whenever any subset pays, makes change only at
//! the fewest-inputs fee plus one output's fee, and never pays more than
//! the oracle's cheapest one-output fee plus one output's fee plus a
//! sub-dust surplus; `select_fee_included` is valid, makes exactly the
//! total leave the wallet, succeeds whenever any subset can pay, and never
//! pays more fee than the largest-first change pick.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use proptest::prelude::*;
use rl_primitives::tx::{OutPoint, Txid};
use rl_wallet::coinselect::{
    Coin, DUST_P2PKH, FeeRate, INPUT_SIZE_P2PKH, OUTPUT_SIZE_P2PKH, Selection, coins_tx_size,
    fee_for_size, p2pkh_tx_size, select, select_fee_included,
};
use rl_wallet::ledger::TxStatus;

/// A confirmed, compressed-key coin with a txid unique to `i`.
fn coin(i: u32, amount: u64) -> Coin {
    let mut id = [0u8; 32];
    id[..4].copy_from_slice(&i.to_le_bytes());
    id[31] = 0x37;
    Coin {
        outpoint: OutPoint {
            txid: Txid::from_stored(id),
            vout: 0,
        },
        amount_sat: amount,
        status: TxStatus::Confirmed,
        flags: 0,
        input_size: INPUT_SIZE_P2PKH,
    }
}

fn coins(amounts: &[u64]) -> Vec<Coin> {
    amounts
        .iter()
        .enumerate()
        .map(|(i, a)| coin(i as u32, *a))
        .collect()
}

fn amounts(sel: &Selection) -> Vec<u64> {
    sel.coins.iter().map(|c| c.amount_sat).collect()
}

/// A rate in sat/vB.
fn rate(sat_per_vb: u64) -> FeeRate {
    FeeRate::custom(sat_per_vb * 1_000).unwrap()
}

// ── item 3 + B: the fee-included exact search ──────────────────────────────

/// 029 item 3 (GPT's fixture): the first exact subset (2,700 + 700 + 600)
/// pays 3,904 sat at 8 sat/vB and leaves the recipient 96 sat, under dust;
/// 2,100 + 1,900 pays 2,720 and leaves 1,280. With change allowed the
/// two-output pick (2,700 + 2,100) would pay 2,992: the exact pair wins.
#[test]
fn item3_fee_included_takes_the_exact_pair_that_pays() {
    let cs = coins(&[2_700, 2_100, 1_900, 700, 600]);
    for change in [Some(0), None] {
        let sel = select_fee_included(&cs, 4_000, rate(8), change).unwrap();
        assert_eq!(amounts(&sel), vec![2_100, 1_900], "{change:?}: {sel:?}");
        assert_eq!(sel.change_sat, 0, "{sel:?}");
        assert_eq!(sel.inputs_sat, 4_000, "{sel:?}");
        assert_eq!(sel.fee_sat, 2_720, "{sel:?}");
        assert!(4_000 - sel.fee_sat >= DUST_P2PKH, "{sel:?}");
    }
}

/// Addendum B (Gemini's fixture): the fourteen small coins sum to exactly
/// 10,000 but their fee (10,580 at 5 sat/vB) is more than the total; the
/// 20,000 coin pays 1,130 with 10,000 change.
#[test]
fn b_fee_included_one_coin_with_change_beats_fourteen_small_ones() {
    let mut amts = vec![20_000, 3_500];
    amts.extend([500u64; 13]);
    let cs = coins(&amts);
    let sel = select_fee_included(&cs, 10_000, FeeRate::custom(5_000).unwrap(), Some(0)).unwrap();
    assert_eq!(amounts(&sel), vec![20_000], "{sel:?}");
    assert_eq!(sel.fee_sat, 1_130, "{sel:?}");
    assert_eq!(sel.change_sat, 10_000, "{sel:?}");
    assert_eq!(
        sel.inputs_sat - sel.change_sat,
        10_000,
        "exactly the total leaves"
    );

    // The milder case: at 1 sat/vB the fourteen coins would pay (fee
    // 2,116, recipient 7,884), but one coin with change costs 226.
    let sel = select_fee_included(&cs, 10_000, FeeRate::MINIMUM, Some(0)).unwrap();
    assert_eq!(amounts(&sel), vec![20_000], "{sel:?}");
    assert_eq!(sel.fee_sat, 226, "{sel:?}");
    assert_eq!(sel.change_sat, 10_000, "{sel:?}");
}

/// Addendum B: a fee-included total of 0 is an error, not an empty
/// selection (the zero-rate search used to match the empty set).
#[test]
fn b_fee_included_zero_total_is_an_error() {
    let cs = coins(&[20_000, 3_500]);
    for change in [Some(0), None] {
        let r = select_fee_included(&cs, 0, FeeRate::MINIMUM, change);
        assert!(r.is_err(), "{change:?}: {r:?}");
        assert!(
            r.unwrap_err().to_string().contains("total is 0"),
            "names the zero total"
        );
    }
}

// ── item 4: the dropped-change number ──────────────────────────────────────

/// 029 item 4: a surplus of 0 and of 545 sat over the TWO-output need is
/// dropped; the number is what the miner gets beyond the quoted one-output
/// fee (34 and 579 at 1 sat/vB), never 0 while the miner gets more.
#[test]
fn item4_dropped_change_is_miner_fee_minus_quoted_fee() {
    let target = 100_000u64;
    let fee2 = fee_for_size(FeeRate::MINIMUM, p2pkh_tx_size(1, 2));
    assert_eq!(fee2, 226);
    for (surplus, want) in [(0u64, 34u64), (545, 579)] {
        let cs = coins(&[target + fee2 + surplus]);
        let sel = select(&cs, target, FeeRate::MINIMUM, Some(0)).unwrap();
        assert_eq!(sel.change_sat, 0, "{sel:?}");
        assert_eq!(sel.fee_sat, 192, "quoted one-output fee: {sel:?}");
        assert_eq!(
            sel.dropped_change_sat,
            sel.actual_fee(target) - sel.fee_sat,
            "surplus {surplus}: {sel:?}"
        );
        assert_eq!(sel.dropped_change_sat, want, "surplus {surplus}: {sel:?}");
    }
    // An exact match drops nothing.
    let sel = select(&coins(&[target + 192]), target, FeeRate::MINIMUM, Some(0)).unwrap();
    assert_eq!(sel.dropped_change_sat, 0, "{sel:?}");
    assert_eq!(sel.actual_fee(target), sel.fee_sat, "{sel:?}");
}

// ── item 5 + A: largest-first and the exact search ─────────────────────────

/// 029 item 5 (GPT's fixture): 100,193 alone pays 100,000 + 192 at 1
/// sat/vB; the old code added the 1,000 coin for a two-output shape and
/// paid 374 with 819 change.
#[test]
fn item5_one_coin_that_pays_is_not_topped_up() {
    let cs = coins(&[100_193, 1_000]);
    let sel = select(&cs, 100_000, FeeRate::MINIMUM, Some(0)).unwrap();
    assert_eq!(amounts(&sel), vec![100_193], "{sel:?}");
    assert_eq!(sel.change_sat, 0, "{sel:?}");
    assert_eq!(sel.fee_sat, 192, "{sel:?}");
    assert_eq!(sel.actual_fee(100_000), 193, "{sel:?}");
    assert_eq!(sel.dropped_change_sat, 1, "{sel:?}");
}

/// Addendum A (Gemini's fixture): 12,040 + six coins of 560 is an exact
/// match at 5 sat/vB (fee 5,400), but each 560 coin is worth less than its
/// own 740-sat input fee, and one coin with change pays 1,130.
#[test]
fn a_one_coin_with_change_beats_an_exact_match_of_negative_coins() {
    let mut amts = vec![12_040u64];
    amts.extend([560u64; 6]);
    let sel = select(
        &coins(&amts),
        10_000,
        FeeRate::custom(5_000).unwrap(),
        Some(0),
    )
    .unwrap();
    assert_eq!(amounts(&sel), vec![12_040], "{sel:?}");
    assert_eq!(sel.fee_sat, 1_130, "{sel:?}");
    assert_eq!(sel.change_sat, 910, "{sel:?}");
}

/// Addendum A rule 2 on its own: every coin is worth more than its input
/// fee, an exact match of three coins exists (fee 488), and one coin with
/// change pays 226: the lower fee wins.
#[test]
fn a_exact_match_with_more_inputs_loses_to_cheaper_change() {
    let target = 100_000u64;
    // 3 inputs, 1 output = 488 bytes at 1 sat/vB.
    let cs = coins(&[1_000_000, target - 2_000 + 488, 1_000, 1_000]);
    let sel = select(&cs, target, FeeRate::MINIMUM, Some(0)).unwrap();
    assert_eq!(amounts(&sel), vec![1_000_000], "{sel:?}");
    assert_eq!(sel.fee_sat, 226, "{sel:?}");
    // Change disabled: the exact match is the only way to pay.
    let sel = select(&cs, target, FeeRate::MINIMUM, None).unwrap();
    assert_eq!(sel.coins.len(), 3, "{sel:?}");
    assert_eq!(sel.inputs_sat, target + 488, "{sel:?}");
}

// ── item 7: the fee-rate ceiling ───────────────────────────────────────────

/// Addendum-1 "checked and not taken" item 7: the 1,000 sat/vB ceiling
/// lives inside `FeeRate::custom`, so no lower layer can get a larger rate.
#[test]
fn item7_custom_rate_above_1000_sat_per_vb_is_refused() {
    assert_eq!(FeeRate::custom(1_000_000).unwrap().sat_per_kb(), 1_000_000);
    for r in [1_000_001u64, 5_000_000, u64::MAX] {
        let e = FeeRate::custom(r);
        assert!(e.is_err(), "{r}: {e:?}");
        assert!(
            e.unwrap_err().to_string().contains("above the max"),
            "names the ceiling"
        );
    }
}

// ── properties against a brute-force oracle ────────────────────────────────

const PROP_RATES: [u64; 4] = [1, 2, 5, 8];

/// One output's fee at `rate`, rounded up (the truncation of two fees can
/// differ by one more satoshi than 34 bytes' worth).
fn one_output_fee(rate: FeeRate) -> u64 {
    fee_for_size(rate, OUTPUT_SIZE_P2PKH) + 1
}

/// The oracle over every non-empty subset of `amts` (compressed inputs):
/// `(cheapest one-output fee of any subset that pays, cheapest actual fee
/// of any subset)`, or `None` when no subset pays. A subset pays when it
/// covers `target + fee(k inputs, 1 output)`; its actual fee is its
/// two-output fee when the change would be ≥ dust, else everything above
/// the target.
fn oracle(amts: &[u64], target: u64, rate: FeeRate) -> Option<(u64, u64)> {
    let n = amts.len();
    let mut best: Option<(u64, u64)> = None;
    for mask in 1u32..(1u32 << n) {
        let k = mask.count_ones() as usize;
        let sum: u64 = (0..n).filter(|i| mask >> i & 1 == 1).map(|i| amts[i]).sum();
        let fee1 = fee_for_size(rate, p2pkh_tx_size(k, 1));
        let fee2 = fee_for_size(rate, p2pkh_tx_size(k, 2));
        if sum < target + fee1 {
            continue;
        }
        let actual = if sum >= target + fee2 + DUST_P2PKH {
            fee2
        } else {
            sum - target
        };
        best = Some(match best {
            None => (fee1, actual),
            Some((q, a)) => (q.min(fee1), a.min(actual)),
        });
    }
    best
}

/// The selection is internally consistent for `target` and `rate`.
fn assert_valid(sel: &Selection, cs: &[Coin], target: u64, rate: FeeRate, idx: Option<u32>) {
    assert!(!sel.coins.is_empty(), "{sel:?}");
    let mut pts: Vec<_> = sel
        .coins
        .iter()
        .map(|c| (c.outpoint.txid, c.outpoint.vout))
        .collect();
    pts.sort();
    pts.dedup();
    assert_eq!(pts.len(), sel.coins.len(), "no coin twice: {sel:?}");
    assert!(sel.coins.iter().all(|c| cs.contains(c)), "{sel:?}");
    assert_eq!(
        sel.inputs_sat,
        sel.coins.iter().map(|c| c.amount_sat).sum::<u64>()
    );
    assert!(
        sel.change_sat == 0 || sel.change_sat >= DUST_P2PKH,
        "{sel:?}"
    );
    assert_eq!(
        sel.change_index,
        (sel.change_sat > 0).then_some(idx).flatten()
    );
    assert_eq!(sel.size_bytes, coins_tx_size(&sel.coins, sel.n_outputs()));
    assert_eq!(sel.fee_sat, fee_for_size(rate, sel.size_bytes));
    assert_eq!(
        sel.inputs_sat,
        target + sel.fee_sat + sel.change_sat + sel.dropped_change_sat,
        "item 4: dropped = actual − quoted: {sel:?}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// `select` with change allowed against the brute-force oracle.
    #[test]
    fn select_matches_the_oracle(
        specs in prop::collection::vec((1u64..=60_000u64, any::<bool>()), 1..=12),
        target_free in 1u64..=150_000u64,
        plant in any::<bool>(),
        rate_ix in 0usize..4,
    ) {
        let rate = rate(PROP_RATES[rate_ix]);
        let amts: Vec<u64> = specs.iter().map(|(a, _)| *a).collect();
        let cs = coins(&amts);
        // Half the cases plant an exact match among the picked coins.
        let picked: Vec<u64> = specs.iter().filter(|(_, p)| *p).map(|(a, _)| *a).collect();
        let fee_p = fee_for_size(rate, p2pkh_tx_size(picked.len(), 1));
        let picked_sum: u64 = picked.iter().sum();
        let target = if plant && !picked.is_empty() && picked_sum > fee_p {
            picked_sum - fee_p
        } else {
            target_free
        };

        let got = select(&cs, target, rate, Some(9));
        match oracle(&amts, target, rate) {
            None => prop_assert!(got.is_err(), "no subset pays, got {got:?}"),
            Some((q, best_actual)) => {
                let sel = got.unwrap_or_else(|e| panic!("a subset pays; got {e:?}"));
                assert_valid(&sel, &cs, target, rate, Some(9));
                let out = one_output_fee(rate);
                let actual = sel.actual_fee(target);
                // The oracle is a lower bound.
                prop_assert!(actual >= best_actual, "{actual} < oracle {best_actual}");
                // Change is made at the fewest-inputs shape: never more
                // than one output's fee above the oracle's best.
                if sel.change_sat > 0 {
                    prop_assert!(sel.fee_sat <= q + out, "{sel:?} oracle {q}");
                }
                // A dropped surplus comes with the cheapest quoted fee and
                // stays under dust plus one output's fee (item 5's stop).
                if sel.dropped_change_sat > 0 {
                    prop_assert_eq!(sel.fee_sat, q, "{:?}", sel);
                    prop_assert!(sel.dropped_change_sat < DUST_P2PKH + out, "{sel:?}");
                }
                // Overall: never more than one output's fee plus a
                // sub-dust surplus above the oracle's cheapest fee.
                prop_assert!(actual < q + out + DUST_P2PKH, "{sel:?} oracle {q}");
            }
        }
    }

    /// `select_fee_included` against the brute-force oracle.
    #[test]
    fn fee_included_matches_the_oracle(
        specs in prop::collection::vec((1u64..=30_000u64, any::<bool>()), 1..=12),
        total_free in 1u64..=100_000u64,
        plant in any::<bool>(),
        with_change in any::<bool>(),
        rate_ix in 0usize..4,
    ) {
        let rate = rate(PROP_RATES[rate_ix]);
        let amts: Vec<u64> = specs.iter().map(|(a, _)| *a).collect();
        let cs = coins(&amts);
        let picked_sum: u64 = specs.iter().filter(|(_, p)| *p).map(|(a, _)| *a).sum();
        let total = if plant && picked_sum > 0 { picked_sum } else { total_free };
        let change = with_change.then_some(4u32);

        // Oracle: an exact subset the recipient keeps ≥ dust of, or (change
        // allowed) enough coins for change ≥ dust.
        let n = amts.len();
        let exact_ok = (1u32..(1u32 << n)).any(|mask| {
            let k = mask.count_ones() as usize;
            let sum: u64 = (0..n).filter(|i| mask >> i & 1 == 1).map(|i| amts[i]).sum();
            sum == total && total >= fee_for_size(rate, p2pkh_tx_size(k, 1)) + DUST_P2PKH
        });
        let all: u64 = amts.iter().sum();
        let change_ok = with_change && all >= total + DUST_P2PKH;

        let got = select_fee_included(&cs, total, rate, change);
        prop_assert_eq!(got.is_ok(), exact_ok || change_ok, "{:?}", got);
        if let Ok(sel) = got {
            assert_valid_fee_included(&sel, &cs, total, rate, change);
            if change_ok {
                // Never more fee than the largest-first change pick.
                let mut desc = amts.clone();
                desc.sort_unstable_by(|a, b| b.cmp(a));
                let (mut k, mut sum) = (0usize, 0u64);
                while sum < total + DUST_P2PKH {
                    sum += desc[k];
                    k += 1;
                }
                let lf_fee = fee_for_size(rate, p2pkh_tx_size(k, 2));
                prop_assert!(sel.fee_sat <= lf_fee, "{sel:?} vs largest-first {lf_fee}");
            }
        }
    }
}

fn assert_valid_fee_included(
    sel: &Selection,
    cs: &[Coin],
    total: u64,
    rate: FeeRate,
    idx: Option<u32>,
) {
    assert!(!sel.coins.is_empty(), "{sel:?}");
    assert!(sel.coins.iter().all(|c| cs.contains(c)), "{sel:?}");
    assert_eq!(
        sel.inputs_sat,
        sel.coins.iter().map(|c| c.amount_sat).sum::<u64>()
    );
    assert_eq!(
        sel.inputs_sat - sel.change_sat,
        total,
        "exactly the total leaves"
    );
    assert!(
        sel.change_sat == 0 || sel.change_sat >= DUST_P2PKH,
        "{sel:?}"
    );
    assert_eq!(
        sel.change_index,
        (sel.change_sat > 0).then_some(idx).flatten()
    );
    assert_eq!(sel.size_bytes, coins_tx_size(&sel.coins, sel.n_outputs()));
    assert_eq!(sel.fee_sat, fee_for_size(rate, sel.size_bytes));
    assert_eq!(sel.dropped_change_sat, 0, "{sel:?}");
    if sel.change_sat == 0 {
        assert!(total >= sel.fee_sat + DUST_P2PKH, "item 3: {sel:?}");
    }
}
