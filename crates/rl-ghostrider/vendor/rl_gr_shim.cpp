// Raptor Lite — GhostRider FFI shim (rl_gr_shim).
//
// This is Raptor Lite's binding over Raptoreum Core's own GhostRider
// implementation (PLAN §4.2, spec 02-headers-pow.md §3.2). It is a C-ABI
// replacement for `contrib/ghostrider-py/ghostridermodule.cpp` (kept in this
// directory for reference): same logic, no Python.
//
//   uint256 prev_block_hash;
//   memcpy(prev_block_hash.begin(), input + 4, 32);
//   uint256 result = HashGR(input, input + len, prev_block_hash);
//
// so the hash returned is by construction the hash the node computes in
// CBlockHeader::ComputeHash(). The result is written in internal
// (little-endian) byte order, matching the node and Core RPC "as stored".
//
// Security notes (mirror the Python binding's boundary checks):
//  * `len < 36` cannot read a full previous-block hash -> refuse (rc 1).
//  * HashGR (src/hash.h) narrows `len` into an `int` to build `lenToHash`;
//    `len > INT_MAX` would narrow to a negative int and be read back as a
//    huge size_t (out-of-bounds read). Refuse it here (rc 2) instead of let
//    it reach the vendored consensus code. Callers pass exactly 80-byte
//    headers, so neither branch is reachable from `pow_hash`.
//  * The length argument is `size_t`, which matches the Rust `usize` the FFI
//    side passes on every target ABI: LP64 (Linux/macOS, 64-bit) and LLP64
//    (Windows, where `unsigned long` would be only 32 bits and the call
//    would work by accident at best — Fable F28).

#include <hash.h>
#include <uint256.h>
#include <hash_selection.h>

#include <climits>
#include <cstddef>
#include <cstring>
#include <vector>

// P7-S2 (test-only): the AES-NI mode switch, implemented in the vendored
// aesni.c / slow-hash.c (modes: 0 auto, 1 force hardware, 2 force software;
// a forced hardware mode degrades to the detected result on a CPU/target
// without AES-NI).
extern "C" void gr_aes_set_test_mode(int mode);
extern "C" int gr_aes_get_test_mode(void);
extern "C" int gr_aes_hw_active(void);
// P7-S2-f1: lend this thread a scratchpad (slow-hash.c), or take it back
// with a null pointer.
extern "C" void gr_scratch_lend(unsigned char *buf, size_t cap);

extern "C" {

/// Compute the GhostRider PoW hash of `header` into `out` (32 bytes, internal
/// little-endian order).
/// `scratch` (may be null) is lent to the hash for this call: 2 MB holds
/// every CryptoNight page; with less, or none, the hash allocates its own.
/// Returns 0 on success, 1 if `len < 36`, 2 if `len > INT_MAX`.
int rl_gr_pow_hash(const unsigned char *header, size_t len,
                   unsigned char out[32], unsigned char *scratch,
                   size_t scratch_len) {
    if (header == nullptr || out == nullptr) return 3;
    if (len < 36) return 1;
    if (len > static_cast<size_t>(INT_MAX)) return 2;

    uint256 prev_block_hash;
    std::memcpy(prev_block_hash.begin(), header + 4, 32);

    gr_scratch_lend(scratch, scratch_len);
    uint256 result = HashGR(header, header + len, prev_block_hash);
    gr_scratch_lend(nullptr, 0);

    std::memcpy(out, result.begin(), 32);
    return 0;
}

/// P7-S2 (test-only): set the AES path of the vendored `cn_slow_hash` —
/// 0 = auto (detect AES at first use), 1 = force the hardware path,
/// 2 = force the software path. A forced hardware request degrades to the
/// detected result on a CPU/target without AES-NI (the call then runs the
/// software code). Returns the mode stored after the call.
int rl_gr_hw_mode_set(int mode) {
    gr_aes_set_test_mode(mode);
    return gr_aes_get_test_mode();
}

/// P7-S2 (test-only): 1 if a hash call right now takes the hardware path
/// (auto-with-AES or forced hardware on an AES CPU), 0 otherwise.
int rl_gr_hw_mode_get(void) { return gr_aes_hw_active(); }

/// P7-S2 (test-only): the three CryptoNight selections `HashGR` makes for
/// this header — the same construction as inside `HashGR` (hash.h), so a
/// test can prove its inputs actually reach each of the six CN flavors.
/// Writes `out3[0..3]` (each in 0..5) and returns 0, or 1 if `header` or
/// `out3` is null or `len < 36`.
int rl_gr_cn_selections(const unsigned char *header, size_t len, int out3[3]) {
    if (header == nullptr || out3 == nullptr || len < 36) return 1;
    uint256 prev_block_hash;
    std::memcpy(prev_block_hash.begin(), header + 4, 32);
    HashSelection hash_selection(prev_block_hash,
                                 {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14},
                                 {0, 1, 2, 3, 4, 5});
    std::vector<int> cn = hash_selection.getCnIndexes();
    if (cn.size() < 3) return 2;
    out3[0] = cn[0];
    out3[1] = cn[1];
    out3[2] = cn[2];
    return 0;
}

}  // extern "C"
