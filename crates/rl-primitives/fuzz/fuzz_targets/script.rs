//! Fuzz target: `script` — the script byte parsers (`asset_transfer`,
//! the `is_*` predicates) on ARBITRARY script bytes (finding 017 item
//! 3): a script is whatever a peer's block or a clipboard paste holds.
//!
//! Invariants: no parser panics on any input; a successful
//! `asset_transfer` implies `is_asset_script` (the predicate is the
//! cheap pre-check of the same layout); and the parsers are
//! deterministic on the same bytes.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::script::Script;

fuzz_target!(|data: &[u8]| {
    let s = Script::new(data.to_vec());
    // Every predicate is total and panic-free on raw bytes.
    let _ = s.is_p2pkh();
    let _ = s.is_p2sh();
    let _ = s.is_witness_program();
    let _ = s.is_asset_script();
    // asset_transfer: typed error or success, twice the same.
    let a = s.asset_transfer().is_ok();
    let b = s.asset_transfer().is_ok();
    assert_eq!(a, b, "asset_transfer is deterministic");
    if a {
        assert!(s.is_asset_script(), "a parsed asset transfer is an asset script");
    }
});
