//! The Electrum scripthash for a script — the same definition the
//! gen_checkpoints client in `rl-spv::electrumx` uses (PLAN §4.3: the two
//! crates copy this helper rather than sharing it, because `rl-spv` cannot
//! depend on `rl-electrum`).

use rl_primitives::hash::Hash256;
use rl_primitives::hash::sha256;

/// The Electrum protocol's scripthash parameter for one script: the single
/// SHA256 digest of the script bytes, held in the usual internal (wire)
/// order; send it in display (reversed) hex via [`Hash256::to_display_hex`]
/// / its `Display` (AGENTS.md rule 7 — no other reversal site exists).
#[must_use]
pub fn scripthash_of_script(script: &[u8]) -> Hash256 {
    Hash256::from_stored(sha256(script))
}
