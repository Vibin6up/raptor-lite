<!-- 3.11 — verbatim from docs/PLAN.md §3.11 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.11 Bloom filters (BIP37)

Standard BIP37: MurmurHash3 with seed `nHashNum * 0xFBA4C795 + nTweak`, max 36,000 bytes, max 50 hash
functions, flags `BLOOM_UPDATE_NONE / ALL / P2PUBKEY_ONLY`. Raptor Lite uses `BLOOM_UPDATE_NONE` and inserts
its own outpoints (§5.8). Raptoreum's low throughput (≈5.4M txs over 1.35M blocks) makes **high
false-positive rates cheap**: a 2 % fp rate costs well under one extra tx per block.
