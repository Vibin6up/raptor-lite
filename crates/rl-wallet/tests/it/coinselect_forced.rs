//! P6-X78 (option C, the owner, 11-25; wave4-ASSIGN finding 110 Q1): the
//! forced-coin selections. For 48 h after a send the network refused, every
//! new send must spend at least one coin of it, so a retry can only conflict
//! with it. rl-core picks the coin; these selectors guarantee it is spent:
//!
//! - an empty `forced` list is the plain selector, unchanged;
//! - every forced coin is an input, even when another coin covers the
//!   payment alone (largest-first, branch-and-bound and fee-included alike);
//! - the rest is chosen from the other coins by the usual rules;
//! - a forced coin that can never be spent is refused, never dropped.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use rl_primitives::tx::{OutPoint, Txid};
use rl_wallet::coinselect::{
    Coin, DUST_P2PKH, FeeRate, SelectError, fee_for_size, p2pkh_tx_size, select,
    select_fee_included, select_fee_included_forced, select_forced, select_future,
    select_future_forced,
};
use rl_wallet::ledger::{FLAG_FROZEN, TxStatus};

/// One RTM in satoshi.
const RTM: u64 = 100_000_000;

/// One confirmed coin: distinct txid per index, vout 0.
fn coin(i: u8, amount: u64) -> Coin {
    Coin {
        outpoint: OutPoint {
            txid: Txid::from_stored([i; 32]),
            vout: 0,
        },
        amount_sat: amount,
        status: TxStatus::Confirmed,
        flags: 0,
        input_size: rl_wallet::coinselect::INPUT_SIZE_P2PKH,
    }
}

fn spends(sel: &rl_wallet::coinselect::Selection, c: &Coin) -> bool {
    sel.coins.iter().any(|s| s.outpoint == c.outpoint)
}

/// The value balance every selection keeps: inputs = target + fee + change.
fn balanced(sel: &rl_wallet::coinselect::Selection, target: u64) {
    assert_eq!(
        sel.inputs_sat,
        sel.coins.iter().map(|c| c.amount_sat).sum::<u64>(),
        "{sel:?}"
    );
    assert_eq!(
        sel.inputs_sat,
        target + sel.actual_fee(target) + sel.change_sat,
        "{sel:?}"
    );
    assert!(sel.actual_fee(target) >= sel.fee_sat, "{sel:?}");
    assert!(
        sel.change_sat == 0 || sel.change_sat >= DUST_P2PKH,
        "{sel:?}"
    );
}

#[test]
fn an_empty_forced_list_is_the_plain_selector() {
    let sets: [Vec<Coin>; 3] = [
        vec![coin(1, 30_000_000), coin(2, 5 * RTM)],
        vec![coin(1, 60_000_000), coin(2, 70_000_000), coin(3, 10_000)],
        (1..=40)
            .map(|i| coin(i, u64::from(i) * 1_000_000))
            .collect(),
    ];
    for coins in &sets {
        for target in [25_000_000u64, RTM, 3 * RTM] {
            for rate in [FeeRate::MINIMUM, FeeRate::PRIORITY] {
                assert_eq!(
                    select_forced(coins, &[], target, rate, Some(7)),
                    select(coins, target, rate, Some(7))
                );
                assert_eq!(
                    select_future_forced(coins, &[], target, rate, Some(7), 84),
                    select_future(coins, target, rate, Some(7), 84)
                );
                assert_eq!(
                    select_fee_included_forced(coins, &[], target, rate, Some(7)),
                    select_fee_included(coins, target, rate, Some(7))
                );
            }
        }
    }
}

#[test]
fn a_forced_coin_is_spent_when_a_larger_coin_covers_alone() {
    // The free pick takes the 5 RTM coin alone; the forced coin covers the
    // payment by itself, so it is the whole selection.
    let small = coin(1, 30_000_000);
    let big = coin(2, 5 * RTM);
    let coins = vec![small.clone(), big.clone()];
    let free = select(&coins, 25_000_000, FeeRate::MINIMUM, Some(0)).unwrap();
    assert!(!spends(&free, &small), "{free:?}");
    let sel = select_forced(
        &coins,
        std::slice::from_ref(&small),
        25_000_000,
        FeeRate::MINIMUM,
        Some(0),
    )
    .unwrap();
    assert!(spends(&sel, &small), "{sel:?}");
    assert!(!spends(&sel, &big), "nothing more than needed: {sel:?}");
    balanced(&sel, 25_000_000);
}

#[test]
fn a_small_forced_coin_comes_first_and_the_rest_tops_it_up() {
    let small = coin(1, 10_000);
    let big = coin(2, 5 * RTM);
    let mid = coin(3, 2 * RTM);
    let coins = vec![small.clone(), big.clone(), mid.clone()];
    let sel = select_forced(
        &coins,
        std::slice::from_ref(&small),
        RTM,
        FeeRate::MINIMUM,
        Some(0),
    )
    .unwrap();
    assert_eq!(sel.coins[0].outpoint, small.outpoint, "{sel:?}");
    assert_eq!(sel.coins.len(), 2, "the forced coin + the largest: {sel:?}");
    assert!(spends(&sel, &big), "{sel:?}");
    balanced(&sel, RTM);
}

