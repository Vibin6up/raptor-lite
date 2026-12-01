//! GhostRider PoW hash over Raptoreum Core's own sources via FFI (PLAN §4.2).
//!
//! This crate compiles Core's `src/hash_selection.cpp` + the 15 core hash
//! algorithms + 6 CryptoNight variants exactly as
//! `contrib/ghostrider-py/setup.py` does (same file list, include dirs and
//! `-O2`; see `build.rs`), plus a C shim exposing `HashGR` over a C ABI
//! (`vendor/rl_gr_shim.cpp`). It is the only crate in the workspace with an
//! FFI boundary: all of it lives in the private `ffi` module, and the
//! workspace FFI confinement check (`cargo xtask gate card`) keeps it there.
//!
//! # Correctness
//! GhostRider selects its algorithm sequence from nibbles of the *previous
//! block hash*, so an implementation can be right for some headers and wrong
//! for others (spec 02-headers-pow.md §3.2). Correctness is therefore proven
//! by `tests/gr_vectors.rs` against 2,000+ real mainnet headers
//! (`tools/vectors/ghostrider/`), not by a handful of spot checks.
//!
//! # Byte order
//! `pow_hash` returns a [`Hash256`] whose inner bytes are the stored
//! (internal little-endian) order Core produces; `Display` prints the
//! reversed (RPC) order, like Core RPC output.
//!
//! # Safety
//! This crate is the workspace's single FFI boundary. All raw (non-safe)
//! blocks are confined to `src/ffi.rs` — the only file in `crates/` allowed to
//! contain them (PLAN §9.6). The gate's token scan enforces this by grepping
//! every other source file for the offending token, so this crate
//! deliberately does NOT carry a crate-level `#![forbid]` on raw blocks: a
//! crate-level forbid would also ban them inside `ffi`.

mod ffi;
mod hash;

pub use hash::Hash256;

/// The GhostRider proof-of-work hash of a serialized 80-byte block header
/// (`nVersion i32 | hashPrevBlock 32 | hashMerkleRoot 32 | nTime u32 |
/// nBits u32 | nNonce u32`, little-endian) — spec 02-headers-pow.md §3.2.
///
/// This is the PoW hash fed to `CheckProofOfWork` (NOT the block ID, which
/// is SHA256d of the same header). The result is in stored byte order;
/// display it via `Hash256`'s `Display` (reversed, like Core RPC).
pub fn pow_hash(header: &[u8; 80]) -> Hash256 {
    match ffi::raw_pow_hash(header) {
        Some(h) => h,
        // Unreachable: the shim refuses only len < 36 or > INT_MAX, and we
        // always pass exactly 80 well-formed bytes through a valid pointer.
        None => panic!("rl-ghostrider: shim rejected an 80-byte header (impossible state)"),
    }
}

/// Free the 2 MB work buffer [`pow_hash`] keeps for this thread on a CPU
/// with AES (the next hash makes a new one; the end of the thread frees it
/// too).
pub fn release_buffer() {
    ffi::release_scratch();
}

/// Test-only (P7-S2): set the AES path of the vendored hash — `0` auto
/// (detect AES at first use), `1` force the hardware path, `2` force the
/// software path. A forced hardware request degrades to the detected
/// result on a CPU/target without AES-NI, so the call then runs the
/// software code. Returns the mode stored after the call. Hidden: driven
/// by the differential tests in `tests/gr_vectors.rs`, not part of the
/// stable API.
#[doc(hidden)]
pub fn gr_hw_mode_set(mode: i32) -> i32 {
    ffi::hw_mode_set(mode)
}

/// Test-only (P7-S2): `1` if a hash call right now takes the hardware
/// path, `0` otherwise. Hidden: not part of the stable API.
#[doc(hidden)]
pub fn gr_hw_active() -> i32 {
    ffi::hw_active()
}

/// Test-only (P7-S2): the three CryptoNight selections (`0..5` each) the
/// hash makes for this header — lets a test prove its inputs reach every
/// one of the six CN flavors. Hidden: not part of the stable API.
#[doc(hidden)]
pub fn gr_cn_selections(header: &[u8; 80]) -> Option<[i32; 3]> {
    ffi::cn_selections(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_deterministic_and_input_sensitive() {
        let mut h1 = [0u8; 80];
        h1[79] = 1; // nonce = 1
        let a = pow_hash(&h1);
        assert_eq!(a, pow_hash(&h1)); // deterministic
        let mut h2 = h1;
        h2[0] ^= 1; // flip one version bit
        assert_ne!(a, pow_hash(&h2)); // input-sensitive
        // Display is 64 lowercase hex chars (reversed order).
        assert_eq!(a.to_string().len(), 64);
    }
}
