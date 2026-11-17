//! P6-A1b (PLAN §11): amount format→parse round trip in every display unit.
//!
//! The send form displays a balance with [`format_rtm`] (sats → a plain RTM
//! decimal, trailing zeros trimmed) and reads user input with
//! [`parse_rtm_to_sats`] (decimal → sats, ≤ 8 places). These are the display
//! and the input of the same value, so the round trip must be exact: whatever
//! `format_rtm` renders, `parse_rtm_to_sats` reads back to the SAME sats —
//! across every magnitude an amount can display at, from 0 and 1 sat (the
//! smallest) through whole RTM up to `u64::MAX` (well past the 21 B RTM
//! supply cap).
//!
//! Trailing-zero trimming is the subtle edge: `format_rtm(123_000_000)` →
//! `"1.23"`, and the parser must restore the two dropped zeros
//! (`1.23 × 10^8 = 123_000_000`). A strategy over the full `u64` range hits
//! those fractional-trim boundaries as well as the whole-RTM and sub-sat
//! cases.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test bodies may panic (clippy.toml intent)

use proptest::prelude::*;
use rl_gui::vm::send::{format_rtm, parse_rtm_to_sats};

proptest! {
    #[test]
    fn format_parse_round_trip_every_display_unit(
        sats in 0u64..=u64::MAX,
    ) {
        let rendered = format_rtm(sats);
        prop_assert_eq!(
            parse_rtm_to_sats(&rendered),
            Ok(sats),
            "format_rtm({}) -> {} did not parse back to {}",
            sats,
            rendered,
            sats
        );
    }
}
