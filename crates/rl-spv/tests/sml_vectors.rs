//! SML vector tests (card P3-A1-1).
//!
//! Decodes `MnListDiff` from the `raw_payload_hex` fields of the vectors in
//! `test-vectors/mnlistdiff/`, runs `rl_spv::sml::apply_diff_with_root`,
//! and checks the recomputed roots against the coinbase payload roots
//! recorded in the vectors and in `verification.json` /
//! `regtest_verification.json`.
//!
//! No vector carries a full block header (the offline capture kept only the
//! compact block), so the block merkle root is taken from
//! [`rl_spv::sml::cbtx_proof_root`] itself; [`rl_spv::sml::apply_diff`]'s
//! header path is covered by a synthetic-header test for the
//! hash-mismatch branch. The mainnet incremental carries no raw payload
//! either (metadata-only capture), so it is cross-checked against the full
//! list instead of being applied.
//
// Clippy's `allow-expect-in-tests` (clippy.toml) only covers code inside
// `#[test]` functions; the vector helpers below also panic on mismatch, so
// the file-level allow restores that policy for them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use rl_p2p::mn::MnListDiff;
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::special;
use rl_spv::sml::{SmlError, SmlState, apply_diff, apply_diff_with_root, cbtx_proof_root};

const REGTEST_FULL: &str = "regtest_full_base0_tip.json";
const REGTEST_INCR: &str = "regtest_incremental_59c1789ab790864e_881f3940d9262036.json";

fn vector_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/mnlistdiff")
}

fn load(name: &str) -> serde_json::Value {
    let path = vector_dir().join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("vector file is valid JSON")
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex pair"))
        .collect()
}

fn h256(display: &str) -> Hash256 {
    Hash256::from_display_hex(display).expect("valid display hash")
}

/// Decode the full wire payload (`base|tip|PMT|cbTx|deleted|list|quorums`)
/// into `MnListDiff` — exactly its canonical serialization.
fn decode_diff(v: &serde_json::Value) -> MnListDiff {
    let hex = v["raw_payload_hex"]
        .as_str()
        .expect("vector carries raw_payload_hex");
    let bytes = hex_bytes(hex);
    let mut d = Decoder::new(&bytes);
    let diff = MnListDiff::decode(&mut d).expect("mnlistdiff decodes from raw_payload_hex");
    assert!(d.is_finished(), "trailing bytes after mnlistdiff");
    diff
}

fn payload_mn_root(v: &serde_json::Value) -> Hash256 {
    h256(
        v["cb_tx"]["cbtx"]["merkle_root_mn_list"]
            .as_str()
            .expect("cbtx mn root"),
    )
}

fn payload_quorum_root(v: &serde_json::Value) -> Hash256 {
    h256(
        v["cb_tx"]["cbtx"]["merkle_root_quorums"]
            .as_str()
            .expect("cbtx quorum root"),
    )
}

fn state_sml_root(state: &SmlState) -> Hash256 {
    special::sml_merkle_root(&state.entries().values().cloned().collect::<Vec<_>>())
}

fn state_quorum_root(state: &SmlState) -> Hash256 {
    special::quorum_merkle_root(&state.quorum_commitments())
}

/// The mainnet full list verifies end to end from a fresh state: coinbase
/// proof (exactly one match == coinbase txid, root = block root), list root
/// and quorum root both equal to the coinbase payload roots, and the list
/// root equals the independent offline recompute in `verification.json`.
#[test]
fn mainnet_full_vector_verifies_end_to_end() {
    let v = load("full_base0_tip.json");
    let diff = decode_diff(&v);
    let n_entries = v["mn_list"].as_array().expect("mn_list").len();
    let n_quorums = v["new_quorums"].as_array().expect("new_quorums").len();

    // Step 1: the PMT proves the coinbase; the proof's root is the block
    // root we feed in (the vector carries no header — see module docs).
    let root = cbtx_proof_root(&diff).expect("coinbase PMT verifies");

    let state = apply_diff_with_root(&SmlState::empty(), &diff, root, 1)
        .expect("mainnet full diff applies to a fresh state");
    assert_eq!(state.entries().len(), n_entries);

    // Every committed quorum landed in its LLMQ type (wire order per type).
    let types: BTreeSet<u8> = v["new_quorums"]
        .as_array()
        .expect("new_quorums")
        .iter()
        .map(|q| {
            q.get("llmqType")
                .or_else(|| q.get("llmq_type"))
                .and_then(|t| t.as_u64())
                .expect("llmqType") as u8
        })
        .collect();
    let stored: usize = types.iter().map(|t| state.quorums(*t).len()).sum();
    assert_eq!(stored, n_quorums);

    // The roots `apply_diff_with_root` enforced, recomputed from the state:
    assert_eq!(state_sml_root(&state), payload_mn_root(&v));
    assert_eq!(state_quorum_root(&state), payload_quorum_root(&v));

    // And the list root equals the independent offline recompute.
    let verification = load("verification.json");
    let full = verification["results"]
        .as_array()
        .expect("results")
        .iter()
        .find(|r| r["file"].as_str() == Some("full_base0_tip.json"))
        .expect("verification.json covers full_base0_tip.json");
    assert_eq!(
        state_sml_root(&state),
        h256(full["sml_merkle_root_calc"].as_str().expect("calc"))
    );
}

