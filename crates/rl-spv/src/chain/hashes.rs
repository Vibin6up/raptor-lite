//! Hash byte-order helpers for `rl-spv` (see also `docs/spec/ERRATA.md`,
//! 2026-10-29 P2-A2 entry).
//!
//! The frozen `rl-primitives` contract (P0-06) keeps the two
//! representations of one hash in different byte orders:
//! [`rl_primitives::block::BlockHeader::hash`] (via `Hash256::of`) holds the
//! *display* byte string — the bytes of the string Core prints — while a hash
//! field decoded from the wire
//! ([`rl_primitives::block::BlockHeader::prev_block`]) keeps Core's raw
//! serialization
//! bytes, a byte reversal of the display form (the P1-A1 vectors pin both
//! sides independently: record N+1's wire `prev_block` is the
//! computation-order `sha256d` of record N, i.e. the reversal of the
//! recorded display string).
//!
//! `rl-spv` therefore performs **all** hash equality in display byte order
//! — node keys, anchor/pin hashes, and the embedded checkpoint constants
//! already are — and normalizes a decoded `prev_block` exactly once at
//! ingest with [`wire_to_display`].

use rl_primitives::block::BlockHash;

/// Convert a wire-ordered hash (as held by a decoded header field such as
/// `rl_primitives::block::BlockHeader::prev_block`) to the display byte order
/// used by `BlockHeader::hash` and the embedded checkpoint constants.
///
/// The zero hash is a fixed point (a reversed all-zero byte array is
/// all-zero).
pub fn wire_to_display(h: &BlockHash) -> BlockHash {
    let b = h.as_bytes();
    let mut r = [0u8; 32];
    for i in 0..32 {
        r[i] = b[31 - i];
    }
    BlockHash::from_stored(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::Hash256;

    #[test]
    fn wire_to_display_is_involution() {
        let d = Hash256::of(b"raptor");
        let w = wire_to_display(&d);
        assert_ne!(d, w, "a non-zero hash must actually be reversed");
        assert_eq!(wire_to_display(&w), d);
        assert_eq!(wire_to_display(&BlockHash::ZERO), BlockHash::ZERO);
    }
}
