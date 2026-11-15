//! P3-A4-4F — real-mainnet `merkleblock` vectors, byte-exact with Core.
//!
//! Every capture in `test-vectors/merkleblock/` is what a live mainnet
//! node returned for `gettxoutproof` (and therefore what a filtered peer
//! sends as a `merkleblock` payload): 80-byte header + `CPartialMerkleTree`,
//! nothing else (Core `CMerkleBlock` @458a069). Each vector must
//! - decode through [`Payload::decode`] for command `merkleblock`;
//! - re-encode to byte-identical bytes;
//! - have its PMT extract cleanly with a root equal to the header's
//!   merkle root;
//! - match the requested txid (the `verifytxoutproof` result).
//!
//! These bytes misparsed before P3-A4-4F: the old codec expected a
//! `totalTransactions` u32 before the tree and a matched-txid list after
//! it — a field Core never serializes.
//!
//! Fixtures are machine-generated JSON with a stable schema; the small
//! extractors below read them without adding a serde dependency (which the
//! dep allowlist does not carry for this crate).
// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[test]`-annotated functions; this integration test does its work in
// plain helpers, which the lint would flag despite the repo policy of
// panicking on mismatch in test code. The file-level allow restores that
// policy for the helper bodies.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use rl_p2p::{Command, Payload};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::merkle::PartialMerkleTree as PrimPmt;

const VEC_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../");

// ---------- tiny JSON extractors (stable machine-generated schema) ----------

/// Positions of every `"<key>"` occurrence in the document, in order.
fn find_all(s: &str, key: &str) -> Vec<usize> {
    let needle = format!("\"{key}\"");
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(i) = s[start..].find(&needle) {
        let pos = start + i;
        out.push(pos);
        start = pos + needle.len();
    }
    out
}

/// The string value following the first `"<key>"` occurrence.
fn string_value(s: &str, key: &str) -> String {
    let pos = *find_all(s, key).first().expect("key missing");
    let after = pos + 1;
    let colon = s[after..].find(':').expect("colon") + after;
    let t = s[colon + 1..].trim_start();
    let t = t.strip_prefix('"').expect("string opening quote");
    let mut out = String::new();
    let mut escaped = false;
    for c in t.chars() {
        if escaped {
            out.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '"' => break,
            _ => out.push(c),
        }
    }
    out
}

/// The first array of strings following the `"<key>"` occurrence.
fn string_array_value(s: &str, key: &str) -> Vec<String> {
    let pos = *find_all(s, key).first().expect("key missing");
    let after = pos + 1;
    let colon = s[after..].find(':').expect("colon") + after;
    let t = s[colon + 1..].trim_start();
    let t = t.strip_prefix('[').expect("array opening bracket");
    let end = t.find(']').expect("array closing bracket");
    let body = &t[..end];
    let mut out = Vec::new();
    for chunk in body.split(',') {
        let c = chunk.trim();
        if c.is_empty() {
            continue;
        }
        let c = c.strip_prefix('"').expect("string opening quote");
        let c = c.split('"').next().expect("string closing quote");
        out.push(c.to_string());
    }
    out
}

/// The non-negative integer following the `"<key>"` occurrence.
fn number_value(s: &str, key: &str) -> u64 {
    let pos = *find_all(s, key).first().expect("key missing");
    let after = pos + 1;
    let colon = s[after..].find(':').expect("colon") + after;
    let t = s[colon + 1..].trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().expect("digits")
}

/// Decode the wire (bytes-only) PMT into the primitives-layer PMT the
/// same way the scanner core does.
fn to_prim(wire: &rl_p2p::pmt::PartialMerkleTree) -> PrimPmt {
    let mut e = Encoder::new();
    wire.encode(&mut e).expect("wire PMT encodes");
    PrimPmt::decode(&mut Decoder::new(&e.finish())).expect("wire PMT re-decodes")
}

fn from_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "odd-length hex {s:?}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
        .collect()
}

/// One vector: raw payload bytes, the requested txid, the `matched` list
/// and the block's tx count.
fn load_vector(rel: &str) -> (Vec<u8>, String, Vec<String>, u64) {
    let path = std::path::Path::new(VEC_ROOT).join(rel);
    let doc = fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
    (
        from_hex(&string_value(&doc, "raw")),
        string_value(&doc, "txid"),
        string_array_value(&doc, "matched"),
        number_value(&doc, "block_tx_count"),
    )
}

/// The full assertion set for one capture.
fn check(rel: &str) {
    let (raw, txid, matched, block_tx_count) = load_vector(rel);

    // 1. It decodes through the payload codec for command `merkleblock`.
    let cmd = Command::new("merkleblock").expect("command name");
    let payload = Payload::decode(&cmd, &raw).unwrap_or_else(|e| panic!("{rel}: decode: {e}"));
    let mb = match payload {
        Payload::MerkleBlock(mb) => mb,
        other => panic!("{rel}: expected merkleblock payload, got {other:?}"),
    };

    // 2. Re-encoding is byte-identical (the codec round-trips real bytes).
    let mut enc = Encoder::new();
    mb.encode(&mut enc).expect("re-encodes");
    let back = enc.finish();
    assert_eq!(
        back,
        raw,
        "{rel}: re-encoded {len} bytes differ from the captured {raw_len} bytes",
        len = back.len(),
        raw_len = raw.len()
    );

    // 3. The header decodes; the PMT extracts cleanly; its root is the
    //    header's merkle root.
    let hdr = BlockHeader::decode(&mut Decoder::new(&mb.header))
        .unwrap_or_else(|e| panic!("{rel}: header: {e}"));
    let prim = to_prim(&mb.mtree);
    let matches = prim
        .extract_matches()
        .unwrap_or_else(|e| panic!("{rel}: PMT extract: {e}"));
    assert_eq!(
        matches.root, hdr.merkle_root,
        "{rel}: PMT root != header merkle root"
    );

    // 4. The tree describes the whole block...
    assert_eq!(
        mb.mtree.total_transactions, block_tx_count as u32,
        "{rel}: PMT nTransactions != block tx count"
    );
    // ...and matches exactly the requested txid(s).
    let want: Vec<Hash256> = matched
        .iter()
        .map(|h| Hash256::from_display_hex(h).expect("matched display hex"))
        .collect();
    assert_eq!(matches.txids, want, "{rel}: matched txids differ");
    let requested = Hash256::from_display_hex(&txid).expect("txid display hex");
    assert!(
        matches.txids.contains(&requested),
        "{rel}: requested txid {txid} not matched"
    );
}

#[test]
fn merkleblock_1tx_block() {
    check("test-vectors/merkleblock/mainnet_1tx_height1462530.json");
}

#[test]
fn merkleblock_3tx_block() {
    check("test-vectors/merkleblock/mainnet_3tx_height1462540.json");
}
