<!-- 3.2 — verbatim from docs/PLAN.md §3.2 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.2 Headers and proof of work

- 80-byte header: `nVersion i32 | hashPrevBlock 32 | hashMerkleRoot 32 | nTime u32 | nBits u32 | nNonce u32` (LE).
- **Block hash = SHA256d(header)** — cheap. This is the block ID and what `hashPrevBlock` links to.
- **PoW hash = GhostRider(header)**, seeded by `hashPrevBlock` (`CBlockHeader::ComputeHash` →
  `HashGR(BEGIN(nVersion), END(nNonce), hashPrevBlock)`). The algorithm order (15 core hashes in 3 groups
  of 5, plus 6 CryptoNight variants with scratchpads up to 2 MB) is chosen from nibbles of the previous
  block hash, so **an implementation can be right for some headers and wrong for others** — vectors
  must cover thousands of headers, not a handful.
- Valid PoW: `uint256_le(gr_hash) <= target(nBits)` and `target <= powLimit`, compact-encoding rules as
  in Bitcoin (`CheckProofOfWork`).
- Raptor Lite's GhostRider is a **binding over Core's own sources** (exactly like `contrib/ghostrider-py`
  compiles `src/hash_selection.cpp` + primitives), never a reimplementation.
