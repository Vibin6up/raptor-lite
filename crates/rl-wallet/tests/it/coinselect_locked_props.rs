//! P6-A1b (PLAN §11): coin selection never selects a locked, future-locked or
//! excluded coin, and never returns change below dust.
//!
//! `coinselect.rs`'s `selection_invariants` property already asserts both halves
//! (never an excluded coin via `is_spendable`, and change ≥ dust or absent) —
//! but its flag strategy is `0..7`, which can only set the three low bits
//! (IMMATURE=1, FUTURE_LOCKED=2, ASSET=4). The FROZEN bit (`FLAG_FROZEN` == 8)
//! — a *locked* coin — is never generated there, so "never selects a locked
//! coin" was never actually stress-tested. This property widens the flag space
//! to the full four-bit range (`0..16`, every combination incl. FROZEN and
//! FROZEN-with-others) across all seven tx statuses and re-asserts:
//!
//!   * no selected coin carries any exclusion flag (`FROZEN` | `FUTURE_LOCKED`
//!     | `ASSET` | `IMMATURE`) and has a live status — i.e. is spendable;
//!   * change is either ≥ `DUST_P2PKH` or absent (never a sub-dust output).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test bodies may panic (clippy.toml intent)

use proptest::prelude::*;
use rl_primitives::tx::{OutPoint, Txid};
use rl_wallet::coinselect::{Coin, DUST_P2PKH, FeeRate, SelectError, select};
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

        match select(&coins, target, FeeRate::NORMAL, Some(7)) {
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
}
