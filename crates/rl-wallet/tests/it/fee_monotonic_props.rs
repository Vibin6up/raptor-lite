//! P6-A1b (PLAN §11): a draft's fee never decreases as inputs are added.
//!
//! A draft's miner fee is computed through the single sat/vB↔sat/kB boundary
//! — [`fee_for_size`] on the P2PKH size estimate [`p2pkh_tx_size`] (`draft_send`
//! sizes its fee exactly this way). Each added input costs a fixed
//! `INPUT_SIZE_P2PKH` (148) bytes, so the byte count only grows, and the
//! truncated `size × rate ÷ 1000` fee can only stay level or rise. A user
//! should never see the quoted fee drop after adding an input — this property
//! pins that monotonicity across every rate and output count.
//!
//! (Directed unit tests already pin the presets, the min-relay floor and the
//! 546-sat dust value in `coinselect.rs`; this adds the monotone-across-inputs
//! property they don't state.)

#![allow(clippy::expect_used, clippy::unwrap_used)] // test bodies may panic (clippy.toml intent)

use proptest::prelude::*;
use rl_wallet::coinselect::{FeeRate, INPUT_SIZE_P2PKH, fee_for_size, p2pkh_tx_size};

proptest! {
    #[test]
    fn draft_fee_never_decreases_as_inputs_are_added(
        rate_ix in 0usize..4,
        base in 1usize..=64,
        added in 0usize..=64,
        n_out in 1usize..=4,
    ) {
        // The three presets plus a custom above the min-relay floor.
        let rates = [
            FeeRate::MINIMUM,
            FeeRate::PRIORITY,
            FeeRate::custom(5_000).unwrap(),
            FeeRate::custom(7_777).expect("7 777 >= min relay"),
        ];
        let rate = rates[rate_ix];
        let fee = |n_in: usize| fee_for_size(rate, p2pkh_tx_size(n_in, n_out));

        // Each added input adds exactly 148 B ...
        prop_assert_eq!(
            p2pkh_tx_size(base + added, n_out),
            p2pkh_tx_size(base, n_out) + added * INPUT_SIZE_P2PKH
        );
        // ... so the fee can only stay the same or go up, never drop.
        prop_assert!(
            fee(base + added) >= fee(base),
            "fee dropped adding {} inputs at {:?}: {} -> {}",
            added,
            rate,
            fee(base),
            fee(base + added)
        );
    }
}
