//! Chain work math (spec 03 / spec 02 — the nBits ↔ target mirror of Core).
//!
//! Per-block proof follows Core's `GetBlockProof`: with `t = SetCompact(nBits)`
//! the 256-bit target (0 when the compact form overflows or is zero),
//!
//! ```text
//! work(t) = (~t) / t + 1        (t = 0 → 0)
//! ```
//!
//! Node-verified (develop@458a069): summing `work` over headers 0..2101 from
//! `test-vectors/headers/genesis_2100.json` reproduces the node's cumulative
//! chain work at 2101 exactly (`0xc0219db05`), and the checkpoint chainworks
//! in [`crate::store::checkpoints`] were captured the same way.

use rl_primitives::block::target_from_bits;

use crate::store::error::U256;

/// Per-block chain work for a header with difficulty `bits`.
///
/// Zero target (overflowing / zero compact form) yields zero work — such a
/// header proves nothing.
pub fn block_work(bits: u32) -> U256 {
    let t = U256::from_be_bytes(target_from_bits(bits));
    if t.is_zero() {
        return U256::ZERO;
    }
    (U256::MAX - t) / t + U256::ONE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Node-verified per-block proofs (develop@458a069, heights 0/10/59/60/100
    /// of the genesis vector): the formula reproduces each exactly.
    #[test]
    fn per_block_proof_matches_node() {
        // (nBits, expected work) — node RPC `getblock.chainwork` deltas.
        for (bits, expected) in [
            (0x2000_1fffu32, 0x800u64),
            (0x2000_ffffu32, 0x100u64),
            (0x1f0d_1d0bu32, 0x1385u64),
            (0x1f06_f8e0u32, 0x24b7u64),
        ] {
            assert_eq!(block_work(bits), U256::from(expected), "bits={bits:#x}");
        }
        // Zero / degenerate compact forms: no work.
        assert_eq!(block_work(0), U256::ZERO);
        assert_eq!(block_work(0x21_00_00_00), U256::ZERO); // overflow flag → 0
    }

    /// Cumulative chain work over the full genesis vector (0..2101) matches
    /// the node-captured value at height 2101: `0xc0219db05`.
    #[test]
    fn cumulative_work_matches_node_oracle() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-vectors/headers/genesis_2100.json"
        ))
        .expect("vector file");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("json");
        let headers = v["headers"].as_array().expect("headers array");
        let mut total = U256::ZERO;
        for h in headers {
            let bits =
                u32::from_str_radix(h["bits"].as_str().unwrap().trim_start_matches("0x"), 16)
                    .expect("bits");
            total += block_work(bits);
        }
        assert_eq!(total, U256::from(0x000c_0219_db05u64));
    }
}
