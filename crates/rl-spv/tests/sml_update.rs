//! SML update tests (card P5-G-F1).
//!
//! Core's `BuildSimplifiedDiff` (`src/evo/deterministicmns.cpp:397-422`,
//! develop@458a069) puts an entry into `mnList` when it is new relative to
//! the base OR when its fields changed — an update arrives as a re-add
//! (DIP-0004: "new or updated"). So [`apply_diff_with_root`] must replace
//! the stored entry when the diff's `mnList` carries a `proRegTxHash` that
//! is already in the base state, while keeping `DuplicateEntry` only for a
//! hash that appears twice inside one diff's own `mnList`.
//!
//! The diffs here are synthetic: a v3 coinbase carrying a `CoinbaseV2`
//! extra payload with self-computed roots, proven by a two-transaction
//! partial merkle tree whose only match is the coinbase itself.
//
// Clippy's `allow-expect-in-tests` (clippy.toml) only covers code inside
// `#[test]` functions; the helpers below also panic on mismatch, so the
// file-level allow restores that policy for them.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use rl_p2p::mn::{CbTx, MnListDiff, SmlEntry as WireSmlEntry};
use rl_p2p::pmt::PartialMerkleTree as WirePmt;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::PartialMerkleTree;
use rl_primitives::special::{self, SmlEntry};
use rl_primitives::tx::{CoinbaseV2, OutPoint, TxIn, TxOut};
use rl_spv::sml::{SmlError, SmlState, apply_diff_with_root, cbtx_proof_root};

fn block_1() -> Hash256 {
    Hash256::of(b"p5-g-f1 block one")
}
fn block_2() -> Hash256 {
    Hash256::of(b"p5-g-f1 block two")
}

/// A deterministic smartnode entry. `pro` identifies it (its proRegTxHash
/// is `[pro; 32]`); `variant` varies the other fields so entries sharing a
/// `pro` still differ in content; `valid` sets the validity flag.
fn entry(pro: u8, variant: u8, valid: bool) -> WireSmlEntry {
    WireSmlEntry {
        pro_reg_tx_hash: Hash256::from_stored([pro; 32]),
        confirmed_hash: Hash256::of(&[variant; 32]),
        service: [variant; 16],
        port: 9900 + variant as u16,
        pub_key_operator: [variant; 48],
        key_id_voting: [variant; 20],
        is_valid: valid,
    }
}

fn to_special(w: &WireSmlEntry) -> SmlEntry {
    SmlEntry {
        pro_reg_tx_hash: w.pro_reg_tx_hash,
        confirmed_hash: w.confirmed_hash,
        net_addr: w.service,
        port: w.port,
        operator_pub_key: w.pub_key_operator,
        key_id_voting: w.key_id_voting,
        is_valid: w.is_valid,
    }
}

/// A synthetic v3 coinbase (rtype 1) whose extra payload carries the two
/// given roots.
fn coinbase(mn_root: Hash256, quorum_root: Hash256) -> CbTx {
    let cb = CoinbaseV2 {
        version: 1,
        height: 1467992,
        merkle_root_mnlist: mn_root,
        merkle_root_quorums: quorum_root,
    };
    let mut e = Encoder::new();
    cb.encode(&mut e).expect("coinbase payload encodes");
    CbTx {
        n32bit_version: 3 | (1 << 16),
        vin: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::of(b"p5-g-f1 coinbase prevout"),
                vout: 0xFFFF_FFFF,
            },
            script_sig: vec![0x04, 0x00, 0x00, 0x00],
            sequence: 0,
        }],
        vout: vec![TxOut {
            value: 50 * 100_000_000,
            script: vec![0x6a, 0x03, 0x42, 0x43, 0x53],
        }],
        lock_time: 0,
        extra: e.finish(),
    }
}

/// A synthetic diff: a two-transaction block whose PMT proves the coinbase
/// (exactly one match == the coinbase txid, so step 1 passes with any
/// payload roots), the payload carrying `mn_root`/`quorum_root`, and the
/// given `mn_list`.
fn diff(
    base: Hash256,
    block: Hash256,
    mn_list: Vec<WireSmlEntry>,
    mn_root: Hash256,
    quorum_root: Hash256,
) -> MnListDiff {
    let cb_tx = coinbase(mn_root, quorum_root);
    let mut e = Encoder::new();
    cb_tx.encode(&mut e).expect("cbtx encodes");
    let cb_txid = Hash256::of(&e.finish());
    let pmt = PartialMerkleTree::build(
        &[cb_txid, Hash256::of(b"p5-g-f1 second tx leaf")],
        &[true, false],
    );
    let mut e = Encoder::new();
    pmt.encode(&mut e).expect("pmt encodes");
    let wire = e.finish();
    let mut d = Decoder::new(&wire);
    let mtree = WirePmt::decode(&mut d).expect("pmt decodes to the wire type");
    MnListDiff {
        base_block_hash: base,
        block_hash: block,
        mtree,
        cb_tx,
        deleted_mns: vec![],
        mn_list,
        deleted_quorums: vec![],
        new_quorums: vec![],
    }
}