/// The stored per-type quorum lists carry Core's wire order — `BuildQuorumsDiff`
/// walks a `std::set<(llmqType, quorumHash)>`, so within each type the list is
/// ascending by stored hash bytes, with no recency implied — and the type-2
/// list holds exactly the §3.9 pool (4 entries; Core caps the active set at
/// `signingActiveQuorumCount`). P3-A2-1 reads these lists, so both facts are
/// pinned here.
#[test]
fn quorum_lists_carry_wire_order_and_the_pool_size() {
    let v = load("full_base0_tip.json");
    let diff = decode_diff(&v);

    // Wire order straight off the payload: within each type block the
    // stored hash bytes are ascending.
    let mut by_type: BTreeMap<u8, Vec<&[u8; 32]>> = BTreeMap::new();
    for fc in &diff.new_quorums {
        by_type
            .entry(fc.llmq_type)
            .or_default()
            .push(fc.quorum_hash.as_bytes());
    }
    for (t, hashes) in &by_type {
        assert!(!hashes.is_empty());
        for w in hashes.windows(2) {
            assert!(
                w[0] < w[1],
                "type-{t} list must be ascending by stored hash bytes"
            );
        }
    }

    // The applied state keeps that same wire order (what callers read).
    let state = apply_diff_with_root(
        &SmlState::empty(),
        &diff,
        cbtx_proof_root(&diff).expect("coinbase PMT verifies"),
        1,
    )
    .expect("mainnet full diff applies to a fresh state");
    let t1 = state.quorums(1);
    assert!(!t1.is_empty(), "mainnet full list carries type-1 quorums");
    for w in t1.windows(2) {
        assert!(
            w[0].quorum_hash < w[1].quorum_hash,
            "type-1 state list must be ascending by stored hash bytes"
        );
    }

    // The type-2 list is exactly the §3.9 pool: Core caps the active set
    // at signingActiveQuorumCount (4).
    assert_eq!(
        state.quorums(2).len(),
        4,
        "type-2 list is the §3.9 pool (signingActiveQuorumCount = 4)"
    );
}

/// The regtest full list verifies, its roots match `regtest_verification.json`,
/// and the incremental — whose base is the full's tip — chains onto it.
#[test]
fn regtest_full_chains_into_incremental() {
    let full_v = load(REGTEST_FULL);
    let incr_v = load(REGTEST_INCR);
    assert_eq!(
        full_v["block_hash"].as_str(),
        incr_v["base_block_hash"].as_str(),
        "regtest incremental chains on the full tip"
    );
    let full = decode_diff(&full_v);
    let incr = decode_diff(&incr_v);

    let root1 = cbtx_proof_root(&full).expect("full coinbase PMT verifies");
    let state1 = apply_diff_with_root(&SmlState::empty(), &full, root1, 1)
        .expect("regtest full applies to a fresh state");

    let rv = load("regtest_verification.json");
    assert_eq!(
        state_sml_root(&state1),
        h256(rv["full"]["sml_merkle_root_calc"].as_str().expect("calc"))
    );
    assert_eq!(
        state_quorum_root(&state1),
        h256(
            rv["full"]["quorum_merkle_root_height-desc"]
                .as_str()
                .expect("quorum calc")
        )
    );
    assert_eq!(state_sml_root(&state1), payload_mn_root(&full_v));
    assert_eq!(state_quorum_root(&state1), payload_quorum_root(&full_v));

    // Chain the incremental onto the full's state.
    let root2 = cbtx_proof_root(&incr).expect("incremental coinbase PMT verifies");
    let state2 = apply_diff_with_root(&state1, &incr, root2, 2)
        .expect("regtest incremental applies onto the chained state");
    let after_merge = rv["incremental"]["mn_entries_after_merge"]
        .as_u64()
        .expect("after_merge");
    assert_eq!(state2.entries().len(), after_merge as usize);
    assert_eq!(
        state_sml_root(&state2),
        h256(
            rv["incremental"]["sml_merkle_root_calc"]
                .as_str()
                .expect("calc")
        )
    );
    assert_eq!(state_sml_root(&state2), payload_mn_root(&incr_v));
}

