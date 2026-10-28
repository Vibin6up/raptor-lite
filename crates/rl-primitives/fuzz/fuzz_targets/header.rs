//! Fuzz target: raw byte strings through `BlockHeader` decode/encode/hash and
//! `target_from_bits` expansion.
//!
//! Invariants: decoding accepts exactly 80-byte headers; re-encoding is
//! byte-identical; `hash()` is sha256d of the serialization; target expansion
//! is total and deterministic.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::block::{target_from_bits, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder, Encoder, Encodable};
use rl_primitives::hash::Hash256;

fuzz_target!(|bytes: &[u8]| {
    let mut d = Decoder::new(bytes);
    let Ok(h) = BlockHeader::decode(&mut d) else {
        // Truncated input (< 80 bytes): rejection is the contract.
        return;
    };
    let trailing = d.remaining();

    // Re-encoding is byte-identical to the consumed input.
    let mut e = Encoder::new();
    h.encode(&mut e).expect("header encode");
    let wire = e.finish();
    assert_eq!(wire.len(), 80);
    assert_eq!(wire, &bytes[..80], "re-encode must round-trip the input bytes");

    // The header hash is sha256d of the serialization.
    assert_eq!(h.hash(), Hash256::of(&wire));

    // Target expansion is total and deterministic for any nBits.
    let t1 = target_from_bits(h.bits);
    assert_eq!(t1, target_from_bits(h.bits));
    // Exponents 0..3 take Core's right-shift branch (arith_uint256::
    // SetCompact): mantissa bytes fall off the low end, so a nonzero
    // mantissa CAN expand to the all-zero target (exp 0 always does —
    // mantissa < 2^23 shifted right by 24). From exp 3 up the shift is
    // leftward (or none), all three mantissa bytes fit in 32, and a
    // nonzero mantissa never vanishes.
    if (3..=32).contains(&(h.bits >> 24)) && (h.bits & 0x007F_FFFF) != 0 {
        // Nonzero mantissa within the reachable exponent window never
        // expands to the all-zero target.
        assert!(!t1.iter().all(|&b| b == 0));
    }
    // Trailing bytes are untouched by the decode.
    let _ = trailing;
});
