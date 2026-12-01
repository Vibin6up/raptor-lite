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

// ---------------------------------------------------------------------------
// P7-S2: AES-NI differential tests.
//
// The vendored `cn_slow_hash` now has two AES implementations — the table
// version in `aesb.c` and the AES-NI version in `aesni.c`, selected by a
// one-time CPU detection. These tests prove both paths are byte-identical,
// driven through the test-only switch (hidden, not part of the stable API,
// see `src/lib.rs`).
// ---------------------------------------------------------------------------

use rl_ghostrider::{Hash256, gr_cn_selections, gr_hw_active, gr_hw_mode_set};
use std::sync::Arc;

/// Test-only AES path modes (see `gr_hw_mode_set`).
const HW_AUTO: i32 = 0;
const HW_FORCE_HW: i32 = 1;
const HW_FORCE_SW: i32 = 2;

/// Deterministic PRNG (xorshift64 with multiplication): reproducible across
/// runs and platforms; the headers it fills are test inputs, not secrets.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            for (slot, byte) in chunk.iter_mut().zip(v.iter()) {
                *slot = *byte;
            }
        }
    }
}

/// Restores the AES path switch to auto on drop. The switch is per thread,
/// so the tests of this binary don't change each other's path.
struct ModeGuard;

impl ModeGuard {
    fn take() -> Self {
        ModeGuard
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        gr_hw_mode_set(HW_AUTO);
    }
}

/// The CPU has the AES instructions (asked apart from the code under test).
fn cpu_has_aes() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("aes")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// `n` seeded random 80-byte headers whose CryptoNight selections (checked
/// with the same construction `HashGR` uses) cover all six flavors.
fn random_headers_reaching_all_flavors(n: usize, seed: u64) -> Vec<[u8; 80]> {
    let mut rng = Rng::new(seed);
    let mut reached = [false; 6];
    let mut headers = Vec::with_capacity(n);
    while headers.len() < n {
        let mut header = [0u8; 80];
        rng.fill(&mut header);
        let sel = match gr_cn_selections(&header) {
            Some(sel) => sel,
            None => panic!("shim refused a well-formed 80-byte header"),
        };
        for s in sel {
            assert!((0..=5).contains(&s), "CN selection out of range: {sel:?}");
            reached[s as usize] = true;
        }
        headers.push(header);
    }
    assert!(
        reached.iter().all(|&r| r),
        "seeded random input must reach all six CN flavors (reached {reached:?})"
    );
    headers
}

/// The reference suite also passes with the software AES path forced.
/// Every 20th vector is hashed (keeps this fast while spanning the files);
/// every vector's selections are checked so all six flavors are proven
/// reached; the auto (hardware where available) run is covered by
/// `ghostrider_vectors_match_core_reference`.
#[test]
fn vectors_pass_with_software_forced() {
    let _guard = ModeGuard::take();
    assert_eq!(gr_hw_mode_set(HW_FORCE_SW), HW_FORCE_SW);

    let dir = vectors_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => panic!("vectors dir {} unreadable: {e}", dir.display()),
    };
    let mut paths: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();

    let mut checked = 0usize;
    let mut reached = [false; 6];
    for path in &paths {
        let text = match std::fs::read_to_string(path) {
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
        for (idx, v) in vectors.iter().enumerate() {
            let header: Vec<u8> = from_hex(must(v["header"].as_str(), "header hex"));
            assert_eq!(
                header.len(),
                80,
                "{}: header must be 80 bytes",
                path.display()
            );
            let gr: Vec<u8> = from_hex(must(v["gr_hash"].as_str(), "gr_hash hex"));
            let mut header80 = [0u8; 80];
            header80.copy_from_slice(&header);
            // Selections of every vector count towards flavor coverage.
            if let Some(sel) = gr_cn_selections(&header80) {
                for s in sel {
                    reached[s as usize] = true;
                }
            }
            if idx % 20 != 0 {
                continue;
            }
            let h = pow_hash(&header80);
            assert_eq!(
                h.inner(),
                &to32(gr),
                "{}: software-forced mismatch",
                path.display()
            );
            checked += 1;
        }
    }
    assert!(checked >= 50, "only {checked} vectors checked");
    assert!(
        reached.iter().all(|&r| r),
        "software-forced inputs must reach all six CN flavors (reached {reached:?})"
    );
}