#[test]
fn an_exact_match_around_the_forced_coin_wins() {
    // forced + exact = target + the two-input one-output fee: no change, and
    // a lower fee than largest-first's forced + 10 RTM with change.
    let rate = FeeRate::MINIMUM;
    let target = RTM;
    let fee2 = fee_for_size(rate, p2pkh_tx_size(2, 1));
    let forced = coin(1, 40_000_000);
    let exact = coin(2, target + fee2 - forced.amount_sat);
    let big = coin(3, 10 * RTM);
    let coins = vec![big.clone(), exact.clone(), forced.clone()];
    let sel = select_forced(&coins, std::slice::from_ref(&forced), target, rate, Some(0)).unwrap();
    assert!(spends(&sel, &forced) && spends(&sel, &exact), "{sel:?}");
    assert_eq!(sel.coins.len(), 2, "{sel:?}");
    assert_eq!(sel.change_sat, 0, "{sel:?}");
    balanced(&sel, target);
}

#[test]
fn two_forced_coins_are_both_spent_once() {
    // Each covers the payment alone; both are spent, and a forced coin that
    // is also in the coin list is never an input twice.
    let a = coin(1, 2 * RTM);
    let b = coin(2, 3 * RTM);
    let big = coin(3, 50 * RTM);
    let coins = vec![a.clone(), b.clone(), big.clone()];
    let sel = select_forced(
        &coins,
        &[a.clone(), b.clone(), a.clone()],
        RTM,
        FeeRate::MINIMUM,
        Some(0),
    )
    .unwrap();
    assert_eq!(sel.coins.len(), 2, "{sel:?}");
    assert!(spends(&sel, &a) && spends(&sel, &b), "{sel:?}");
    assert!(!spends(&sel, &big), "{sel:?}");
    balanced(&sel, RTM);
}

#[test]
fn a_fee_included_total_spends_the_forced_coin() {
    let small = coin(1, 10_000);
    let big = coin(2, 5 * RTM);
    let coins = vec![small.clone(), big.clone()];
    let free = select_fee_included(&coins, RTM, FeeRate::MINIMUM, Some(0)).unwrap();
    assert!(!spends(&free, &small), "{free:?}");
    let sel = select_fee_included_forced(
        &coins,
        std::slice::from_ref(&small),
        RTM,
        FeeRate::MINIMUM,
        Some(0),
    )
    .unwrap();
    assert!(spends(&sel, &small) && spends(&sel, &big), "{sel:?}");
    // The typed total leaves the wallet: inputs − change = total.
    assert_eq!(sel.inputs_sat - sel.change_sat, RTM, "{sel:?}");
}

#[test]
fn a_future_spends_the_forced_coin_and_pays_for_its_payload() {
    let small = coin(1, 10_000);
    let big = coin(2, 5 * RTM);
    let coins = vec![small.clone(), big.clone()];
    let sel = select_future_forced(
        &coins,
        std::slice::from_ref(&small),
        RTM,
        FeeRate::MINIMUM,
        Some(0),
        84,
    )
    .unwrap();
    assert!(spends(&sel, &small) && spends(&sel, &big), "{sel:?}");
    let plain = select_forced(
        &coins,
        std::slice::from_ref(&small),
        RTM,
        FeeRate::MINIMUM,
        Some(0),
    )
    .unwrap();
    assert!(
        sel.fee_sat > plain.fee_sat,
        "the payload bytes are paid: {sel:?}"
    );
    balanced(&sel, RTM);
}

#[test]
fn a_forced_coin_that_can_never_be_spent_is_refused() {
    let mut frozen = coin(1, 2 * RTM);
    frozen.flags = FLAG_FROZEN;
    let big = coin(2, 5 * RTM);
    let coins = vec![frozen.clone(), big];
    let forced = std::slice::from_ref(&frozen);
    assert!(matches!(
        select_forced(&coins, forced, RTM, FeeRate::MINIMUM, Some(0)),
        Err(SelectError::InsufficientFunds { .. })
    ));
    assert!(matches!(
        select_fee_included_forced(&coins, forced, RTM, FeeRate::MINIMUM, Some(0)),
        Err(SelectError::InsufficientFunds { .. })
    ));
    assert!(matches!(
        select_future_forced(&coins, forced, RTM, FeeRate::MINIMUM, Some(0), 84),
        Err(SelectError::InsufficientFunds { .. })
    ));
}

#[test]
fn many_coins_with_one_forced_still_spend_it() {
    // The exact search over many coins: the forced coin stays in every
    // subset it tries, and the result always spends it.
    let coins: Vec<Coin> = (1..=60).map(|i| coin(i, u64::from(i) * 997_331)).collect();
    let forced = coins[3].clone();
    for target in [1_000_000u64, 7_654_321, 25_000_000, 400_000_000] {
        for rate in [FeeRate::MINIMUM, FeeRate::PRIORITY] {
            let sel = select_forced(&coins, std::slice::from_ref(&forced), target, rate, Some(1))
                .unwrap();
            assert!(spends(&sel, &forced), "{target} {sel:?}");
            balanced(&sel, target);
        }
    }
}
