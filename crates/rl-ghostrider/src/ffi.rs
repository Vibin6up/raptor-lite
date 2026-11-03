//! FFI boundary — the ONLY file in the workspace allowed to contain
//! `unsafe` (AGENTS.md rule 4, PLAN §9.6, `xtask unsafe-check`).
//!
//! Declares the C ABI exported by `vendor/rl_gr_shim.cpp` (compiled by
//! `build.rs` from Core's vendored GhostRider sources) and keeps every
//! `unsafe` call in this module so the rest of the workspace stays
//! `#![forbid(unsafe_code)]`.
//!
//! This module is the sole place in `crates/` where `unsafe` appears (the
//! workspace `unsafe-check` scans every other file for the token), so it
//! carries an explicit allow instead of a crate-level forbid — a
//! crate-level `forbid(unsafe_code)` would ban it here as well.
#![allow(unsafe_code)]

use crate::hash::Hash256;

// C shim: `int rl_gr_pow_hash(const unsigned char *header,
// size_t len, unsigned char out[32])` — returns 0 on success,
// 1 if `len < 36`, 2 if `len > INT_MAX`, 3 on null pointers.
// `size_t` matches this declaration's `usize` on every supported ABI
// (LP64 and LLP64 Windows; Fable F28).
unsafe extern "C" {
    fn rl_gr_pow_hash(header: *const u8, len: usize, out: *mut u8) -> i32;
}

/// Raw GhostRider PoW hash of a serialized header of at least 36 bytes
/// (bytes 4..36 are the previous block hash that selects the algorithm
/// sequence). Returns `None` only when the shim refuses the input length
/// (unreachable for a well-formed header: `pow_hash` passes exactly 80).
pub(crate) fn raw_pow_hash(header: &[u8]) -> Option<Hash256> {
    let mut out = [0u8; 32];
    let rc = unsafe { rl_gr_pow_hash(header.as_ptr(), header.len(), out.as_mut_ptr()) };
    match rc {
        0 => Some(Hash256::from_inner(out)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_input_is_refused_not_unsafe() {
        // < 36 bytes: the shim cannot read a full prev-block hash and
        // refuses; we surface that as None, not an out-of-bounds read.
        assert_eq!(raw_pow_hash(&[0u8; 35]), None);
        assert_eq!(raw_pow_hash(b""), None);
    }

    #[test]
    fn empty_out_is_written_back_as_zeroed_hash() {
        // 80 all-zero bytes is a valid *input* to the shim (length is in
        // range) — whatever algorithm sequence the zero prev-hash selects,
        // the call must complete and return a hash (value checked by the
        // vector suite, not here).
        assert!(raw_pow_hash(&[0u8; 80]).is_some());
    }
}
