//! P3-A4-1 — BIP37 bloom vectors: Core's own test cases, byte-exact.
//!
//! Every vector in `test-vectors/bloom/*.json` is asserted (no sampling):
//! all 14 rows of the Core MurmurHash3 table (`src/test/hash_tests.cpp`)
//! and all three Core filter-construction tests (`src/test/bloom_tests.cpp`:
//! `bloom_create_insert_serialize`, `…_with_tweak`, `bloom_create_insert_key`).
//! The filter vectors replay Core's ordered insert/contains/clear/serialize
//! steps and compare the full `CBloomFilter` wire serialization
//! (var_bytes vData | nHashFuncs u32 LE | nTweak u32 LE | nFlags u8)
//! byte-for-byte.
// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[test]`-annotated functions; this integration test does its work in
// plain helpers (`vector_file`, `from_hex`, ...), which the lint would flag
// despite the repo policy of panicking on mismatch in test code. The
// file-level allow restores that policy for the helper bodies.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::PathBuf;

use rl_primitives::encoding::{Encodable, Encoder};
use rl_spv::bloom::{
    BLOOM_UPDATE_ALL, BLOOM_UPDATE_NONE, BLOOM_UPDATE_P2PUBKEY_ONLY, BloomFilter, murmur3_x86_32,
};

fn vector_file(rel: &str) -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(rel);
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parsing {path:?}: {e}"))
}

