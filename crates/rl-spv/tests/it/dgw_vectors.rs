//! P2-A3 — DGW difficulty vectors + `check_pow` boundary tests.
//!
//! Expected nBits come from `test-vectors/dgw/*.json` (derived CPU-side by
//! `tools/vectors/mainnet_vectors.py` from Raptoreum Core `src/pow.cpp`
//! @ 458a069); window inputs come from `test-vectors/headers/*.json`
//! (explicit `height` field). Every entry is checked — no sampling: all
//! 201 of `heights_0_200.json` and all 2,100 of `recent_2100.json`.
//!
//! `heights_0_200` exercises genesis + BTC-style carry (heights 1–59),
//! the DGW powLimit guard (height 60), and DGW onset (heights 61–200);
//! `recent_2100` exercises pure DGW regime at modern heights. Each entry's
//! `prev_nbits` (the tip's actual bits) is asserted against the window tip
//! first, so a window off-by-one surfaces before the nBits compare.
// Clippy's `allow-unwrap-in-tests` (clippy.toml) only recognises
// `#[test]`-annotated functions; this integration test does its work in
// plain helpers (`vector_file`, `u256_from_hex`, ...), which the lint
// would flag despite the repo policy of panicking on mismatch in test
// code. The file-level allow restores that policy for the helper bodies.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use proptest::prelude::*;
use rl_primitives::block::{check_pow, target_from_bits};
use rl_primitives::hash::Hash256;
use rl_spv::pow::difficulty::next_work_required;
use rl_spv::pow::{CompactTarget, HeaderMeta, PowParams};
use ruint::Uint;

type U256 = Uint<256, 4>;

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
        .unwrap_or_else(|e| panic!("bad compact literal {s:?}: {e}"))
}

fn u256_from_hex(s: &str) -> U256 {
    let s = s.trim_start_matches("0x");
    assert_eq!(s.len() % 2, 0, "odd-length hex {s:?}");
    let mut b = [0u8; 32];
    for (i, pair) in s.as_bytes().chunks(2).enumerate() {
        b[i] = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    }
    U256::from_be_bytes(b)
}