/// Differential: 300 seeded random headers hashed by both versions agree
/// byte-for-byte, and the inputs cover every one of the six CryptoNight
/// variants.
#[test]
fn hw_sw_differential_300_headers() {
    let _guard = ModeGuard::take();
    let headers = random_headers_reaching_all_flavors(300, 0x5E5E_5752_3030);
    for header in &headers {
        assert_eq!(gr_hw_mode_set(HW_FORCE_SW), HW_FORCE_SW);
        assert_eq!(gr_hw_active(), 0);
        let sw = pow_hash(header);
        assert_eq!(gr_hw_mode_set(HW_FORCE_HW), HW_FORCE_HW);
        assert_eq!(gr_hw_active(), i32::from(cpu_has_aes()));
        let hw = pow_hash(header);
        assert_eq!(sw, hw, "hardware/software AES disagree on a header");
    }
}

/// 200 real mainnet headers (first 200 in sorted file order) satisfy their
/// difficulty on the default (auto, hardware where available) path.
#[test]
fn mainnet_headers_below_target_auto_path() {
    let _guard = ModeGuard::take();
    assert_eq!(gr_hw_mode_set(HW_AUTO), HW_AUTO);

    let dir = vectors_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => panic!("vectors dir {} unreadable: {e}", dir.display()),
    };
    let mut paths: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();

    let mut checked = 0usize;
    for path in &paths {
        if checked >= 200 {
            break;
        }
        let text = match std::fs::read_to_string(path) {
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
            if checked >= 200 {
                break;
            }
            let header: Vec<u8> = from_hex(must(v["header"].as_str(), "header hex"));
            assert_eq!(
                header.len(),
                80,
                "{}: header must be 80 bytes",
                path.display()
            );
            let bits_src = must(v["bits"].as_str(), "bits hex");
            let bits: u32 = match u32::from_str_radix(bits_src, 16) {
                Ok(bits) => bits,
                Err(e) => panic!("vector in {}: bits not hex: {e}", path.display()),
            };
            let mut header80 = [0u8; 80];
            header80.copy_from_slice(&header);
            let h = pow_hash(&header80);
            let target = target_from_bits(bits);
            assert!(
                le_u256_leq(h.inner(), &target),
                "{}: GhostRider hash exceeds target {bits:08x}",
                path.display()
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 200, "expected exactly 200 headers");
}

/// Eight threads at once give the same results as a single-threaded run
/// (the detection and the per-thread scratchpad buffer are thread-safe).
#[test]
fn eight_threads_agree_with_single_thread() {
    let _guard = ModeGuard::take();
    assert_eq!(gr_hw_mode_set(HW_AUTO), HW_AUTO);
    let headers = random_headers_reaching_all_flavors(200, 0x4748_4F53_5430);

    // Single-threaded reference first.
    let reference: Vec<Hash256> = headers.iter().map(pow_hash).collect();

    // Eight threads, each hashing its quarter.
    let shared: Arc<Vec<[u8; 80]>> = Arc::new(headers);
    let mut handles = Vec::new();
    for t in 0..8usize {
        let sh = Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            let mut out = Vec::with_capacity(25);
            for h in sh.iter().skip(t * 25).take(25) {
                out.push(pow_hash(h));
            }
            out
        }));
    }
    let mut collected: Vec<Hash256> = Vec::with_capacity(reference.len());
    for handle in handles {
        match handle.join() {
            Ok(result) => collected.extend(result),
            Err(_) => panic!("worker thread panicked"),
        }
    }
    assert_eq!(collected.len(), reference.len(), "worker result count");
    for (i, (got, want)) in collected.iter().zip(reference.iter()).enumerate() {
        assert_eq!(got, want, "thread result differs at index {i}");
    }
}

/// The mode switch itself: stored-mode round-trips, and the hardware path
/// is on exactly when the CPU has AES (a detection that quietly says no
/// would only cost speed, so nothing else would notice it).
#[test]
fn hw_mode_switch_round_trips() {
    let _guard = ModeGuard::take();
    assert_eq!(gr_hw_mode_set(HW_FORCE_SW), HW_FORCE_SW);
    assert_eq!(gr_hw_mode_set(HW_FORCE_HW), HW_FORCE_HW);
    assert_eq!(gr_hw_active(), i32::from(cpu_has_aes()));
    assert_eq!(gr_hw_mode_set(HW_AUTO), HW_AUTO);
    assert_eq!(gr_hw_active(), i32::from(cpu_has_aes()));
}