/// No active quorums: the empty commitment set's root is the zero hash.
fn no_quorums() -> Hash256 {
    special::quorum_merkle_root(&[])
}

/// A base state holding `old`, built from a full (zero-base) diff.
fn base_state(old: &WireSmlEntry) -> SmlState {
    let old_s = to_special(old);
    let full = diff(
        Hash256::ZERO,
        block_1(),
        vec![old.clone()],
        special::sml_merkle_root(&[old_s]),
        no_quorums(),
    );
    apply_diff_with_root(
        &SmlState::empty(),
        &full,
        cbtx_proof_root(&full).expect("full diff verifies"),
        1467992,
    )
    .expect("full diff applies to a fresh state")
}

/// (a) The base holds X and the diff re-adds X with one changed field:
/// the apply succeeds, the state holds the new X, and the root check
/// passes against the root of the expected list.
#[test]
fn readded_updated_entry_replaces_the_stored_entry() {
    let old = entry(0x01, 0, true);
    let updated = entry(0x01, 1, false); // same proRegTxHash, one changed field
    assert_eq!(old.pro_reg_tx_hash, updated.pro_reg_tx_hash);

    let base = base_state(&old);
    assert_eq!(base.entry(&old.pro_reg_tx_hash), Some(&to_special(&old)));

    let updated_s = to_special(&updated);
    let updated_root = special::sml_merkle_root(&[updated_s]);
    let incr = diff(
        base.block_hash(),
        block_2(),
        vec![updated.clone()],
        updated_root,
        no_quorums(),
    );
    let after = apply_diff_with_root(
        &base,
        &incr,
        cbtx_proof_root(&incr).expect("incremental diff verifies"),
        1467993,
    )
    .expect("an updated smartnode in the diff replaces the stored entry");

    assert_eq!(
        after.entry(&updated.pro_reg_tx_hash),
        Some(&to_special(&updated)),
        "the stored entry is replaced by the diff's version"
    );
    assert_eq!(after.entries().len(), 1);
    assert_eq!(after.block_hash(), block_2());
    assert_eq!(after.height(), 1467993);
    // The root check `apply_diff_with_root` enforced ran against the
    // expected (post-update) list's root.
    assert_eq!(
        special::sml_merkle_root(&after.entries().values().cloned().collect::<Vec<_>>()),
        updated_root
    );
}

/// (b) The same proRegTxHash twice in one diff's `mnList` still gives
/// `DuplicateEntry` (before any root check).
#[test]
fn the_same_hash_twice_in_one_diff_is_still_a_duplicate() {
    let old = entry(0x02, 0, true);
    let base = base_state(&old);

    let first = entry(0x02, 1, false);
    let second = entry(0x02, 2, true); // same proRegTxHash, different content
    assert_eq!(first.pro_reg_tx_hash, second.pro_reg_tx_hash);
    let first_s = to_special(&first);
    let dup = diff(
        base.block_hash(),
        block_2(),
        vec![first.clone(), second.clone()],
        special::sml_merkle_root(&[first_s]),
        no_quorums(),
    );
    match apply_diff_with_root(
        &base,
        &dup,
        cbtx_proof_root(&dup).expect("incremental diff verifies"),
        1467993,
    ) {
        Err(SmlError::DuplicateEntry(hex)) => assert_eq!(
            hex,
            first.pro_reg_tx_hash.to_display_hex(),
            "the duplicate is reported by its proRegTxHash"
        ),
        other => panic!("expected DuplicateEntry, got {other:?}"),
    }
}

/// (c) A wrong root after a re-add still gives `SmlRootMismatch`: the
/// coinbase payload claims the OLD list's root while the diff carries the
/// updated entry.
#[test]
fn a_wrong_root_after_a_readd_is_still_a_mismatch() {
    let old = entry(0x03, 0, true);
    let updated = entry(0x03, 1, false);
    let base = base_state(&old);

    let old_s = to_special(&old);
    let bad = diff(
        base.block_hash(),
        block_2(),
        vec![updated.clone()],
        special::sml_merkle_root(&[old_s]), // the old list's root
        no_quorums(),
    );
    match apply_diff_with_root(
        &base,
        &bad,
        cbtx_proof_root(&bad).expect("incremental diff verifies"),
        1467993,
    ) {
        Err(SmlError::SmlRootMismatch { .. }) => {}
        other => panic!("expected SmlRootMismatch, got {other:?}"),
    }
}
