//! P6-A1b (PLAN §11): coin selection never selects a locked, future-locked or
//! excluded coin, and never returns change below dust.
//!
//! `coinselect.rs`'s `selection_invariants` property already generates flags
//! `0..16` over all seven tx statuses and asserts both halves (never an
//! excluded coin via `is_spendable`, and change ≥ dust or absent) — but it
//! checks exclusion *through* `is_spendable`, so it would still pass if that
//! method's mask drifted (e.g. with `FLAG_FROZEN` dropped from it). This
//! property additionally checks the flag bits directly, so it catches such a
//! drift in `is_spendable`, and re-asserts:
//!
//!   * no selected coin carries any exclusion flag (`FROZEN` | `FUTURE_LOCKED`
//!     | `ASSET` | `IMMATURE`) and has a live status — i.e. is spendable;
//!   * change is either ≥ `DUST_P2PKH` or absent (never a sub-dust output).
//!
//! P6-M4b extends the same rules to `select_fee_included` (fee included:
//! the typed `total` is the total sent, fee out of the recipient output):
//! the structural rules hold unchanged, plus the arithmetic — the typed
//! total is what leaves the wallet (`inputs − change == total`, no dropped
//! sub-dust surplus) and the fee is exactly the one sized for the final
//! transaction.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test bodies may panic (clippy.toml intent)

use proptest::prelude::*;
use rl_primitives::tx::{OutPoint, Txid};
use rl_wallet::coinselect::{
    Coin, DUST_P2PKH, FeeRate, SelectError, fee_for_size, select, select_fee_included,
};
use rl_wallet::ledger::{FLAG_ASSET, FLAG_FROZEN, FLAG_FUTURE_LOCKED, FLAG_IMMATURE, TxStatus};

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

proptest! {
    #[test]
    fn locked_and_excluded_coins_are_never_selected(
        // flags 0..16 = the FULL exclusion-bit space (incl. FROZEN=8); status
        // 0..7 = every TxStatus.
        specs in prop::collection::vec((1_000u32..300_000u32, 0u8..16, 0u8..7), 0..12),
        target in 10_000u64..1_000_000u64,
    ) {
        let statuses = [
            TxStatus::Unverified, TxStatus::Pending, TxStatus::Instant,
            TxStatus::Confirmed, TxStatus::Final, TxStatus::Conflicted,
            TxStatus::Dropped,
        ];
        let coins: Vec<Coin> = specs.iter().enumerate()
            .map(|(i, (amt, fl, st))| coin(i as u8, *amt as u64, statuses[*st as usize], *fl as u32))
            .collect();

        match select(&coins, target, FeeRate::PRIORITY, Some(7)) {
            Err(SelectError::InsufficientFunds { .. }) => {
                // Nothing was selected; the invariant holds vacuously.
            }
            Err(e) => panic!("unexpected error: {e:?}"),
            Ok(sel) => {
                for c in &sel.coins {
                    // A locked (frozen), future-locked, asset or immature coin,
                    // or a dead-status coin, never enters a selection.
                    prop_assert!(c.is_spendable(), "selected a locked/excluded coin: {:?}", c);
                    prop_assert!(
                        (c.flags & (FLAG_FROZEN | FLAG_FUTURE_LOCKED | FLAG_ASSET | FLAG_IMMATURE)) == 0,
                        "selected coin with exclusion flags: {:?}",
                        c
                    );
                }
                // Never a sub-dust change output.
                prop_assert!(sel.change_sat == 0 || sel.change_sat >= DUST_P2PKH);
            }
        }
    }

    // P6-M4b: fee included obeys the same structural rules, and the
    // arithmetic adds up: the typed total is what leaves the wallet (no
    // dropped sub-dust surplus in this mode), and the fee is exactly the
    // one sized for the final transaction.
    #[test]
    fn fee_included_selection_respects_the_same_rules(
        specs in prop::collection::vec((1_000u32..300_000u32, 0u8..16, 0u8..7), 0..12),
        total in 10_000u64..1_000_000u64,
    ) {
        let statuses = [
            TxStatus::Unverified, TxStatus::Pending, TxStatus::Instant,
            TxStatus::Confirmed, TxStatus::Final, TxStatus::Conflicted,
            TxStatus::Dropped,
        ];
        let coins: Vec<Coin> = specs.iter().enumerate()
            .map(|(i, (amt, fl, st))| coin(i as u8, *amt as u64, statuses[*st as usize], *fl as u32))
            .collect();

        match select_fee_included(&coins, total, FeeRate::PRIORITY, Some(7)) {
            Err(SelectError::InsufficientFunds { required, available }) => {
                // A shortfall report: spendable coins only, and at least
                // the typed total is required (a change send needs
                // total + dust; an exact match would need total).
                let avail: u64 = coins.iter()
                    .filter(|c| c.is_spendable())
                    .map(|c| c.amount_sat)
                    .sum();
                prop_assert_eq!(available, avail);
                prop_assert!(required >= total, "required {required} < total {total}");
            }
            Err(e) => panic!("unexpected error: {e:?}"),
            Ok(sel) => {
                for c in &sel.coins {
                    prop_assert!(c.is_spendable(), "selected a locked/excluded coin: {c:?}");
                    prop_assert!(
                        (c.flags & (FLAG_FROZEN | FLAG_FUTURE_LOCKED | FLAG_ASSET | FLAG_IMMATURE)) == 0,
                        "selected coin with exclusion flags: {c:?}"
                    );
                }
                // Never a sub-dust change output.
                prop_assert!(sel.change_sat == 0 || sel.change_sat >= DUST_P2PKH);
                prop_assert_eq!(sel.change_index, (sel.change_sat > 0).then_some(7));
                // The typed total is what leaves the wallet — no dropped
                // sub-dust surplus in this mode (absorbing one would make
                // more than the typed total leave).
                prop_assert_eq!(sel.dropped_change_sat, 0);
                prop_assert_eq!(sel.inputs_sat - sel.change_sat, total);
                // The fee is exactly the one sized for the final tx, and
                // it never eats the whole typed total (the caller
                // separately refuses recipient shares below dust).
                prop_assert_eq!(
                    sel.fee_sat,
                    fee_for_size(FeeRate::PRIORITY, sel.size_bytes)
                );
                prop_assert!(sel.fee_sat <= total, "fee {} > total {total}", sel.fee_sat);
            }
        }
    }
}
