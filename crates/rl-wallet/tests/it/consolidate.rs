//! Input Consolidation planner (P6-V12; finding 039 "Test or measurement to
//! add", the planner parts).
//!
//! Directed: 1,500 mixed coins at a 200 RTM threshold ⇒ 3 balanced
//! transactions, each ≤ 600 inputs and < 100,000 bytes, fee = size × rate;
//! coins at or above the threshold and every excluded kind untouched;
//! uneconomic coins skipped and counted; 0 or 1 coin ⇒ an empty plan with
//! the reason; 180-byte (uncompressed-key) inputs sized per coin; tiny coins
//! need a second round that spends round 1's outputs; the plan does not
//! depend on the coins' order. Review fix (P6-V12-F1): round 1 is capped at
//! `max_round1_txs` (the spec's 100 ⇒ 60,000 coins), the rest counted for
//! a next run; unconfirmed and bad-size coins are counted, never dropped
//! silently.
//!
//! Property: every candidate coin is in exactly one round-1 transaction or
//! in the uneconomic or next-run count, the sums balance, and every
//! transaction keeps the limits.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeSet, HashMap, HashSet};

use proptest::prelude::*;
use rl_primitives::tx::{OutPoint, Txid};
use rl_wallet::coinselect::consolidate::{
    CONSOLIDATE_MAX_INPUT_SIZE, CONSOLIDATE_MAX_INPUTS, CONSOLIDATE_MAX_ROUND1_TXS,
    ConsolidationCoin, ConsolidationPlan, EmptyReason, InputSource, STANDARD_TX_SIZE_LIMIT,
    is_economic, plan_consolidation,
};
use rl_wallet::coinselect::{Coin, DUST_LIMIT_SATS, DUST_P2PKH, FeeRate, fee_for_size};
use rl_wallet::ledger::{
    FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus, UtxoView,
};

const COIN: u64 = 100_000_000;
const THRESHOLD: u64 = 200 * COIN;
const DEST: &str = "dest";
/// The spec's round-1 cap, as Core passes it.
const CAP: usize = CONSOLIDATE_MAX_ROUND1_TXS;

/// A coin with a distinct txid per `i`, built through the ledger view (so
/// it compiles whatever fields `Coin` grows).
fn coin(i: u32, amount: u64, status: TxStatus, flags: u32, input_size: usize) -> ConsolidationCoin {
    let mut id = [0u8; 32];
    id[..4].copy_from_slice(&i.to_be_bytes());
    id[31] = 0x5a;
    let view = UtxoView {
        txid: Txid::from_stored(id),
        vout: i % 3,
        address: String::new(),
        amount_sat: amount,
        status,
        height: Some(100),
        is_coinbase: false,
        spent_by: None,
        flags,
        asset_id: None,
        asset_amount: None,
        asset_unique_id: None,
    };
    ConsolidationCoin {
        coin: Coin::from(&view),
        input_size,
    }
}

fn ok(i: u32, amount: u64) -> ConsolidationCoin {
    coin(i, amount, TxStatus::Confirmed, 0, 148)
}

fn outpoint(c: &ConsolidationCoin) -> OutPoint {
    c.coin.outpoint
}

/// Deterministic pseudo-random amounts (LCG).
fn lcg(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *seed >> 33
}

/// Independent size formula: version 4 + count prefix + inputs + output
/// count 1 + one 34-byte output + locktime 4.
fn expected_size(sizes: &[usize]) -> usize {
    let prefix = if sizes.len() < 0xfd { 1 } else { 3 };
    4 + prefix + sizes.iter().sum::<usize>() + 1 + 34 + 4
}

