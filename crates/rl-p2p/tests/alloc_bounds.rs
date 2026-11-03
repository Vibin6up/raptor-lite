//! P3-H11 (Fable F21) — bounded decoder pre-allocations.
//!
//! Every list-count decoder caps its `Vec::with_capacity` at
//! `count.min(remaining / MIN_ELEMENT_BYTES)`, so a maximal count prefix with
//! no elements fails fast with `DecodeError::Truncated` instead of reserving
//! hundreds of MB first (a 4 MiB frame can name 1,000,000 elements). Decoding
//! results are unchanged — see `mnlistdiff_round_trip_unchanged` and the
//! vector suite.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use rl_p2p::cmd::Command;
use rl_p2p::finality::{IsLock, IsdLock};
use rl_p2p::mn::{CbTx, DynamicBitset, MnListDiff, QuorumRef, QuorumUpdateVoteVec, SmlEntry};
use rl_p2p::payload::Payload;
use rl_p2p::pmt::PartialMerkleTree;
use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;

/// The list-count bound shared by every decoder under test.
const MAX_COUNT: u64 = 1_000_000;

/// Compact-size encoding (the crate's `cs` helpers are `pub(crate)`).
fn cs(n: u64) -> Vec<u8> {
    if n < 0xfd {
        vec![n as u8]
    } else if n <= 0xffff {
        let mut b = vec![0xfd];
        b.extend_from_slice(&(n as u16).to_le_bytes());
        b
    } else if n <= 0xffff_ffff {
        let mut b = vec![0xfe];
        b.extend_from_slice(&(n as u32).to_le_bytes());
        b
    } else {
        let mut b = vec![0xff];
        b.extend_from_slice(&n.to_le_bytes());
        b
    }
}

fn assert_truncated<T: Decodable + std::fmt::Debug>(what: &str, bytes: &[u8]) {
    let err = T::decode(&mut Decoder::new(bytes)).unwrap_err();
    assert!(
        matches!(err, DecodeError::Truncated { .. }),
        "{what}: expected Truncated for a maximal count prefix with no elements, got {err:?}"
    );
}

#[test]
fn cbtx_maximal_extra_length_is_truncated() {
    // n32bitVersion = (rtype 1 << 16) | version 3 → the extra payload is
    // present; then an empty tx and the maximal extra length.
    let mut b = Vec::new();
    b.extend_from_slice(&((1u32 << 16) | 3).to_le_bytes());
    b.push(0); // vin cs 0
    b.push(0); // vout cs 0
    b.extend_from_slice(&0u32.to_le_bytes()); // lock_time
    b.extend(cs(MAX_COUNT));
    assert_truncated::<CbTx>("cbtx extra", &b);
}

#[test]
fn dynbitset_maximal_bit_count_is_truncated() {
    // Maximal bit count (MAX_LIST_COUNT * 8) names 1,000,000 bytes.
    assert_truncated::<DynamicBitset>("dynbitset", &cs(8_000_000));
}

#[test]
fn vote_vec_maximal_count_is_truncated() {
    assert_truncated::<QuorumUpdateVoteVec>("quorum update votes", &cs(MAX_COUNT));
}

#[test]
fn islock_maximal_input_count_is_truncated() {
    assert_truncated::<IsLock>("islock inputs", &cs(MAX_COUNT));
}

#[test]
fn isdlock_maximal_input_count_is_truncated() {
    let mut b = vec![1u8]; // version
    b.extend(cs(MAX_COUNT));
    assert_truncated::<IsdLock>("isdlock inputs", &b);
}

#[test]
fn pmt_maximal_hash_count_is_truncated() {
    let mut b = 0u32.to_le_bytes().to_vec(); // total_transactions
    b.extend(cs(1 << 20)); // maximal hash count (MAX_PMT_HASHES)
    assert_truncated::<PartialMerkleTree>("pmt hashes", &b);
}