/// Load every header the vectors need, keyed by height.
fn load_headers(files: &[&str]) -> BTreeMap<u64, HeaderMeta> {
    let mut map: BTreeMap<u64, HeaderMeta> = BTreeMap::new();
    for f in files {
        let d = vector_file(&format!("test-vectors/headers/{f}.json"));
        let headers = d["headers"]
            .as_array()
            .unwrap_or_else(|| panic!("{f}: no headers"));
        for h in headers {
            let height = h["height"].as_u64().expect("header without height");
            let meta = HeaderMeta {
                height,
                time: h["timestamp"].as_u64().expect("bad timestamp") as u32,
                bits: hex_u32(
                    h["bits"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{f}: bad bits")),
                ),
            };
            if let Some(prev) = map.insert(height, meta) {
                assert_eq!(prev, meta, "{f}: duplicate height {height} disagrees");
            }
        }
    }
    map
}

/// The up-to-`width` most recent headers before block `h` — oldest first,
/// tip last — exactly the `last` slice the contract expects.
fn window_for(h: u64, map: &BTreeMap<u64, HeaderMeta>, width: u64) -> Vec<HeaderMeta> {
    let lo = h.saturating_sub(width);
    let mut out = Vec::with_capacity((h - lo) as usize);
    for ht in lo..h {
        let m = map
            .get(&ht)
            .unwrap_or_else(|| panic!("missing header at height {ht} (needed for {h})"));
        out.push(*m);
    }
    out
}

/// The vector file's `params` must describe exactly `PowParams::MAINNET`.
fn assert_mainnet_params(d: &serde_json::Value) {
    let p = &d["params"];
    let m = PowParams::MAINNET;
    assert_eq!(
        hex_u32(p["pow_limit_compact"].as_str().unwrap()),
        m.pow_limit
    );
    assert_eq!(
        u256_from_hex(p["pow_limit"].as_str().unwrap()),
        U256::from_be_bytes(m.pow_limit_target),
        "pow_limit expanded"
    );
    assert_eq!(p["n_pow_dgw_height"].as_u64(), Some(m.n_pow_dgw_height));
    assert_eq!(p["dgw_blocks_avg"].as_u64(), Some(m.dgw_blocks_avg));
    assert_eq!(
        p["n_pow_target_spacing"].as_i64(),
        Some(m.n_pow_target_spacing)
    );
    assert_eq!(
        p["difficulty_adjustment_interval"].as_u64(),
        Some(m.difficulty_adjustment_interval())
    );
    assert_eq!(
        p["f_pow_allow_min_difficulty_blocks"].as_bool(),
        Some(m.f_pow_allow_min_difficulty_blocks)
    );
}

#[test]
fn heights_0_200_every_entry_matches() {
    let d = vector_file("test-vectors/dgw/heights_0_200.json");
    assert_mainnet_params(&d);
    let entries = d["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 201, "all 201 entries, no sampling");
    let v = &d["verification"];
    assert_eq!(
        v["skipped_unverifiable"].as_u64(),
        Some(0),
        "unexpected unverifiable entries"
    );
    let map = load_headers(&["genesis_2100"]);
    for e in entries {
        let h = e["height"].as_u64().expect("height");
        let exp = hex_u32(
            e["expected_nbits"]
                .as_str()
                .unwrap_or_else(|| panic!("height {h}: expected_nbits missing")),
        );
        if h == 0 {
            // Genesis row: the expected value is the stored genesis bits.
            assert_eq!(map[&0].bits, exp, "height 0: stored bits");
            continue;
        }
        let last = window_for(h, &map, 61);
        if let Some(prev) = e["prev_nbits"].as_str() {
            assert_eq!(
                last.last().expect("non-empty window").bits,
                hex_u32(prev),
                "height {h}: window tip"
            );
        }
        let got = next_work_required(&last, &PowParams::MAINNET);
        assert_eq!(
            got,
            CompactTarget(exp),
            "height {h}: got {got}, want 0x{exp:08x}"
        );
    }
    println!("heights_0_200: {} entries match", entries.len());
}

#[test]
fn recent_2100_every_entry_matches() {
    let d = vector_file("test-vectors/dgw/recent_2100.json");
    assert_mainnet_params(&d);
    let entries = d["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2100, "all 2,100 entries, no sampling");
    let v = &d["verification"];
    assert_eq!(
        v["skipped_unverifiable"].as_u64(),
        Some(0),
        "unexpected unverifiable entries"
    );
    // recent_window.json carries the prefix headers the DGW windows need.
    let map = load_headers(&["recent_window", "recent_2100"]);
    for e in entries {
        let h = e["height"].as_u64().expect("height");
        let exp = hex_u32(
            e["expected_nbits"]
                .as_str()
                .unwrap_or_else(|| panic!("height {h}: expected_nbits missing")),
        );
        let last = window_for(h, &map, 61);
        if let Some(prev) = e["prev_nbits"].as_str() {
            assert_eq!(
                last.last().expect("non-empty window").bits,
                hex_u32(prev),
                "height {h}: window tip"
            );
        }
        let got = next_work_required(&last, &PowParams::MAINNET);
        assert_eq!(
            got,
            CompactTarget(exp),
            "height {h}: got {got}, want 0x{exp:08x}"
        );
    }
    println!("recent_2100: {} entries match", entries.len());
}

/// A valid (non-negative, non-zero, non-overflowing) compact target.
fn valid_bits() -> impl Strategy<Value = u32> {
    (1u32..=34, 1u32..=0x007f_ffff)
        .prop_filter_map("not a SetCompact-valid compact", |(exp, word)| {
            let ok = exp <= 32 || (exp == 33 && word <= 0xffff) || (exp == 34 && word <= 0xff);
            ok.then_some((exp << 24) | word)
        })
        // Expands to an all-zero target (e.g. exp = 1 with a small mantissa):
        // no target exists, so "passes exactly at target" has no premise.
        // check_pow fails closed on those like Core's CheckProofOfWork
        // (bnTarget == 0); that class is covered by the block.rs unit vectors.
        .prop_filter_map("expands to a non-zero target", |bits| {
            (!target_from_bits(bits).iter().all(|&b| b == 0)).then_some(bits)
        })
}

/// A compact that SetCompact flags negative, zero, or overflowing.
fn invalid_bits() -> impl Strategy<Value = u32> {
    (0u32..=255, 0u32..=0x007f_ffff, 0u32..=1)
        .prop_map(|(exp, word, sign)| (exp << 24) | word | (sign << 23))
        .prop_filter("SetCompact-valid compact", |b: &u32| {
            let w = *b & 0x007f_ffff;
            let e = *b >> 24;
            w == 0
                || *b & 0x0080_0000 != 0
                || e > 34
                || (e > 33 && w > 0xff)
                || (e > 32 && w > 0xffff)
        })
}

fn hash_of(v: &U256) -> Hash256 {
    let mut b: [u8; 32] = v.to_be_bytes();
    b.reverse();
    Hash256::from_stored(b)
}

proptest! {
    /// The result never exceeds powLimit and is deterministic for a given
    /// input (same slice → same nBits, repeated call → same nBits).
    #[test]
    fn result_never_exceeds_pow_limit_and_is_deterministic(
        start in 61u64..100_000,
        bits in prop::collection::vec(valid_bits(), 61),
        times in prop::collection::vec(1_600_000_000u32..1_750_000_000u32, 61),
    ) {
        let mut last = Vec::with_capacity(61);
        for (i, (b, t)) in bits.iter().zip(times.iter()).enumerate() {
            last.push(HeaderMeta {
                height: start - 60 + i as u64,
                time: *t,
                bits: *b,
            });
        }
        let got = next_work_required(&last, &PowParams::MAINNET);
        let again = next_work_required(&last, &PowParams::MAINNET);
        prop_assert_eq!(got, again);
        let limit = U256::from_be_bytes(PowParams::MAINNET.pow_limit_target);
        prop_assert!(U256::from_be_bytes(got.to_target_bytes()) <= limit);
        prop_assert_ne!(got.as_bits(), 0);
        prop_assert_eq!(got.as_bits() & 0x0080_0000, 0);
    }

    /// check_pow passes exactly at the target value and fails on a hash
    /// one bit above it.
    #[test]
    fn check_pow_passes_at_target_fails_above(bits in valid_bits()) {
        let target = U256::from_be_bytes(target_from_bits(bits));
        prop_assert!(check_pow(&hash_of(&target), bits));
        let one_above = hash_of(&(target + U256::ONE));
        prop_assert!(!check_pow(&one_above, bits));
    }

    /// nBits zero / negative / overflow all fail closed (invalid target).
    #[test]
    fn check_pow_invalid_bits_fail_closed(
        bits in invalid_bits(),
        raw in any::<[u8; 32]>(),
    ) {
        prop_assert!(!check_pow(&Hash256::from_stored(raw), bits));
    }
}
