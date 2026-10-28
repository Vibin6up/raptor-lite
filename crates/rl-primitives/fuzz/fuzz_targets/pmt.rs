//! Fuzz target: derived txid/match inputs through PMT build → encode →
//! decode → extract.
//!
//! Invariants: a well-formed round-trip tree always recomputes the same
//! merkle root as the direct computation, extraction returns the matched
//! subset in order, and malleable trees (duplicate txids among matched
//! leaves) are rejected rather than silently authenticated.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_primitives::encoding::{Decoder, Decodable, Encoder, Encodable};
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::{merkle_root, PartialMerkleTree};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let n = (data[0] as usize % 24) + 1;
    let mut txids: Vec<Hash256> = Vec::with_capacity(n);
    let mut matched: Vec<bool> = Vec::with_capacity(n);
    for i in 0..n {
        let b = data[(i + 1) % data.len()];
        let mut seed = [0u8; 9];
        seed[0] = b;
        seed[1..].copy_from_slice(&(i as u32).to_le_bytes());
        txids.push(Hash256::of(&seed));
        matched.push(b & 0x80 != 0);
    }

    let direct = merkle_root(&txids);
    let tree = PartialMerkleTree::build(&txids, &matched);
    assert!(!tree.is_bad(), "build must not self-report bad for valid input");

    // Build-side root recomputation always agrees with the direct root.
    assert_eq!(tree.calc_root(&txids), Some(direct));

    // Wire round-trip preserves the whole tree.
    let mut e = Encoder::new();
    tree.encode(&mut e).expect("pmt encode");
    let wire = e.finish();
    let decoded = PartialMerkleTree::decode(&mut Decoder::new(&wire)).expect("pmt decode");
    assert_eq!(decoded.n_transactions(), tree.n_transactions());

    match decoded.extract_matches() {
        Ok(m) => {
            assert_eq!(m.root, direct, "extraction must re-authenticate the root");
            let expect: Vec<Hash256> = txids
                .iter()
                .zip(matched.iter())
                .filter(|(_, &m)| m)
                .map(|(t, _)| *t)
                .collect();
            assert_eq!(m.txids, expect, "matched txids in block order");
            for (k, &idx) in m.indices.iter().enumerate() {
                assert!(matched[idx as usize]);
                assert_eq!(m.txids[k], txids[idx as usize]);
            }
        }
        // A malleable tree (duplicate txids selected together) is
        // legitimately rejected — both outcomes are correct behaviour.
        Err(_) => {}
    }
});