#[test]
fn pmt_maximal_flag_byte_count_is_truncated() {
    let mut b = 0u32.to_le_bytes().to_vec(); // total_transactions
    b.push(0); // hashes cs 0
    b.extend(cs(1 << 17)); // maximal flag bytes ((1 << 20) / 8)
    assert_truncated::<PartialMerkleTree>("pmt flag bytes", &b);
}

#[test]
fn headers_maximal_count_is_truncated() {
    let err = Payload::decode(&Command::new("headers").unwrap(), &cs(MAX_COUNT)).unwrap_err();
    assert!(
        matches!(err, DecodeError::Truncated { .. }),
        "headers: expected Truncated, got {err:?}"
    );
}

/// An `mnlistdiff` prefix: base + block hash, minimal PMT, minimal CbTx
/// (version 1, no extra), then the four list counts.
fn diff_prefix(n_del: u64, n_mns: u64, n_delq: u64, n_newq: u64) -> Vec<u8> {
    let mut b = vec![0u8; 64]; // base_block_hash + block_hash
    b.extend(0u32.to_le_bytes()); // mtree total_transactions
    b.push(0); // mtree hashes cs 0
    b.push(0); // mtree flags cs 0
    b.extend(1u32.to_le_bytes()); // cbtx n32bit_version = 1 (no extra)
    b.push(0); // vin cs 0
    b.push(0); // vout cs 0
    b.extend(0u32.to_le_bytes()); // lock_time
    b.extend(cs(n_del));
    b.extend(cs(n_mns));
    b.extend(cs(n_delq));
    b.extend(cs(n_newq));
    b
}

#[test]
fn mnlistdiff_maximal_deleted_mns_is_truncated() {
    assert_truncated::<MnListDiff>("deletedMNs", &diff_prefix(MAX_COUNT, 0, 0, 0));
}

#[test]
fn mnlistdiff_maximal_mn_list_is_truncated() {
    assert_truncated::<MnListDiff>("mnList", &diff_prefix(0, MAX_COUNT, 0, 0));
}

#[test]
fn mnlistdiff_maximal_deleted_quorums_is_truncated() {
    assert_truncated::<MnListDiff>("deletedQuorums", &diff_prefix(0, 0, MAX_COUNT, 0));
}

#[test]
fn mnlistdiff_maximal_new_quorums_is_truncated() {
    // The F21 headline: n_newq = 1,000,000 used to reserve ~300 MB before
    // failing. Assert the error, not memory.
    assert_truncated::<MnListDiff>("newQuorums", &diff_prefix(0, 0, 0, MAX_COUNT));
}

/// Capping the pre-allocation must not change decoding results: a normal
/// `mnlistdiff` still round-trips byte-for-byte.
#[test]
fn mnlistdiff_round_trip_unchanged() {
    let d = MnListDiff {
        base_block_hash: Hash256::of(b"base"),
        block_hash: Hash256::of(b"block"),
        mtree: PartialMerkleTree {
            total_transactions: 0,
            hashes: vec![],
            node_flags: vec![],
        },
        cb_tx: CbTx {
            n32bit_version: 1,
            vin: vec![],
            vout: vec![],
            lock_time: 0,
            extra: vec![],
        },
        deleted_mns: vec![Hash256::of(b"del-mn")],
        mn_list: vec![SmlEntry {
            pro_reg_tx_hash: Hash256::of(b"pro-reg"),
            confirmed_hash: Hash256::of(b"confirmed"),
            service: [7; 16],
            port: 12021,
            pub_key_operator: [9; 48],
            key_id_voting: [4; 20],
            is_valid: true,
        }],
        deleted_quorums: vec![QuorumRef {
            llmq_type: 100,
            hash: Hash256::of(b"quorum"),
        }],
        new_quorums: vec![],
    };
    let mut e = Encoder::new();
    d.encode(&mut e).unwrap();
    let bytes = e.finish();
    let back = MnListDiff::decode(&mut Decoder::new(&bytes)).unwrap();
    assert_eq!(d, back);
}