/// Every structural rule a plan must keep, whatever its input.
fn check_tx_rules(plan: &ConsolidationPlan<&str>) {
    for (r, round) in plan.rounds.iter().enumerate() {
        for tx in &round.txs {
            assert!(tx.inputs.len() >= 2, "round {r}: a tx combines ≥ 2 inputs");
            assert!(tx.inputs.len() <= CONSOLIDATE_MAX_INPUTS);
            let sizes: Vec<usize> = tx.inputs.iter().map(|i| i.input_size).collect();
            assert_eq!(tx.size_bytes, expected_size(&sizes));
            assert!(tx.size_bytes < STANDARD_TX_SIZE_LIMIT);
            assert_eq!(tx.fee_sat, fee_for_size(plan.fee_rate, tx.size_bytes));
            assert!(tx.fee_sat >= tx.size_bytes as u64, "≥ 1 sat per byte");
            let sum: u64 = tx.inputs.iter().map(|i| i.amount_sat).sum();
            assert_eq!(tx.inputs_sat, sum);
            assert_eq!(tx.output_sat + tx.fee_sat, tx.inputs_sat);
            assert!(tx.output_sat >= DUST_P2PKH, "no dust output");
            for i in &tx.inputs {
                assert!(
                    i.amount_sat < plan.threshold_sat,
                    "every input under the threshold"
                );
            }
        }
    }
    let fees: u64 = plan.rounds.iter().map(|r| r.fee_sat()).sum();
    assert_eq!(plan.total_fee_sat, fees);
    assert_eq!(plan.empty_reason.is_some(), plan.rounds.is_empty());
}

#[test]
fn fifteen_hundred_mixed_coins_make_three_balanced_txs() {
    let mut seed = 7u64;
    let mut coins = Vec::new();
    // 1,500 candidates: 0.2 .. 1.5 RTM, mixed.
    for i in 0..1_500u32 {
        let amount = COIN / 5 + lcg(&mut seed) % (13 * COIN / 10);
        coins.push(ok(i, amount));
    }
    // At or above the threshold: never touched.
    coins.push(ok(5_000, THRESHOLD));
    coins.push(ok(5_001, THRESHOLD + 1));
    coins.push(ok(5_002, 1_000 * COIN));
    // Excluded kinds under the threshold: never touched.
    let excluded = [
        coin(6_000, COIN, TxStatus::Confirmed, FLAG_IMMATURE, 148),
        coin(6_001, COIN, TxStatus::Confirmed, FLAG_FUTURE_LOCKED, 148),
        coin(6_002, COIN, TxStatus::Confirmed, FLAG_FROZEN, 148),
        coin(6_003, COIN, TxStatus::Confirmed, FLAG_ASSET, 148),
        coin(6_004, COIN, TxStatus::Pending, 0, 148),
        coin(6_005, COIN, TxStatus::Instant, 0, 148),
        coin(6_006, COIN, TxStatus::Unverified, 0, 148),
        coin(6_007, COIN, TxStatus::Conflicted, 0, 148),
        coin(6_008, COIN, TxStatus::Dropped, 0, 148),
        coin(6_009, COIN, TxStatus::Final, FLAG_FROZEN, 148),
    ];
    coins.extend(excluded.iter().cloned());

    let rate = FeeRate::MINIMUM;
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);

    assert_eq!(plan.empty_reason, None);
    assert_eq!(
        plan.round_count(),
        1,
        "outputs of ~400 RTM clear 200: one round"
    );
    let txs = &plan.rounds[0].txs;
    assert_eq!(txs.len(), 3);
    assert_eq!(plan.coins, 1_500);
    assert_eq!(plan.uneconomic, 0);
    assert_eq!(plan.remaining_under_threshold, 0);
    // Pending and Instant are spendable but unconfirmed: counted. The other
    // excluded kinds are not spendable at all.
    assert_eq!(plan.skipped_unconfirmed, 2);
    assert_eq!((plan.left_for_next_run, plan.bad_input_size), (0, 0));

    // Balanced: counts within one, sums within the largest candidate.
    let counts: Vec<usize> = txs.iter().map(|t| t.inputs.len()).collect();
    assert_eq!(counts, vec![500, 500, 500]);
    let largest = coins[..1_500]
        .iter()
        .map(|c| c.coin.amount_sat)
        .max()
        .unwrap();
    let sums: Vec<u64> = txs.iter().map(|t| t.inputs_sat).collect();
    assert!(sums.iter().max().unwrap() - sums.iter().min().unwrap() <= largest);
    for tx in txs {
        assert_eq!(tx.size_bytes, 4 + 3 + 500 * 148 + 1 + 34 + 4);
        assert!(tx.output_sat >= THRESHOLD);
    }

    // Exactly the 1,500 candidates are spent; nothing else.
    let spent: HashSet<OutPoint> = txs
        .iter()
        .flat_map(|t| t.inputs.iter())
        .map(|i| match i.source {
            InputSource::Coin(op) => op,
            InputSource::Output { .. } => panic!("round 1 spends wallet coins only"),
        })
        .collect();
    let want: HashSet<OutPoint> = coins[..1_500].iter().map(outpoint).collect();
    assert_eq!(spent, want);
    for c in coins[1_500..].iter() {
        assert!(!spent.contains(&outpoint(c)));
    }
    let total: u64 = coins[..1_500].iter().map(|c| c.coin.amount_sat).sum();
    assert_eq!(plan.total_in_sat, total);
    assert_eq!(plan.destination, DEST);
}

