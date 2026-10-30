//! `gen_checkpoints` pipeline unit tests — fixtures only, **no network**.
//!
//! Covers the two-source agreement logic (byte-level cross-verify, linkage,
//! DGW re-derivation) and the Core-checkpoint-list assertion with synthetic
//! fixtures, plus the pure helpers the run depends on (hex/u256 codecs,
//! table building, warm-window cutting, JSON round-trip, ElectrumX request
//! builders/decoders. The real mainnet run is a card-time step, not a unit
//! test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rl_primitives::{
    block::BlockHeader,
    encoding::{Encodable, Encoder},
    hash::Hash256,
};
use rl_spv::{
    chain::hashes::wire_to_display,
    electrumx::{build_header_batch, decode_header, parse_version_result},
    gen_checkpoints as gencheck,
    pow::{HeaderMeta, PowParams, next_work_required},
    store::{U256, checkpoints::Checkpoint},
};

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

fn hdr(prev: Hash256, bits: u32, time: u32, merkle: Hash256) -> BlockHeader {
    BlockHeader {
        version: 4,
        prev_block: prev,
        merkle_root: merkle,
        time,
        bits,
        nonce: 0xdeadbeef,
    }
}

/// A self-consistent synthetic chain of `n` headers: each header's
/// `prev_block` holds its parent's hash in **wire** order (the raw fetch
/// convention `verify_linkage` compares in — the chain is never normalized),
/// `bits` are what the difficulty engine derives for the parent window,
/// times advance 120 s per block.
fn synthetic_chain(n: usize) -> Vec<BlockHeader> {
    let t0 = 1_700_000_000u32;
    let mut chain: Vec<BlockHeader> = Vec::with_capacity(n);
    for i in 0..n {
        let metas: Vec<HeaderMeta> = chain
            .iter()
            .enumerate()
            .map(|(j, h)| HeaderMeta {
                height: j as u64,
                time: h.time,
                bits: h.bits,
            })
            .collect();
        let bits = if i == 0 {
            PowParams::MAINNET.pow_limit
        } else {
            next_work_required(&metas, &PowParams::MAINNET).0
        };
        let prev = if i == 0 {
            Hash256::ZERO
        } else {
            wire_to_display(&chain[i - 1].hash())
        };
        chain.push(hdr(
            prev,
            bits,
            t0 + i as u32 * 120,
            Hash256::of(&[i as u8; 8]),
        ));
    }
    chain
}

/// Raw 80-byte-per-height blob for a chain (what the fetch phases persist).
fn raw_of(chain: &[BlockHeader]) -> Vec<u8> {
    let mut out = Vec::with_capacity(chain.len() * 80);
    for h in chain {
        let mut e = Encoder::new();
        h.encode(&mut e).unwrap();
        out.extend_from_slice(&e.finish());
    }
    out
}

// ---------------------------------------------------------------------------
// Two-source agreement
// ---------------------------------------------------------------------------

#[test]
fn cross_verify_agrees_on_identical_chains() {
    let a = synthetic_chain(5);
    let b = a.clone();
    assert_eq!(gencheck::cross_verify(&a, &b), Ok(5));
}

#[test]
fn cross_verify_flags_a_single_byte_divergence() {
    let a = synthetic_chain(5);
    let mut b = a.clone();
    b[2].nonce ^= 0x1;
    match gencheck::cross_verify(&a, &b) {
        Err(gencheck::GenError::HeaderMismatch { height, .. }) => assert_eq!(height, 2),
        other => panic!("expected HeaderMismatch at height 2, got {other:?}"),
    }
}

#[test]
fn cross_verify_rejects_length_mismatch() {
    let a = synthetic_chain(5);
    let b = synthetic_chain(6);
    assert!(matches!(
        gencheck::cross_verify(&a, &b),
        Err(gencheck::GenError::LengthMismatch { .. })
    ));
}

