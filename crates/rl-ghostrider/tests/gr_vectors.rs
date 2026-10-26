//! GhostRider vector test (P0-02): `pow_hash` must reproduce Core's own
//! GhostRider for every header in `tools/vectors/ghostrider/*.json`
//! (>= 2,000 mainnet headers sampled across history, expected hashes computed
//! by Core's `contrib/ghostrider-py` binding built from develop @ 458a069 —
//! see the folder README).
//!
//! Each vector additionally carries the header's `bits`, so this test also
//! asserts the consensus property that a mined header satisfies
//! `GhostRider(header) <= target(nBits)` — a byte-order mistake in either the
//! FFI or the target would fail here.

use rl_ghostrider::pow_hash;

/// Test-harness extraction: panic with the field name instead of unwrapping
/// (workspace lints ban `unwrap`/`expect`).
#[track_caller]
fn must<T>(v: Option<T>, what: &str) -> T {
    match v {
        Some(v) => v,
        None => panic!("vector field missing: {what}"),
    }
}

fn hex(b: &[u8]) -> String {
    const D: &[u8] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(D[(x >> 4) as usize] as char);
        s.push(D[(x & 0xf) as usize] as char);
    }
    s
}

fn from_hex(s: &str) -> Vec<u8> {
    let s = s.trim_start_matches("0x");
    assert_eq!(s.len() % 2, 0, "odd-length hex: {s:?}");
    (0..s.len())
        .step_by(2)
        .map(|i| must(u8::from_str_radix(&s[i..i + 2], 16).ok(), "hex digit"))
        .collect()
}

/// Bitcoin-style `nBits` -> target, as 32 stored-order (LE) bytes.
fn target_from_bits(bits: u32) -> [u8; 32] {
    let exponent = (bits >> 24) & 0xff;
    let mantissa = bits & 0x00ff_ffff;
    assert!(
        exponent >= 3,
        "fractional exponent {exponent:#x} unsupported"
    );
    let mut be = [0u8; 32];
    be[0] = (mantissa >> 16) as u8;
    be[1] = (mantissa >> 8) as u8;
    be[2] = mantissa as u8;
    be.reverse();
    be
}

/// (hi, lo) 128-bit halves of a stored-order (LE) 32-byte value.
fn halfs(a: &[u8; 32]) -> (u128, u128) {
    let lo: [u8; 16] = a[0..16].try_into().ok().unwrap_or_default();
    let hi: [u8; 16] = a[16..32].try_into().ok().unwrap_or_default();
    (u128::from_le_bytes(hi), u128::from_le_bytes(lo))
}

/// `a <= b` for two stored-order (LE) u256 values.
fn le_u256_leq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    halfs(a) <= halfs(b)
}

fn to32(v: Vec<u8>) -> [u8; 32] {
    v.as_slice().try_into().ok().unwrap_or_default()
}

#[test]
fn ghostrider_vectors_match_core_reference() {
    let dir = vectors_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => panic!("vectors dir {} unreadable: {e}", dir.display()),
    };
    let mut checked = 0usize;
    let mut heights = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => panic!("dir entry: {e}"),
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => panic!("vector file {}: {e}", path.display()),
        };
        let value: serde_json::Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(e) => panic!("vector file {} is invalid JSON: {e}", path.display()),
        };
        let Some(vectors) = value.get("vectors").and_then(|v| v.as_array()) else {
            panic!("{}: missing 'vectors' array", path.display());
        };
        for v in vectors {
            let header: Vec<u8> = from_hex(must(v["header"].as_str(), "header hex"));
            assert_eq!(
                header.len(),
                80,
                "{}: header must be 80 bytes",
                path.display()
            );
            let gr: Vec<u8> = from_hex(must(v["gr_hash"].as_str(), "gr_hash hex"));
            assert_eq!(gr.len(), 32, "{}: gr_hash must be 32 bytes", path.display());
            let bits_src = must(v["bits"].as_str(), "bits hex");
            let bits: u32 = match u32::from_str_radix(bits_src, 16) {
                Ok(bits) => bits,
                Err(e) => panic!("height {:?}: bits not hex: {e}", v.get("height")),
            };
            let height: u64 = must(v["height"].as_u64(), "height");

            let mut header80 = [0u8; 80];
            header80.copy_from_slice(&header); // len == 80 asserted above
            let h = pow_hash(&header80);

            // Exact match against Core's reference binding (stored order).
            let gr32 = to32(gr);
            assert_eq!(h.inner(), &gr32, "height {height}: pow_hash mismatch");
            // Display order is the reversal (Core RPC convention).
            let mut rev = gr32.to_vec();
            rev.reverse();
            assert_eq!(
                h.to_string(),
                hex(&rev),
                "height {height}: display mismatch"
            );

            // Consensus invariant: a mined header satisfies its difficulty.
            let target = target_from_bits(bits);
            assert!(
                le_u256_leq(h.inner(), &target),
                "height {height}: GhostRider hash {} exceeds target {bits:08x}",
                h
            );

            checked += 1;
            heights.push(height);
        }
    }
    assert!(
        checked >= 2000,
        "only {checked} vectors found (need >= 2000); regenerate per tools/vectors/ghostrider/README.md"
    );
    // Sanity: the sample really spans history (genesis + tip region present).
    assert!(
        heights.contains(&0),
        "sample must include genesis (height 0)"
    );
    let Some(&max) = heights.iter().max() else {
        panic!("no vectors checked");
    };
    assert!(
        max > 1_000_000,
        "sample must reach recent mainnet (got tip {max})"
    );
}

fn vectors_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tools/vectors/ghostrider")
}