fn hex_u32(s: &str) -> u32 {
    u32::from_str_radix(s.trim_start_matches("0x"), 16)
        .unwrap_or_else(|e| panic!("bad u32 hex {s:?}: {e}"))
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

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// All 14 rows of Core's `murmurhash3` test table (hash_tests.cpp lines
/// 29–44): seed + data in, 32-bit output out.
#[test]
fn murmurhash3_core_table() {
    let v = vector_file("test-vectors/bloom/murmurhash3_vectors.json");
    let entries = v["entries"].as_array().expect("entries");
    assert_eq!(
        entries.len(),
        14,
        "all 14 Core MurmurHash3 rows must be present"
    );
    for e in entries {
        let expected = hex_u32(e["expected"].as_str().expect("expected"));
        let seed = hex_u32(e["seed"].as_str().expect("seed"));
        let data = from_hex(e["data"].as_str().expect("data"));
        assert_eq!(
            murmur3_x86_32(seed, &data),
            expected,
            "MurmurHash3 mismatch at Core line {}",
            e["line"]
        );
    }
}

/// The three Core filter-construction tests, replayed step by step.
#[test]
fn core_bloom_filter_vectors() {
    let v = vector_file("test-vectors/bloom/bloom_vectors.json");
    let tests = v["tests"].as_array().expect("tests");
    assert_eq!(tests.len(), 3, "all 3 Core filter tests must be present");
    for t in tests {
        run_filter_test(t);
    }
}

/// P4-A7 decision 1 (A4-R5 N1): `to_bytes` -> `from_bytes` round-trips to an
/// equal filter for every `BLOOM_UPDATE_*` flag value. The wire fields
/// (vData / nHashFuncs / nTweak / nFlags) survive byte-exact, and the
/// deserialized filter carries its *recomputed* full/empty state: Core's
/// filterload handler runs `UpdateEmptyFull` right after decoding
/// (src/net_processing.cpp), so a round-tripped non-empty filter must
/// `contains` its key again. Dropping that recompute leaves `is_empty` true
/// and `contains` denies every element — the `back.contains` assert below is
/// what turns that removal red.
#[test]
fn from_bytes_round_trip() {
    let flags = [
        (BLOOM_UPDATE_NONE, "BLOOM_UPDATE_NONE"),
        (BLOOM_UPDATE_ALL, "BLOOM_UPDATE_ALL"),
        (BLOOM_UPDATE_P2PUBKEY_ONLY, "BLOOM_UPDATE_P2PUBKEY_ONLY"),
    ];
    // A 32-byte key (like a txid); n_elements/fp_rate pick a small,
    // non-degenerate filter (23 bytes, 12 hash functions).
    let key: [u8; 32] = [0x5a; 32];

    for (flag, name) in flags {
        let mut original = BloomFilter::new(10, 0.0001, 0xDEAD_BEEF, flag);
        original.insert(&key);
        assert!(
            original.contains(&key),
            "{name}: sanity — the original sees the key"
        );

        let bytes = original.to_bytes();
        let back = BloomFilter::from_bytes(&bytes)
            .unwrap_or_else(|e| panic!("{name}: from_bytes rejected the round-trip: {e}"));

        // Observable equality: every wire field survives byte-exact.
        assert_eq!(
            back.data(),
            original.data(),
            "{name}: vData differs after the round-trip"
        );
        assert_eq!(
            back.n_hash_funcs(),
            original.n_hash_funcs(),
            "{name}: nHashFuncs differs"
        );
        assert_eq!(back.n_tweak(), original.n_tweak(), "{name}: nTweak differs");
        assert_eq!(back.flags(), original.flags(), "{name}: nFlags differs");

        // The recomputed full/empty state: the round-tripped filter must see
        // the key again. If the `update_empty_full` recompute in `from_bytes`
        // were removed, `is_empty` would stay true and `contains` would deny
        // the key here — failing this assert.
        assert!(
            back.contains(&key),
            "{name}: the round-trip lost the key (full/empty recompute missing?)"
        );
    }
}

fn run_filter_test(t: &serde_json::Value) {
    let name = t["name"].as_str().expect("name");
    let c = &t["constructor"];
    let mut filter = BloomFilter::new(
        u32::try_from(c["n_elements"].as_u64().expect("n_elements")).expect("n_elements fits u32"),
        c["fp_rate"].as_f64().expect("fp_rate"),
        hex_u32(c["tweak"].as_str().expect("tweak")),
        u8::try_from(c["flags"].as_u64().expect("flags")).expect("flags fits u8"),
    );

    // Key material for `bloom_create_insert_key` (Core lines 89–90, 94–96):
    // DecodeSecret → GetPubKey (compressed) inserted, plus GetID() =
    // Hash160(pubkey) inserted. The vector records the resulting bytes
    // (derived from the recorded WIF — see its `note`), so the test
    // replays exactly what Core inserted.
    let key = t.get("key").map(|k| {
        let pk = from_hex(k["pubkey_compressed_hex"].as_str().expect("pubkey"));
        let h = from_hex(k["hash160_hex"].as_str().expect("hash160"));
        (pk, h)
    });

    for s in t["steps"].as_array().expect("steps") {
        let line = s["line"].as_u64().expect("line");
        match s["op"].as_str().expect("op") {
            "insert" => filter.insert(&from_hex(s["data"].as_str().expect("data"))),
            "insert_key" => {
                let (pk, h) = key.as_ref().expect("insert_key step without key material");
                filter.insert(pk);
                filter.insert(h);
            }
            "contains" => {
                let data = s["data"].as_str().expect("data");
                let want = s["expect"].as_bool().expect("expect");
                let got = filter.contains(&from_hex(data));
                assert_eq!(
                    got, want,
                    "{name}: Core line {line}: contains({data}) = {got}, expected {want}"
                );
            }
            "serialize" => {
                let got = filter.to_bytes();
                assert_eq!(
                    to_hex(&got),
                    s["expected_hex"].as_str().expect("expected_hex"),
                    "{name}: Core line {line}"
                );
                // P3-A4-4F: the rl-p2p `filterload` payload must be the
                // identical byte sequence (trailing `nFlags` included) —
                // a node rejects the old 8-byte-shorter form and drops
                // the connection.
                let load = filter.to_filter_load();
                let mut enc = Encoder::new();
                load.encode(&mut enc).expect("FilterLoad encodes");
                assert_eq!(
                    enc.finish(),
                    got,
                    "{name}: Core line {line}: FilterLoad != CBloomFilter bytes"
                );
            }
            "clear" => filter.clear(),
            other => panic!("{name}: unknown op {other:?} at Core line {line}"),
        }
    }
}