#[test]
fn uneconomic_coins_are_skipped_and_counted() {
    let mut coins: Vec<ConsolidationCoin> = (0..50u32).map(|i| ok(i, COIN)).collect();
    // ≤ 148 sat at 1 sat/B: costs at least what it holds.
    coins.push(ok(100, 148));
    coins.push(ok(101, 100));
    coins.push(ok(102, 1));
    // An uncompressed coin is dearer: 180 sat at 1 sat/B is uneconomic too.
    coins.push(coin(103, 180, TxStatus::Confirmed, 0, 180));
    // 149 sat (compressed) is economic and gets spent.
    coins.push(ok(104, 149));
    // The rule is public (Core and the UI use the same one).
    assert!(!is_economic(148, 148, FeeRate::MINIMUM));
    assert!(is_economic(149, 148, FeeRate::MINIMUM));
    assert!(!is_economic(180, 180, FeeRate::MINIMUM));
    assert!(!is_economic(740, 148, FeeRate::custom(5_000).unwrap()));
    assert!(is_economic(741, 148, FeeRate::custom(5_000).unwrap()));
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, FeeRate::MINIMUM, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.uneconomic, 4);
    assert_eq!(plan.uneconomic_sat, 148 + 100 + 1 + 180);
    assert_eq!(plan.coins, 51);
    let spent: HashSet<InputSource> = plan.rounds[0]
        .txs
        .iter()
        .flat_map(|t| t.inputs.iter().map(|i| i.source))
        .collect();
    for c in &coins[50..54] {
        assert!(!spent.contains(&InputSource::Coin(outpoint(c))));
    }
    assert!(spent.contains(&InputSource::Coin(outpoint(&coins[54]))));

    // At 5 sat/B (a custom rate; Priority was 5 before P6-V06) a 740-sat coin is uneconomic, 741 is not.
    let coins = vec![ok(0, COIN), ok(1, COIN), ok(2, 740), ok(3, 741)];
    let plan = plan_consolidation(
        &coins,
        THRESHOLD,
        DEST,
        148,
        FeeRate::custom(5_000).unwrap(),
        CAP,
    );
    check_tx_rules(&plan);
    assert_eq!(
        (plan.uneconomic, plan.uneconomic_sat, plan.coins),
        (1, 740, 3)
    );

    // Two coins, each economic alone, whose combined output would be dust:
    // the smaller is dropped (counted), and one coin is left ⇒ empty plan.
    let coins = vec![ok(0, 400), ok(1, 300)];
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, FeeRate::MINIMUM, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.empty_reason, Some(EmptyReason::OneCoin));
    assert_eq!((plan.uneconomic, plan.uneconomic_sat), (1, 300));
}

#[test]
fn zero_or_one_coin_gives_an_empty_plan_with_the_reason() {
    let rate = FeeRate::MINIMUM;
    let plan = plan_consolidation(&[], THRESHOLD, DEST, 148, rate, CAP);
    assert!(plan.rounds.is_empty());
    assert_eq!(plan.empty_reason, Some(EmptyReason::NoCoins));
    assert_eq!((plan.coins, plan.total_fee_sat, plan.tx_count()), (0, 0, 0));

    let plan = plan_consolidation(&[ok(0, COIN)], THRESHOLD, DEST, 148, rate, CAP);
    assert!(plan.rounds.is_empty());
    assert_eq!(plan.empty_reason, Some(EmptyReason::OneCoin));

    // Only coins at or above the threshold, or excluded ones: nothing to do.
    let coins = vec![
        ok(0, THRESHOLD),
        ok(1, 300 * COIN),
        coin(2, COIN, TxStatus::Pending, 0, 148),
        coin(3, COIN, TxStatus::Confirmed, FLAG_IMMATURE, 148),
    ];
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    assert_eq!(plan.empty_reason, Some(EmptyReason::NoCoins));

    // One economic coin plus uneconomic ones: one coin, uneconomic counted.
    let coins = vec![ok(0, COIN), ok(1, 10), ok(2, 20), ok(3, 30)];
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    assert_eq!(plan.empty_reason, Some(EmptyReason::OneCoin));
    assert_eq!((plan.uneconomic, plan.uneconomic_sat), (3, 60));

    // A zero threshold has no candidate.
    let plan = plan_consolidation(&[ok(0, COIN), ok(1, COIN)], 0, DEST, 148, rate, CAP);
    assert_eq!(plan.empty_reason, Some(EmptyReason::NoCoins));
}

