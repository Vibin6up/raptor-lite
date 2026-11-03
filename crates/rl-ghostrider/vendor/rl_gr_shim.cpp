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

#include <climits>
#include <cstddef>
#include <cstring>

extern "C" {

/// Compute the GhostRider PoW hash of `header` into `out` (32 bytes, internal
/// little-endian order).
/// Returns 0 on success, 1 if `len < 36`, 2 if `len > INT_MAX`.
int rl_gr_pow_hash(const unsigned char *header, size_t len,
                   unsigned char out[32]) {
    if (header == nullptr || out == nullptr) return 3;
    if (len < 36) return 1;
    if (len > static_cast<size_t>(INT_MAX)) return 2;

    uint256 prev_block_hash;
    std::memcpy(prev_block_hash.begin(), header + 4, 32);

    uint256 result = HashGR(header, header + len, prev_block_hash);

    std::memcpy(out, result.begin(), 32);
    return 0;
}

}  // extern "C"