/// The mainnet incremental capture has no `raw_payload_hex` (metadata-only),
/// so it cannot be applied; its contents are cross-checked against the full
/// list captured at the same tip instead: every `mnList` entry appears
/// byte-identical in the full list, and none of its `deletedMNs` does.
#[test]
fn mainnet_incremental_entries_match_full_list() {
    let inc = load("incremental_base1416168_tip.json");
    let full = load("full_base0_tip.json");
    assert_eq!(inc["block_hash"], full["block_hash"], "same tip");

    let full_raw: BTreeSet<String> = full["mn_list"]
        .as_array()
        .expect("full mn_list")
        .iter()
        .map(|e| e["raw_hex"].as_str().expect("raw_hex").to_string())
        .collect();
    let full_keys: BTreeSet<String> = full["mn_list"]
        .as_array()
        .expect("full mn_list")
        .iter()
        .map(|e| {
            e["pro_reg_tx_hash"]
                .as_str()
                .expect("pro_reg_tx_hash")
                .to_string()
        })
        .collect();

    for e in inc["mn_list"].as_array().expect("incr mn_list") {
        let raw = e["raw_hex"].as_str().expect("raw_hex");
        assert!(
            full_raw.contains(raw),
            "incremental mnList entry not byte-identical in the full list"
        );
    }
    for d in inc["deleted_mns"].as_array().expect("deleted_mns") {
        assert!(
            !full_keys.contains(d.as_str().expect("hash")),
            "deleted MN present in the full list"
        );
    }
}

/// One flipped byte per layer fails exactly the check that covers that layer
/// (using the small regtest full vector).
#[test]
fn tamper_cases_fail_the_check_that_detects_them() {
    let v = load(REGTEST_FULL);
    let fresh = SmlState::empty();
    let root = cbtx_proof_root(&decode_diff(&v)).expect("untampered PMT verifies");

    // One flipped byte inside a smartnode entry -> list root mismatch (step 2).
    let mut t = decode_diff(&v);
    t.mn_list[0].pub_key_operator[0] ^= 0xFF;
    match apply_diff_with_root(&fresh, &t, root, 1) {
        Err(SmlError::SmlRootMismatch { .. }) => {}
        other => panic!("expected SmlRootMismatch, got {other:?}"),
    }

    // One flipped byte inside a quorum public key -> quorum root mismatch (step 3).
    let mut t = decode_diff(&v);
    t.new_quorums[0].quorum_public_key[0] ^= 0xFF;
    match apply_diff_with_root(&fresh, &t, root, 1) {
        Err(SmlError::QuorumRootMismatch { .. }) => {}
        other => panic!("expected QuorumRootMismatch, got {other:?}"),
    }

    // One flipped byte inside the PMT -> step 1 fails (bad match or bad root).
    let mut t = decode_diff(&v);
    let mut h0 = *t.mtree.hashes[0].as_bytes();
    h0[0] ^= 0xFF;
    t.mtree.hashes[0] = Hash256::from_stored(h0);
    match apply_diff_with_root(&fresh, &t, root, 1) {
        Err(SmlError::CbTxProofNoMatch)
        | Err(SmlError::CbTxProofManyMatches(_))
        | Err(SmlError::CbTxProofWrongTx { .. })
        | Err(SmlError::InvalidPmt(_))
        | Err(SmlError::MerkleRootMismatch { .. }) => {}
        other => panic!("expected a step-1 failure, got {other:?}"),
    }
}

/// `apply_diff` rejects a header whose hash is not the diff's `blockHash`
/// before any merkle work (the vectors carry no real header).
#[test]
fn apply_diff_rejects_header_hash_mismatch() {
    let diff = decode_diff(&load(REGTEST_FULL));
    let header = BlockHeader {
        version: 0x2000_0000,
        prev_block: Hash256::ZERO,
        merkle_root: Hash256::ZERO,
        time: 0,
        bits: 0,
        nonce: 0,
    };
    match apply_diff(&SmlState::empty(), &diff, &header, 1) {
        Err(SmlError::BlockHashMismatch { .. }) => {}
        other => panic!("expected BlockHashMismatch, got {other:?}"),
    }
}

/// Base discipline: a nonzero base onto a fresh state and a zero base onto a
/// built state are both rejected before any root check.
#[test]
fn base_checks_reject_mismatched_bases() {
    let fresh = SmlState::empty();
    let incr = decode_diff(&load(REGTEST_INCR));
    match apply_diff_with_root(&fresh, &incr, Hash256::ZERO, 1) {
        Err(SmlError::BaseMismatch { .. }) => {}
        other => panic!("expected BaseMismatch, got {other:?}"),
    }

    let full = decode_diff(&load(REGTEST_FULL));
    let root = cbtx_proof_root(&full).expect("PMT verifies");
    let state1 = apply_diff_with_root(&fresh, &full, root, 1).expect("full applies");
    let full_again = decode_diff(&load(REGTEST_FULL));
    match apply_diff_with_root(&state1, &full_again, root, 2) {
        Err(SmlError::BaseMismatch { .. }) => {}
        other => panic!("expected BaseMismatch, got {other:?}"),
    }
}