#[test]
fn uncompressed_inputs_are_sized_at_180_bytes() {
    let rate = FeeRate::MINIMUM;
    let mut coins: Vec<ConsolidationCoin> = (0..10u32)
        .map(|i| coin(i, COIN + u64::from(i), TxStatus::Confirmed, 0, 180))
        .collect();
    coins.extend((10..15u32).map(|i| ok(i, COIN + u64::from(i))));
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);
    let tx = &plan.rounds[0].txs[0];
    assert_eq!(tx.size_bytes, 4 + 1 + 10 * 180 + 5 * 148 + 1 + 34 + 4);
    assert_eq!(tx.fee_sat, tx.size_bytes as u64);

    // 1,200 uncompressed coins: 600 × 180 would be 108,000 bytes, so the
    // size budget (not the 600 cap) sets the batch count: 3 × 400.
    let coins: Vec<ConsolidationCoin> = (0..1_200u32)
        .map(|i| coin(i, COIN, TxStatus::Confirmed, 0, 180))
        .collect();
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);
    let counts: Vec<usize> = plan.rounds[0].txs.iter().map(|t| t.inputs.len()).collect();
    assert_eq!(counts, vec![400, 400, 400]);
    for tx in &plan.rounds[0].txs {
        assert_eq!(tx.size_bytes, 4 + 3 + 400 * 180 + 1 + 34 + 4);
    }

    // 600 compressed coins fit one transaction (88,846 bytes).
    let coins: Vec<ConsolidationCoin> = (0..600u32).map(|i| ok(i, COIN / 10)).collect();
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.tx_count(), 1);
    assert_eq!(
        plan.rounds[0].txs[0].size_bytes,
        4 + 3 + 600 * 148 + 1 + 34 + 4
    );
}

#[test]
fn tiny_coins_take_a_second_round_from_round_one_outputs() {
    // 1,500 × 0.01 RTM: round 1 makes 3 outputs of ~5 RTM (< 200), so round
    // 2 combines them; its inputs are round 1's outputs, sized for the
    // destination's key form.
    let coins: Vec<ConsolidationCoin> = (0..1_500u32).map(|i| ok(i, COIN / 100)).collect();
    let rate = FeeRate::MINIMUM;
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 180, rate, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.round_count(), 2);
    assert_eq!(plan.rounds[0].txs.len(), 3);
    assert_eq!(plan.rounds[1].txs.len(), 1);
    let r2 = &plan.rounds[1].txs[0];
    let sources: Vec<InputSource> = r2.inputs.iter().map(|i| i.source).collect();
    let mut expect: Vec<InputSource> = (0..3)
        .map(|tx| InputSource::Output { round: 0, tx })
        .collect();
    expect.sort_by_key(|s| match s {
        InputSource::Output { tx, .. } => *tx,
        InputSource::Coin(_) => usize::MAX,
    });
    let mut got = sources.clone();
    got.sort_by_key(|s| match s {
        InputSource::Output { tx, .. } => *tx,
        InputSource::Coin(_) => usize::MAX,
    });
    assert_eq!(got, expect);
    for i in &r2.inputs {
        let InputSource::Output { round, tx } = i.source else {
            unreachable!()
        };
        assert_eq!(i.amount_sat, plan.rounds[round].txs[tx].output_sat);
        assert_eq!(i.input_size, 180);
    }
    assert_eq!(r2.size_bytes, 4 + 1 + 3 * 180 + 1 + 34 + 4);
    // The final ~15 RTM output is still under 200 but alone.
    assert_eq!(plan.remaining_under_threshold, 1);
    assert_eq!(
        plan.total_fee_sat,
        plan.rounds[0].fee_sat() + plan.rounds[1].fee_sat()
    );
    assert_eq!(plan.coins, 1_500);
    assert_eq!(r2.output_sat, plan.total_in_sat - plan.total_fee_sat);
}

