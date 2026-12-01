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

use std::cell::RefCell;

use crate::hash::Hash256;

// C shim: `int rl_gr_pow_hash(const unsigned char *header,
// size_t len, unsigned char out[32], unsigned char *scratch,
// size_t scratch_len)` — returns 0 on success, 1 if `len < 36`,
// 2 if `len > INT_MAX`, 3 on null pointers. `scratch` is written during
// the call and not kept; too small (or empty) is allowed.
// `size_t` matches this declaration's `usize` on every supported ABI
// (LP64 and LLP64 Windows; Fable F28).
unsafe extern "C" {
    fn rl_gr_pow_hash(
        header: *const u8,
        len: usize,
        out: *mut u8,
        scratch: *mut u8,
        scratch_len: usize,
    ) -> i32;
}

// P7-S2 (test-only): the AES path switch of the vendored `cn_slow_hash`.
// `rl_gr_hw_mode_set(mode)`: 0 = auto (detect AES at first use),
// 1 = force the hardware path, 2 = force the software path; a forced
// hardware request degrades to the detected result on a CPU/target without
// AES-NI, so it is never an illegal instruction. Returns the mode stored
// after the call. `rl_gr_hw_mode_get()` is 1 if a hash call right now
// takes the hardware path, 0 otherwise. `rl_gr_cn_selections(header, len,
// out3)` writes the three CryptoNight selections the hash makes for the
// header (each in 0..5, the same construction as inside `HashGR`) so a
// test can prove its inputs reach every CN flavor; it returns 0 on
// success and 1 for a null pointer or `len < 36`.
unsafe extern "C" {
    fn rl_gr_hw_mode_set(mode: i32) -> i32;
    fn rl_gr_hw_mode_get() -> i32;
    fn rl_gr_cn_selections(header: *const u8, len: usize, out3: *mut i32) -> i32;
}

/// Test-only (P7-S2): set the AES path of the vendored hash — `0` auto,
/// `1` force hardware, `2` force software. Returns the mode stored after
/// the call. Driven by `tests/gr_vectors.rs`; not part of the stable API.
pub(crate) fn hw_mode_set(mode: i32) -> i32 {
    unsafe { rl_gr_hw_mode_set(mode) }
}

/// Test-only (P7-S2): `1` if a hash call right now takes the hardware
/// path, `0` otherwise. Not part of the stable API.
pub(crate) fn hw_active() -> i32 {
    unsafe { rl_gr_hw_mode_get() }
}

/// Test-only (P7-S2): the three CryptoNight selections (`0..5` each) the
/// hash makes for this header. `None` when the shim refuses the input.
/// Not part of the stable API.
pub(crate) fn cn_selections(header: &[u8]) -> Option<[i32; 3]> {
    let mut out3 = [0i32; 3];
    let rc = unsafe { rl_gr_cn_selections(header.as_ptr(), header.len(), out3.as_mut_ptr()) };
    match rc {
        0 => Some(out3),
        _ => None,
    }
}

/// The largest CryptoNight page (P7-S2-f1).
const SCRATCH_BYTES: usize = 2 * 1024 * 1024;

thread_local! {
    /// This thread's scratchpad for the hardware path, so a hash doesn't
    /// allocate up to 2 MB three times. Made at the thread's first hash,
    /// freed at its end or by [`release_scratch`].
    static SCRATCH: RefCell<Vec<u128>> = const { RefCell::new(Vec::new()) };
}

/// Free this thread's scratchpad (the next hash makes a new one).
pub(crate) fn release_scratch() {
    let _ = SCRATCH.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            *s = Vec::new();
        }
    });
}

/// Raw GhostRider PoW hash of a serialized header of at least 36 bytes
/// (bytes 4..36 are the previous block hash that selects the algorithm
/// sequence). Returns `None` only when the shim refuses the input length
/// (unreachable for a well-formed header: `pow_hash` passes exactly 80).
pub(crate) fn raw_pow_hash(header: &[u8]) -> Option<Hash256> {
    let mut out = [0u8; 32];
    let mut hash = |scratch: &mut [u128]| unsafe {
        rl_gr_pow_hash(
            header.as_ptr(),
            header.len(),
            out.as_mut_ptr(),
            scratch.as_mut_ptr().cast(),
            size_of_val(scratch),
        )
    };
    let lent = SCRATCH.try_with(|s| {
        let mut s = s.try_borrow_mut().ok()?;
        if s.is_empty() && hw_active() == 1 {
            *s = vec![0; SCRATCH_BYTES / size_of::<u128>()];
        }
        Some(hash(&mut s))
    });
    // No buffer (the thread is ending): the hash allocates its own.
    let rc = match lent {
        Ok(Some(rc)) => rc,
        _ => hash(&mut []),
    };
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

    /// P7-S2-f1: the same hash with a fresh, a used, a released and no
    /// scratchpad, and no buffer is left after a release.
    #[test]
    fn the_scratchpad_never_changes_a_hash() {
        let kept = || SCRATCH.with(|s| size_of_val(&s.borrow()[..]));
        let header = [7u8; 80];
        let first = raw_pow_hash(&header);
        assert!(first.is_some());
        assert_eq!(kept(), if hw_active() == 1 { SCRATCH_BYTES } else { 0 });
        assert!(raw_pow_hash(&[9u8; 80]).is_some());
        assert_eq!(raw_pow_hash(&header), first);
        release_scratch();
        assert_eq!(kept(), 0);
        assert_eq!(raw_pow_hash(&header), first);
        let busy = SCRATCH.with(|s| {
            let _held = s.borrow_mut();
            raw_pow_hash(&header)
        });
        assert_eq!(busy, first);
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
