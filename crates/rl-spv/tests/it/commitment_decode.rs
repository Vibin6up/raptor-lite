//! P3-Q1 — every quorum commitment in the mainnet full-diff vector
//! (`test-vectors/mnlistdiff/full_base0_tip.json`) decodes via
//! `QuorumCommitment::decode`, consumes exactly its bytes, and re-encodes
//! identically.
//!
//! Before this card the validator whitelisted llmqType 100/101 (regtest),
//! so all 56 mainnet commitments (types 1–4) were rejected (ERRATA
//! P3-A1-1). Core's `CFinalCommitment` has no such check, so the whitelist
//! is gone; the version check (1|2) remains.
//
// Clippy's `allow-unwrap-in-tests` (clippy.toml) only covers `#[test]`
// functions; the helpers below also panic on mismatch, so the file-level
// allow restores that policy for them.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeSet;
use std::path::PathBuf;

use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::special::QuorumCommitment;

fn vector_file(rel: &str) -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(rel);
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parsing {path:?}: {e}"))
}

fn from_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "odd-length hex {s:?}");
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).unwrap_or_else(|e| panic!("bad hex {s:?}: {e}"))
        })
        .collect()
}

#[test]
fn mainnet_full_vector_commitments_decode_and_roundtrip() {
    let v = vector_file("test-vectors/mnlistdiff/full_base0_tip.json");
    let qs = v["new_quorums"].as_array().expect("new_quorums array");
    assert_eq!(qs.len(), 56, "all 56 commitments of the LOCK-pinned vector");

    let mut types = BTreeSet::new();
    for q in qs {
        let label = q["quorum_hash"].as_str().unwrap_or("<no hash>");
        let raw = from_hex(q["raw_hex"].as_str().expect("raw_hex"));
        // decode consumes exactly the commitment's bytes
        let mut d = Decoder::new(&raw);
        let qc = QuorumCommitment::decode(&mut d)
            .unwrap_or_else(|e| panic!("commitment {label} must decode: {e:?}"));
        assert!(d.is_finished(), "{label}: exact consumption");
        // re-encodes byte-identically
        let mut e = Encoder::new();
        qc.encode(&mut e).unwrap();
        assert_eq!(e.finish(), raw, "{label}: round-trip");
        types.insert(raw[2]); // llmqType sits at byte 2 (after u16 version)
    }

    // The vector must actually exercise a non-regtest type, so the test
    // stays meaningful if the vector ever drifts to 100/101 only.
    assert!(
        types.iter().any(|t| *t != 100 && *t != 101),
        "vector covers mainnet llmqTypes, saw {types:?}"
    );
}