#[test]
fn plan_does_not_depend_on_coin_order() {
    let mut seed = 11u64;
    let mut coins: Vec<ConsolidationCoin> = (0..900u32)
        .map(|i| {
            let size = if i % 7 == 0 { 180 } else { 148 };
            coin(
                i,
                1_000 + lcg(&mut seed) % (3 * COIN),
                TxStatus::Confirmed,
                0,
                size,
            )
        })
        .collect();
    // Equal amounts break ties by outpoint.
    coins.extend((900..920u32).map(|i| ok(i, COIN)));
    let a = plan_consolidation(&coins, THRESHOLD, DEST, 148, FeeRate::PRIORITY, CAP);
    coins.reverse();
    let mut seed = 3u64;
    for i in (1..coins.len()).rev() {
        coins.swap(i, (lcg(&mut seed) as usize) % (i + 1));
    }
    let b = plan_consolidation(&coins, THRESHOLD, DEST, 148, FeeRate::PRIORITY, CAP);
    assert_eq!(a, b);
    check_tx_rules(&a);
}

fn round1_sources(plan: &ConsolidationPlan<&str>) -> HashSet<InputSource> {
    plan.rounds[0]
        .txs
        .iter()
        .flat_map(|t| t.inputs.iter().map(|i| i.source))
        .collect()
}

#[test]
fn round_one_is_capped_at_max_round1_txs() {
    // Coin i holds 1 RTM + i sat, so "the largest" is clear.
    let coins: Vec<ConsolidationCoin> = (0..1_500u32).map(|i| ok(i, COIN + u64::from(i))).collect();
    let rate = FeeRate::PRIORITY;
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, 2);
    check_tx_rules(&plan);
    assert_eq!((plan.round_count(), plan.tx_count()), (1, 2));
    assert_eq!(plan.coins, 1_200);
    assert_eq!(plan.left_for_next_run, 300);
    assert_eq!(
        plan.left_for_next_run_sat,
        (0..300u64).map(|i| COIN + i).sum::<u64>()
    );
    assert_eq!(plan.uneconomic, 0);
    // The 300 smallest are the ones left.
    let spent = round1_sources(&plan);
    for c in &coins[..300] {
        assert!(!spent.contains(&InputSource::Coin(outpoint(c))));
    }
    for c in &coins[300..] {
        assert!(spent.contains(&InputSource::Coin(outpoint(c))));
    }

    // 0 counts as 1: one transaction of the 600 largest.
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, 0);
    check_tx_rules(&plan);
    assert_eq!(
        (plan.tx_count(), plan.coins, plan.left_for_next_run),
        (1, 600, 900)
    );

    // The spec's cap: 61,000 coins ⇒ 100 transactions of the 60,000
    // largest; their ~60 RTM outputs still combine in round 2 (uncapped).
    let coins: Vec<ConsolidationCoin> = (0..61_000u32)
        .map(|i| ok(i, COIN / 10 + u64::from(i)))
        .collect();
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.rounds[0].txs.len(), CONSOLIDATE_MAX_ROUND1_TXS);
    assert_eq!((plan.coins, plan.left_for_next_run), (60_000, 1_000));
    assert_eq!(plan.round_count(), 2);
    assert_eq!(
        plan.rounds[1].txs[0].inputs.len(),
        CONSOLIDATE_MAX_ROUND1_TXS
    );

    // Coins dropped for dust: the coins past the cap (smaller still) are
    // uneconomic too, never "left for the next run". 297 sat at 2 sat/B is
    // economic alone, but 600 of them leave a dust output.
    let coins: Vec<ConsolidationCoin> = (0..700u32).map(|i| ok(i, 297)).collect();
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, 1);
    assert_eq!(plan.empty_reason, Some(EmptyReason::OneCoin));
    assert_eq!((plan.uneconomic, plan.left_for_next_run), (699, 0));
}

