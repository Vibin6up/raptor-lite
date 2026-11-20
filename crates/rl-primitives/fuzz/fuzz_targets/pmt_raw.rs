//! Fuzz target: `pmt_raw` — `PartialMerkleTree::decode` on ARBITRARY wire
//! bytes (finding 017 item 3). The `pmt` target feeds trees the builder
//! made itself; this one feeds the raw decoder the shape the network
//! hand reaches (rl-p2p's bounded decoder hands it peer bytes).
//!
//! Invariant: decode is total over arbitrary input — a typed error or a
//! tree, never a panic; and a decoded tree re-encodes to a form that
//! re-decodes to the same tree (the encoding is the inverse of the
//! decoding).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::encoding::{Decoder, Decodable, Encoder, Encodable};
use rl_primitives::merkle::PartialMerkleTree;

fuzz_target!(|data: &[u8]| {
    let decoded = match PartialMerkleTree::decode(&mut Decoder::new(data)) {
        Ok(t) => t,
        Err(_) => return, // typed rejection: truncated / malformed
    };
    // A decoded tree re-encodes and re-decodes to itself.
    let mut e = Encoder::new();
    decoded.encode(&mut e).expect("a decoded tree must re-encode");
    let wire = e.finish();
    let again = PartialMerkleTree::decode(&mut Decoder::new(&wire))
        .expect("the re-encoded tree must re-decode");
    assert_eq!(again.n_transactions(), decoded.n_transactions(), "leaf count round-trip");
    assert_eq!(again.is_bad(), decoded.is_bad(), "bad flag round-trip");
});