#[test]
fn linkage_accepts_a_consistent_chain() {
    let chain = synthetic_chain(4);
    gencheck::verify_linkage(&chain, chain[0].hash()).unwrap();
}

#[test]
fn linkage_rejects_a_wrong_genesis() {
    let chain = synthetic_chain(4);
    match gencheck::verify_linkage(&chain, Hash256::of(b"wrong-genesis")) {
        Err(gencheck::GenError::GenesisMismatch { .. }) => {}
        other => panic!("expected GenesisMismatch, got {other:?}"),
    }
}

#[test]
fn linkage_rejects_a_broken_parent() {
    let mut chain = synthetic_chain(4);
    chain[2].prev_block = Hash256::of(b"not-the-parent");
    match gencheck::verify_linkage(&chain, chain[0].hash()) {
        Err(gencheck::GenError::LinkageBroken { height, .. }) => assert_eq!(height, 2),
        other => panic!("expected LinkageBroken at height 2, got {other:?}"),
    }
}

#[test]
fn dgw_accepts_a_self_consistent_chain() {
    let chain = synthetic_chain(150);
    gencheck::verify_dgw(&chain, &PowParams::MAINNET).unwrap();
}

#[test]
fn dgw_rejects_a_tampered_nbits() {
    let mut chain = synthetic_chain(150);
    chain[100].bits ^= 0x1;
    match gencheck::verify_dgw(&chain, &PowParams::MAINNET) {
        Err(gencheck::GenError::BadNBits { height, .. }) => assert_eq!(height, 100),
        other => panic!("expected BadNBits at height 100, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Table building
// ---------------------------------------------------------------------------

#[test]
fn build_table_picks_grid_and_extras_deduplicated() {
    let chain = synthetic_chain(25_000);
    let table = gencheck::build_table(&chain, 10_000, &[15_000, 20_000]);
    let heights: Vec<u64> = table.iter().map(|c| c.height).collect();
    assert_eq!(heights, vec![0, 10_000, 15_000, 20_000]);
    for c in &table {
        assert_eq!(c.hash, chain[c.height as usize].hash());
    }
    // Window-1 root: the genesis row's Merkle root is its own hash.
    assert_eq!(table[0].merkle_root, chain[0].hash());
}

#[test]
fn build_table_accumulates_chainwork() {
    let chain = synthetic_chain(20_001);
    let table = gencheck::build_table(&chain, 10_000, &[]);
    let work = gencheck::cumulative_work(&chain);
    for c in &table {
        assert_eq!(c.chainwork, work[c.height as usize]);
    }
}

#[test]
fn newest_grid_height_floors_to_the_grid() {
    assert_eq!(gencheck::newest_grid_height(1_462_345, 10_000), 1_460_000);
    assert_eq!(gencheck::newest_grid_height(1_450_000, 10_000), 1_450_000);
    assert_eq!(gencheck::newest_grid_height(9_999, 10_000), 0);
}

#[test]
fn pre_headers_cuts_the_warm_window() {
    let chain = synthetic_chain(100);
    let raw = raw_of(&chain);
    let w = gencheck::pre_headers(&raw, 90, 60).unwrap();
    assert_eq!(w.len(), 60);
    // First window record is height 30.
    let h30 = gencheck::decode_header_at(&raw, 30).unwrap();
    let mut e = Encoder::new();
    h30.encode(&mut e).unwrap();
    assert_eq!(w[0].to_vec(), e.finish());
    // A checkpoint nearer the origin gets a shorter window starting at 0
    // (as the fetch phases produce it, raw ends at the checkpoint).
    let raw_cp = raw_of(&chain[..31]);
    assert_eq!(gencheck::pre_headers(&raw_cp, 30, 60).unwrap().len(), 30);
    // The chain must reach the newest checkpoint.
    assert!(matches!(
        gencheck::pre_headers(&raw, 150, 60),
        Err(gencheck::GenError::WarmWindowTooShort { .. })
    ));
}

// ---------------------------------------------------------------------------
// Core checkpoint list assertion
// ---------------------------------------------------------------------------

fn cp(height: u64) -> Checkpoint {
    Checkpoint {
        height,
        hash: Hash256::of(&[height as u8; 8]),
        nbits: 0x1d00_ffff,
        time: 1_700_000_000 + height as u32,
        chainwork: U256::from(height + 1),
        merkle_root: Hash256::of(&[height.wrapping_mul(7) as u8; 8]),
    }
}

#[test]
fn core_list_assertion_passes_when_included() {
    let table = vec![
        cp(0),
        cp(100_000),
        cp(500_000),
        cp(800_000),
        cp(1_000_000),
        cp(1_234_567),
    ];
    let core: Vec<Checkpoint> = (0..=4).map(|i| table[i]).collect();
    gencheck::assert_core_list(&table, &core).unwrap();
}

#[test]
fn core_list_assertion_reports_missing_height() {
    let table = vec![cp(0), cp(100_000)];
    let core = vec![cp(0), cp(500_000)];
    assert!(matches!(
        gencheck::assert_core_list(&table, &core),
        Err(gencheck::GenError::MissingCoreCheckpoint { height: 500_000 })
    ));
}

#[test]
fn core_list_assertion_reports_field_mismatches() {
    // The merkle root is deliberately not compared: the table carries the
    // ElectrumX `cp_height` prefix root while Core's constants use the old
    // 10k-window construction (P2-A2-F rewrites them; see ERRATA).
    for (i, field) in ["hash", "nBits", "time"].into_iter().enumerate() {
        let core_entry = cp(100_000);
        let mut table_entry = cp(100_000);
        match i {
            0 => table_entry.hash = Hash256::of(b"tampered-hash"),
            1 => table_entry.nbits ^= 0x1,
            _ => table_entry.time += 1,
        }
        let _ = core_entry;
        let res = gencheck::assert_core_list(&[table_entry], &[core_entry]);
        match res {
            Err(gencheck::GenError::CoreCheckpointMismatch { field: f, .. }) => {
                assert_eq!(f, field)
            }
            other => panic!("expected CoreCheckpointMismatch({field}), got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// JSON shape (P2-A2 format) + codecs
// ---------------------------------------------------------------------------

#[test]
fn table_json_roundtrips_and_validates() {
    let cps = vec![cp(0), cp(10_000), cp(20_000)];
    let rows = gencheck::rows_from_checkpoints(&cps);
    let t = gencheck::MainnetTable {
        network: "mainnet".into(),
        provenance: gencheck::Provenance {
            p2p_peers: vec!["1.2.3.4:10226".into()],
            electrum_servers: vec!["x1.raptoreum.com:50001".into()],
            fetched_at: 1_798_000_000,
            tip_height: 1_462_345,
            tip_hash: "ab".repeat(32),
            core_node: "/RaptoreumCore:x.x.x/".into(),
            getblockhash_checks: 147,
            electrum_root_checks: 3,
            spacing: 10_000,
        },
        checkpoints: rows,
        headers: vec!["aa".repeat(80); 60],
    };
    let s = gencheck::to_json(&t).unwrap();
    let back = gencheck::from_json(&s).unwrap();
    assert_eq!(back.checkpoints.len(), 3);
    assert_eq!(back.headers.len(), 60);
}

#[test]
fn table_json_rejects_non_ascending_or_bad_width() {
    let cps = vec![cp(10_000), cp(0)];
    let t = gencheck::MainnetTable {
        network: "mainnet".into(),
        provenance: gencheck::Provenance {
            p2p_peers: vec![],
            electrum_servers: vec![],
            fetched_at: 0,
            tip_height: 0,
            tip_hash: "ab".repeat(32),
            core_node: String::new(),
            getblockhash_checks: 0,
            electrum_root_checks: 0,
            spacing: 10_000,
        },
        checkpoints: gencheck::rows_from_checkpoints(&cps),
        headers: vec![],
    };
    let s = gencheck::to_json(&t).unwrap();
    // from_json validates on parse: non-ascending heights are rejected here.
    assert!(matches!(
        gencheck::from_json(&s),
        Err(gencheck::GenError::Json(_))
    ));

    // A too-short hash fails the width check.
    assert!(!gencheck::is_hex("abc", 64));
    assert!(gencheck::is_hex(&"ab".repeat(32), 64));
}

#[test]
fn u256_hex_roundtrips_known_values() {
    for v in [
        U256::ZERO,
        U256::from(0x800u64),
        U256::from(2u64).pow(U256::from(64u64)) + U256::from(7),
        U256::from_be_bytes([0xff; 32]),
    ] {
        assert_eq!(gencheck::u256_from_hex(&gencheck::u256_hex(&v)).unwrap(), v);
    }
    assert_eq!(gencheck::u256_from_hex("0x0").unwrap(), U256::ZERO);
    assert_eq!(
        gencheck::u256_from_hex("0x800").unwrap(),
        U256::from(0x800u64)
    );
    // Odd-length hex is left-padded, not rejected.
    assert_eq!(
        gencheck::u256_from_hex("0xabc").unwrap(),
        U256::from(0xabcu64)
    );
}

#[test]
fn hash_display_codes_roundtrip() {
    let h = Hash256::of(b"some-bytes");
    let s = gencheck::hash_display(&h);
    assert_eq!(s.len(), 64);
    assert_eq!(gencheck::hash_from_display(&s).unwrap(), h);
}

// ---------------------------------------------------------------------------
// ElectrumX pure builders/decoders
// ---------------------------------------------------------------------------

#[test]
fn electrum_batch_shapes_one_call_per_height() {
    let v = build_header_batch(&[5, 6, 7], 42);
    let arr = v.as_array().expect("batch is a JSON array");
    assert_eq!(arr.len(), 3);
    for (i, call) in arr.iter().enumerate() {
        assert_eq!(call["id"], 42 + i as u64);
        assert_eq!(call["method"], "blockchain.block.header");
        let params = call["params"].as_array().expect("one param per call");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0], i as u64 + 5);
    }
}

#[test]
fn electrum_decode_header_accepts_160_hex_chars() {
    let hex = "ab".repeat(80);
    let bytes = decode_header(&serde_json::json!(hex)).unwrap();
    assert_eq!(bytes, [0xabu8; 80]);
}

#[test]
fn electrum_decode_header_rejects_malformed() {
    assert!(decode_header(&serde_json::json!("ab")).is_err()); // too short
    assert!(decode_header(&serde_json::json!("zz".repeat(80))).is_err()); // non-hex
    assert!(decode_header(&serde_json::json!(123)).is_err()); // not a string
}

#[test]
fn electrum_server_version_parses_both_shapes() {
    // legacy: plain string banner
    assert_eq!(
        parse_version_result(&serde_json::json!("ElectrumX 1.16.0")).unwrap(),
        "ElectrumX 1.16.0"
    );
    // current ElectrumX (>= 1.16): [version, protocol] array
    assert_eq!(
        parse_version_result(&serde_json::json!(["ElectrumX 1.16.0", "1.4"])).unwrap(),
        "ElectrumX 1.16.0"
    );
    // malformed shapes are rejected
    assert!(parse_version_result(&serde_json::json!(null)).is_err());
    assert!(parse_version_result(&serde_json::json!([1, 2])).is_err());
    assert!(parse_version_result(&serde_json::json!([])).is_err());
}

// ---------------------------------------------------------------------------
// A5-1-ER F4 (cmt 283): pin the getheaders/getdata wire bytes
// ---------------------------------------------------------------------------

/// A fixed 32-byte value treated as a **display-order** hash (the bytes as
/// Core prints them). The wire (computation) order is its byte reversal.
fn disp(tag: u8) -> Hash256 {
    let mut b = [0u8; 32];
    b[0] = tag;
    b[1] = tag.wrapping_mul(7);
    b[31] = tag.wrapping_add(1);
    Hash256::from_stored(b)
}

fn rev(b: &[u8]) -> Vec<u8> {
    b.iter().rev().copied().collect()
}

/// GetHeaders wire form: `locator[0]` and `stop` are the byte reversal of
/// the display-order inputs the sync layer produces; a zero stop stays zero.
#[test]
fn getheaders_wire_bytes_are_reversal_of_display_inputs() {
    use rl_p2p::discovery::GetHeaders;
    use rl_primitives::block::BlockHash;
    use rl_spv::chain::hashes::wire_to_display;

    let cursor = disp(0x42); // display order
    let stop = disp(0x77); // display order

    // The consumer-side boundary (sync::fetch) flips display -> wire.
    let req = GetHeaders {
        start_height: 123,
        block_locator: vec![wire_to_display(&cursor)],
        hash_stop: wire_to_display(&stop),
    };
    let mut enc = Encoder::new();
    req.encode(&mut enc).unwrap();
    let b = enc.finish();
    assert_eq!(
        b.len(),
        4 + 1 + 32 + 32,
        "u32 height | count | locator[0] | stop"
    );
    assert_eq!(&b[0..4], &123u32.to_le_bytes(), "start_height LE");
    assert_eq!(b[4], 1, "one locator entry");
    assert_eq!(
        &b[5..37],
        &rev(cursor.as_bytes())[..],
        "locator[0] = reversal of display input"
    );
    assert_eq!(
        &b[37..69],
        &rev(stop.as_bytes())[..],
        "stop = reversal of display input"
    );

    // Zero stop is a fixed point: still 32 zero bytes on the wire.
    let req0 = GetHeaders {
        start_height: 0,
        block_locator: vec![wire_to_display(&cursor)],
        hash_stop: wire_to_display(&BlockHash::ZERO),
    };
    let mut enc = Encoder::new();
    req0.encode(&mut enc).unwrap();
    let b0 = enc.finish();
    assert!(b0[37..69].iter().all(|&x| x == 0), "zero stop stays zero");
}

/// GetData wire form: the inv bytes are the reversal of the display-order
/// base hash for both base kinds — regtest genesis (whose `Params` constant
/// is computation-ordered) and a mainnet checkpoint (A2 table: display) —
/// and a zero hash stays zero.
#[test]
fn getdata_inv_wire_bytes_for_both_base_kinds() {
    use rl_p2p::Payload;
    use rl_p2p::discovery::{Inv, InvType};
    use rl_primitives::block::BlockHash;
    use rl_primitives::network::Params;
    use rl_spv::chain::hashes::wire_to_display;
    use rl_spv::store::checkpoints;

    // Regtest genesis: `Params` constants are computation (wire) order, so
    // the driver's internal display form is one flip away.
    let regtest_genesis_display = wire_to_display(&Params::REGTEST.genesis_hash);
    // Mainnet checkpoint: A2's embedded table is display order.
    let mainnet_cp_display = checkpoints::MAINNET[0].hash; // height 5145

    for disp in [regtest_genesis_display, mainnet_cp_display] {
        // The fetch boundary (A5-1-ER F1) flips display -> wire before
        // encoding the Inv.
        let inv = Inv {
            inv_type: InvType::Block,
            hash: wire_to_display(&disp),
        };
        let bytes = Payload::GetData(vec![inv]).to_vec().unwrap();
        assert_eq!(bytes.len(), 1 + 4 + 32, "count | inv type | hash");
        assert_eq!(bytes[0], 1, "one inv");
        assert_eq!(&bytes[1..5], &2u32.to_le_bytes(), "InvType::Block = 2");
        assert_eq!(
            &bytes[5..37],
            &rev(disp.as_bytes())[..],
            "inv hash = wire (reversed display)"
        );
    }

    // Zero base (a missing checkpoint hash) stays zero on the wire.
    let inv = Inv {
        inv_type: InvType::Block,
        hash: wire_to_display(&BlockHash::ZERO),
    };
    let bytes = Payload::GetData(vec![inv]).to_vec().unwrap();
    assert!(bytes[5..37].iter().all(|&x| x == 0), "zero hash stays zero");
}

// ---------------------------------------------------------------------------
// Byte-order conventions (P2-A5-2): display hex, wire-order linkage
// ---------------------------------------------------------------------------

/// The real mainnet genesis header exactly as fetched (first 80 bytes of
/// `raw_electrum.bin`, verified byte-exact against Core's
/// `getblockheader 0`: version 4, nonce 1130, bits 20001fff, time 1614369600).
const GENESIS_RAW_HEX: &str = "0400000000000000000000000000000000000000000000000000000000000000000000005394264ca7175792acc6512bc1ddbc5b6a087cab0a54ee72ddac6824c28ba48740533960ff1f00206a040000";

fn hex_bytes(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn hash_display_is_plain_hex_of_the_stored_digest() {
    // The stored bytes ARE the display-order digest: display hex is the
    // plain hex of them (no reversal), pinned against the real mainnet
    // genesis (Core RPC `getblockhash 0`).
    let g: [u8; 80] = hex_bytes(GENESIS_RAW_HEX).try_into().unwrap();
    let display = "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0";
    assert_eq!(gencheck::hash_display(&Hash256::of(&g)), display);
    // Round-trip: parsing back yields the identical stored hash.
    assert_eq!(
        gencheck::hash_from_display(display).unwrap(),
        Hash256::of(&g)
    );
    // And there is no hidden flip: parsing a REVERSED string gives a
    // different hash (for a non-palindromic one).
    let h = Hash256::of(b"non-palindrome");
    let d = gencheck::hash_display(&h);
    let reversed: String = d.chars().rev().collect();
    assert_ne!(reversed, d);
    assert_ne!(gencheck::hash_from_display(&reversed).unwrap(), h);
}

/// Three real 80-byte WIRE headers chained by raw prev pointers.
fn raw_header(prev: &[u8; 32], nonce: u32) -> [u8; 80] {
    let mut h = [0u8; 80];
    h[0..4].copy_from_slice(&4u32.to_le_bytes()); // version
    h[4..36].copy_from_slice(prev); // prev_block — raw WIRE bytes
    h[36..68].copy_from_slice(&((nonce * 7u32).to_le_bytes().repeat(8)));
    h[68..72].copy_from_slice(&1_620_000_000u32.to_le_bytes()); // time
    h[72..76].copy_from_slice(&0x1d00_ffffu32.to_le_bytes()); // bits
    h[76..80].copy_from_slice(&nonce.to_le_bytes()); // nonce
    h
}

/// The WIRE bytes of a header's digest: the stored (display-order) bytes
/// reversed.
fn wire_of(raw: &[u8; 80]) -> [u8; 32] {
    let mut w = Hash256::of(raw).as_bytes().to_vec();
    w.reverse();
    w.try_into().unwrap()
}

#[test]
fn linkage_walks_raw_wire_headers_end_to_end() {
    let h0 = raw_header(&[0u8; 32], 1130);
    let h1 = raw_header(&wire_of(&h0), 42);
    let h2 = raw_header(&wire_of(&h1), 77);
    let mut raw = Vec::new();
    raw.extend_from_slice(&h0);
    raw.extend_from_slice(&h1);
    raw.extend_from_slice(&h2);
    let chain = gencheck::decode_chain(&raw).unwrap();
    gencheck::verify_linkage(&chain, Hash256::of(&h0)).unwrap();

    // Tear one byte of h1's prev field: linkage must break at height 1.
    let mut bad = raw;
    bad[80 + 35] ^= 0xff;
    let chain = gencheck::decode_chain(&bad).unwrap();
    match gencheck::verify_linkage(&chain, Hash256::of(&h0)) {
        Err(gencheck::GenError::LinkageBroken { height, .. }) => assert_eq!(height, 1),
        other => panic!("expected LinkageBroken at height 1, got {other:?}"),
    }
}

#[test]
fn table_json_holds_display_hex() {
    // A row's hash string is the display hex of the checkpoint's stored
    // digest — the same convention as Core RPC and the test-vectors
    // watch.json (genesis `b79e5df0…`), never its wire reversal.
    let cps = vec![cp(5145)];
    let rows = gencheck::rows_from_checkpoints(&cps);
    let disp = gencheck::hash_display(&cps[0].hash);
    assert_eq!(rows[0].hash, disp);
    let reversed: String = disp.chars().rev().collect();
    assert_ne!(disp, reversed);

    // A round-trip through the JSON file format keeps it.
    let t = gencheck::MainnetTable {
        network: "mainnet".into(),
        provenance: gencheck::Provenance {
            p2p_peers: vec!["1.2.3.4:10226".into()],
            electrum_servers: vec!["x1.raptoreum.com:50001".into()],
            fetched_at: 1_798_000_000,
            tip_height: 1_462_345,
            tip_hash: "ab".repeat(32),
            core_node: "/RaptoreumCore:x.x.x/".into(),
            getblockhash_checks: 147,
            electrum_root_checks: 3,
            spacing: 10_000,
        },
        checkpoints: rows,
        headers: Vec::new(),
    };
    let json = gencheck::to_json(&t).unwrap();
    assert!(json.contains(&disp), "display hex present in the file text");
    assert!(
        !json.contains(&reversed),
        "wire reversal absent from the file text"
    );
    let back = gencheck::from_json(&json).unwrap();
    assert_eq!(back.checkpoints[0].hash, disp);
}

// ---------------------------------------------------------------------------
// Header-Merkle roots — ElectrumX `cp_height` convention (06:45 decision)
//
// Root for checkpoint H = standard sha256d Merkle tree over ALL header
// digests 0..=H, leaves in wire (internal) byte order, last leaf duplicated
// when the count is odd; stored in display order (same order as the hash
// column, equals ElectrumX's reported `root`). The hand-computed reference
// values below were produced by an independent double-SHA256 reference
// implementation of exactly that construction.
// ---------------------------------------------------------------------------

fn leaf(i: u8) -> [u8; 32] {
    [i; 32]
}

#[test]
fn prefix_root_3_leaf_matches_hand_computed_reference() {
    // Odd count: the last leaf is duplicated (level 1 = (0,1)(2,2)).
    let leaves = [leaf(0), leaf(1), leaf(2)];
    assert_eq!(
        gencheck::prefix_root(&leaves, 3),
        gencheck::hash_from_display(
            "2d55f41d3301f78960cc329980722245f9229283137f7ede7e792f76404638d6"
        )
        .unwrap()
    );
    // The duplicate is real: it equals the even tree with leaf 2 repeated.
    let padded: Vec<[u8; 32]> = vec![leaf(0), leaf(1), leaf(2), leaf(2)];
    assert_eq!(
        gencheck::prefix_root(&leaves, 3),
        gencheck::prefix_root(&padded, 4)
    );
}

#[test]
fn prefix_root_4_leaf_matches_hand_computed_reference() {
    // Even count: (0,1)(2,3) then one pair on top.
    let leaves = [leaf(0), leaf(1), leaf(2), leaf(3)];
    assert_eq!(
        gencheck::prefix_root(&leaves, 4),
        gencheck::hash_from_display(
            "6c8159313d053c0fb261111f525b2af4c3f6d85f15e1540026b15149caef41ac"
        )
        .unwrap()
    );
}

#[test]
fn prefix_root_odd_count_5_dups_last_leaf() {
    // 5 leaves: level 1 = (0,1)(2,3)(4,4), then (p0,p1)(p2,p2).
    let leaves = [leaf(0), leaf(1), leaf(2), leaf(3), leaf(4)];
    assert_eq!(
        gencheck::prefix_root(&leaves, 5),
        gencheck::hash_from_display(
            "dee20992e5ae99880f9df11056667216bac72cd38de048ba84da4d6d7c1555c8"
        )
        .unwrap()
    );
}

#[test]
fn prefix_root_single_leaf_is_identity() {
    let l = leaf(0x77);
    assert_eq!(gencheck::prefix_root(&[l], 1), Hash256::from_stored(l));
}

/// Decision item 3: a genesis-only root equals the genesis hash (and the
/// leaf digest is the wire order of the stored display-order digest).
#[test]
fn prefix_merkle_root_genesis_only_equals_genesis_hash() {
    let g: [u8; 80] = hex_bytes(GENESIS_RAW_HEX).try_into().unwrap();
    let mut raw = Vec::new();
    raw.extend_from_slice(&g);
    let chain = gencheck::decode_chain(&raw).unwrap();
    let h = chain[0].hash();
    assert_eq!(
        gencheck::leaf_wire_digest(&chain[0]),
        *wire_to_display(&h).as_bytes()
    );
    assert_eq!(gencheck::prefix_merkle_root(&chain, 0), h);
}

/// Rows -> `Checkpoint`s -> rows is lossless (height, hash, nBits incl. the
/// `0x` prefix, time, chainwork, root).
#[test]
fn table_rows_roundtrip_through_to_checkpoints() {
    let cps = vec![cp(0), cp(10_000), cp(50_000)];
    let t = gencheck::MainnetTable {
        network: "mainnet".into(),
        provenance: gencheck::Provenance {
            p2p_peers: vec![],
            electrum_servers: vec![],
            fetched_at: 0,
            tip_height: 0,
            tip_hash: "ab".repeat(32),
            core_node: String::new(),
            getblockhash_checks: 0,
            electrum_root_checks: 0,
            spacing: 10_000,
        },
        checkpoints: gencheck::rows_from_checkpoints(&cps),
        headers: Vec::new(),
    };
    assert_eq!(t.to_checkpoints().unwrap(), cps);
}

/// The `blockchain.block.header(H, H)` request shape: both params present so
/// the server returns the checkpoint's Merkle proof against `H`.
#[test]
fn electrum_header_proof_request_carries_both_heights() {
    use rl_spv::electrumx::build_header_proof_request;
    let v = build_header_proof_request(5145, 5145, 99);
    assert_eq!(v["id"], 99);
    assert_eq!(v["method"], "blockchain.block.header");
    let p = v["params"].as_array().expect("two params");
    assert_eq!(
        p.as_slice(),
        [serde_json::json!(5145), serde_json::json!(5145)]
    );
}

#[test]
fn electrum_decode_header_proof_roundtrip() {
    use rl_spv::electrumx::decode_header_proof;
    let root = "42e6d160171e360e7bf10c1384b7310a13ff1f679dc388206fcf0a6187a73413";
    let p = decode_header_proof(
        &serde_json::json!({
            "height": 5145,
            "root": root,
            "branch": ["ab".repeat(32)]
        }),
        0,
    )
    .unwrap();
    assert_eq!(p.height, 5145);
    assert_eq!(p.root, root);
    assert_eq!(p.branch.len(), 1);

    // Live ElectrumX 1.16 omits `height`: the decode falls back to the
    // requested height (the caller's own value).
    let p = decode_header_proof(&serde_json::json!({ "root": root }), 7).unwrap();
    assert_eq!(p.height, 7);
    assert_eq!(p.root, root);
    assert!(p.branch.is_empty());

    // Malformed shapes are rejected.
    assert!(decode_header_proof(&serde_json::json!({ "height": 5, "root": "abc" }), 5).is_err()); // short root
    assert!(
        decode_header_proof(
            &serde_json::json!({ "height": 5, "root": "zz".repeat(32) }),
            5
        )
        .is_err()
    ); // non-hex root
}