#[test]
fn unconfirmed_and_bad_size_coins_are_counted_not_dropped_silently() {
    let rate = FeeRate::MINIMUM;
    let mut coins: Vec<ConsolidationCoin> = (0..10u32).map(|i| ok(i, COIN)).collect();
    coins.extend([
        // Spendable, under the threshold, not confirmed yet: counted.
        coin(100, COIN, TxStatus::Pending, 0, 148),
        coin(101, COIN, TxStatus::Instant, 0, 180),
        // Not spendable, or at the threshold: counted nowhere.
        coin(102, COIN, TxStatus::Pending, FLAG_FROZEN, 148),
        coin(103, COIN, TxStatus::Unverified, 0, 148),
        coin(104, THRESHOLD, TxStatus::Pending, 0, 148),
        // Input sizes the planner cannot use: counted (a bad size is
        // counted whatever the status).
        coin(105, COIN, TxStatus::Confirmed, 0, 0),
        coin(
            106,
            COIN,
            TxStatus::Final,
            0,
            CONSOLIDATE_MAX_INPUT_SIZE + 1,
        ),
        coin(107, COIN, TxStatus::Pending, 0, 0),
        // At the threshold or not spendable: counted nowhere, bad size or not.
        coin(108, THRESHOLD, TxStatus::Confirmed, 0, 0),
        coin(109, COIN, TxStatus::Confirmed, FLAG_ASSET, 0),
    ]);
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.coins, 10);
    assert_eq!(plan.skipped_unconfirmed, 2);
    assert_eq!(plan.bad_input_size, 3);
    assert_eq!((plan.uneconomic, plan.left_for_next_run), (0, 0));
    let spent = round1_sources(&plan);
    assert!(
        coins[10..]
            .iter()
            .all(|c| !spent.contains(&InputSource::Coin(outpoint(c))))
    );

    // The largest accepted input size is used.
    let coins = vec![
        ok(0, COIN),
        coin(1, COIN, TxStatus::Confirmed, 0, CONSOLIDATE_MAX_INPUT_SIZE),
    ];
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    assert_eq!((plan.coins, plan.bad_input_size), (2, 0));

    // A bad destination input size: round 1's outputs under the threshold
    // cannot be sized for round 2, so they are counted (and remain).
    let coins: Vec<ConsolidationCoin> = (0..1_500u32).map(|i| ok(i, COIN / 100)).collect();
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 0, rate, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.round_count(), 1);
    assert_eq!(
        (plan.bad_input_size, plan.remaining_under_threshold),
        (3, 3)
    );
}

/// P6-X61 C1: a coin too small to move at the plan's rate counts as
/// uneconomic whether or not it is in a block yet, so "not confirmed yet"
/// (what the run-again warning counts) holds only coins a later run would
/// take. The candidates are the same: nothing unconfirmed is spent.
#[test]
fn an_unconfirmed_coin_too_small_to_move_counts_as_uneconomic() {
    let rate = FeeRate::MINIMUM;
    // 148 bytes at 1 sat/vB: a coin of 148 sat or less costs its own value.
    let fee = fee_for_size(rate, 148);
    let coins = vec![
        ok(0, COIN),
        ok(1, COIN),
        // Unconfirmed dust: uneconomic, not unconfirmed.
        coin(2, fee, TxStatus::Pending, 0, 148),
        coin(3, 100, TxStatus::Instant, 0, 148),
        // Unconfirmed and worth moving: unconfirmed.
        coin(4, COIN, TxStatus::Pending, 0, 148),
        // Confirmed dust: uneconomic, as before.
        coin(5, 50, TxStatus::Confirmed, 0, 148),
    ];
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    check_tx_rules(&plan);
    assert_eq!(plan.coins, 2, "the two confirmed economic coins");
    assert_eq!(plan.skipped_unconfirmed, 1, "only the coin worth moving");
    assert_eq!(plan.uneconomic, 3, "the three dust coins, confirmed or not");
    assert_eq!(plan.uneconomic_sat, fee + 100 + 50);
    let spent = round1_sources(&plan);
    assert!(
        coins[2..]
            .iter()
            .all(|c| !spent.contains(&InputSource::Coin(outpoint(c))))
    );

    // A lone unconfirmed dust coin next to an empty plan: nothing for a
    // later run, so nothing counted as not confirmed yet.
    let coins = vec![coin(0, 100, TxStatus::Pending, 0, 148)];
    let plan = plan_consolidation(&coins, THRESHOLD, DEST, 148, rate, CAP);
    assert_eq!(plan.empty_reason, Some(EmptyReason::NoCoins));
    assert_eq!((plan.skipped_unconfirmed, plan.uneconomic), (0, 1));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn every_candidate_is_spent_once_or_counted(
        specs in prop::collection::vec(
            (0u64..400 * COIN, 0u8..16, 0u8..7, any::<bool>(), 0u8..4),
            0..1_400,
        ),
        threshold in prop::sample::select(vec![1_000u64, COIN, 50 * COIN, THRESHOLD, 500 * COIN]),
        rate in prop::sample::select(vec![FeeRate::MINIMUM, FeeRate::PRIORITY, FeeRate::custom(5_000).unwrap()]),
        dest_input_size in prop::sample::select(vec![148usize, 180]),
        max_round1_txs in prop::sample::select(vec![0usize, 1, 2, CAP]),
    ) {
        let statuses = [
            TxStatus::Unverified, TxStatus::Pending, TxStatus::Instant,
            TxStatus::Confirmed, TxStatus::Final, TxStatus::Conflicted,
            TxStatus::Dropped,
        ];
        let coins: Vec<ConsolidationCoin> = specs.iter().enumerate().map(|(i, (amt, fl, st, big, scale))| {
            // Spread amounts across magnitudes so tiny/uneconomic coins occur.
            let amount = amt >> (8 * u32::from(*scale));
            coin(i as u32, amount, statuses[*st as usize], u32::from(*fl), if *big { 180 } else { 148 })
        }).collect();
        let plan = plan_consolidation(&coins, threshold, DEST, dest_input_size, rate, max_round1_txs);
        check_tx_rules(&plan);

        let candidates: HashMap<OutPoint, u64> = coins.iter()
            .filter(|c| c.coin.flags & (FLAG_IMMATURE | FLAG_FUTURE_LOCKED | FLAG_ASSET | FLAG_FROZEN) == 0)
            .filter(|c| matches!(c.coin.status, TxStatus::Confirmed | TxStatus::Final))
            .filter(|c| c.coin.amount_sat < threshold)
            .map(|c| (outpoint(c), c.coin.amount_sat))
            .collect();

        // Round 1: wallet coins only, each once, all candidates.
        let mut seen: HashSet<OutPoint> = HashSet::new();
        let mut spent_sat = 0u64;
        if let Some(r1) = plan.rounds.first() {
            for tx in &r1.txs {
                for i in &tx.inputs {
                    let InputSource::Coin(op) = i.source else {
                        panic!("round 1 spends wallet coins only");
                    };
                    prop_assert!(seen.insert(op), "a coin in two transactions");
                    prop_assert_eq!(candidates.get(&op).copied(), Some(i.amount_sat));
                    spent_sat += i.amount_sat;
                }
            }
        }
        prop_assert_eq!(seen.len(), plan.coins);
        prop_assert_eq!(spent_sat, plan.total_in_sat);
        // P6-X61 C1: spendable unconfirmed coins under the threshold too
        // small to move count as uneconomic; they are no candidates.
        let unconfirmed_dust: Vec<u64> = coins.iter()
            .filter(|c| c.coin.flags & (FLAG_IMMATURE | FLAG_FUTURE_LOCKED | FLAG_ASSET | FLAG_FROZEN) == 0)
            .filter(|c| matches!(c.coin.status, TxStatus::Pending | TxStatus::Instant))
            .filter(|c| c.coin.amount_sat < threshold)
            .filter(|c| !is_economic(c.coin.amount_sat, c.input_size, rate))
            .map(|c| c.coin.amount_sat)
            .collect();
        let uneconomic = plan.uneconomic - unconfirmed_dust.len();
        let uneconomic_sat = plan.uneconomic_sat - unconfirmed_dust.iter().sum::<u64>();
        // P6-X81: a coin auto-frozen as incoming dust is not a candidate —
        // the default plan counts it uneconomic (the spendable gate would
        // otherwise drop it silently); subtract it like the unconfirmed dust.
        let frozen_dust: Vec<u64> = coins.iter()
            .filter(|c| {
                c.coin.flags & FLAG_FROZEN != 0
                    && c.coin.flags & (FLAG_IMMATURE | FLAG_FUTURE_LOCKED | FLAG_ASSET) == 0
                    && c.coin.amount_sat <= DUST_LIMIT_SATS
                    && matches!(
                        c.coin.status,
                        TxStatus::Pending
                            | TxStatus::Instant
                            | TxStatus::Confirmed
                            | TxStatus::Final
                    )
            })
            .map(|c| c.coin.amount_sat)
            .collect();
        let uneconomic = uneconomic - frozen_dust.len();
        let uneconomic_sat = uneconomic_sat - frozen_dust.iter().sum::<u64>();
        // The lone coin of a OneCoin plan is the only candidate neither spent
        // nor counted uneconomic or for a next run.
        let (lone, lone_sat) = if plan.empty_reason == Some(EmptyReason::OneCoin) {
            let rest = candidates.values().sum::<u64>() - uneconomic_sat - plan.left_for_next_run_sat;
            prop_assert!(candidates.values().any(|a| *a == rest), "the rest is one coin");
            (1usize, rest)
        } else {
            (0, 0)
        };
        prop_assert_eq!(seen.len() + uneconomic + plan.left_for_next_run + lone, candidates.len());
        prop_assert_eq!(
            spent_sat + uneconomic_sat + plan.left_for_next_run_sat + lone_sat,
            candidates.values().sum::<u64>()
        );

        // Round 1 keeps the cap (0 counts as 1). The coins left for a next
        // run are the economic unspent ones, none larger than a spent coin;
        // an empty plan leaves none.
        match plan.rounds.first() {
            Some(r1) => prop_assert!(r1.txs.len() <= max_round1_txs.max(1)),
            None => prop_assert_eq!(plan.left_for_next_run, 0),
        }
        if plan.left_for_next_run > 0 {
            let left: Vec<u64> = coins.iter()
                .filter(|c| candidates.contains_key(&outpoint(c)) && !seen.contains(&outpoint(c)))
                .filter(|c| is_economic(c.coin.amount_sat, c.input_size, rate))
                .map(|c| c.coin.amount_sat)
                .collect();
            prop_assert_eq!(left.len(), plan.left_for_next_run);
            let min_spent = plan.rounds[0].txs.iter()
                .flat_map(|t| t.inputs.iter().map(|i| i.amount_sat))
                .min();
            prop_assert!(left.iter().all(|a| Some(*a) <= min_spent));
        }
        // Spendable but unconfirmed coins under the threshold worth moving
        // are counted (P6-X61 C1); every size here is valid.
        let unconfirmed = coins.iter()
            .filter(|c| c.coin.flags & (FLAG_IMMATURE | FLAG_FUTURE_LOCKED | FLAG_ASSET | FLAG_FROZEN) == 0)
            .filter(|c| matches!(c.coin.status, TxStatus::Pending | TxStatus::Instant))
            .filter(|c| c.coin.amount_sat < threshold)
            .filter(|c| is_economic(c.coin.amount_sat, c.input_size, rate))
            .count();
        prop_assert_eq!(plan.skipped_unconfirmed, unconfirmed);
        prop_assert_eq!(plan.bad_input_size, 0);

        // Later rounds: only earlier outputs under the threshold, each once.
        let mut used: BTreeSet<(usize, usize)> = BTreeSet::new();
        for (r, round) in plan.rounds.iter().enumerate().skip(1) {
            for tx in &round.txs {
                for i in &tx.inputs {
                    let InputSource::Output { round: pr, tx: pt } = i.source else {
                        panic!("later rounds spend earlier outputs only");
                    };
                    prop_assert!(pr < r);
                    prop_assert!(used.insert((pr, pt)), "an output spent twice");
                    let out = plan.rounds[pr].txs[pt].output_sat;
                    prop_assert_eq!(i.amount_sat, out);
                    prop_assert!(out < threshold);
                    prop_assert_eq!(i.input_size, dest_input_size);
                }
            }
        }
        // Value: what went in = what comes out + every fee.
        let unspent_out: u64 = plan.rounds.iter().enumerate()
            .flat_map(|(r, round)| round.txs.iter().enumerate().map(move |(t, tx)| ((r, t), tx.output_sat)))
            .filter(|(k, _)| !used.contains(k))
            .map(|(_, v)| v)
            .sum();
        prop_assert_eq!(plan.total_in_sat, unspent_out + plan.total_fee_sat);
        match plan.empty_reason {
            Some(EmptyReason::NoCoins) => prop_assert_eq!(candidates.len() - uneconomic, 0),
            Some(EmptyReason::OneCoin) => prop_assert_eq!(candidates.len() - uneconomic, 1),
            None => prop_assert!(plan.coins >= 2),
        }
    }
}
