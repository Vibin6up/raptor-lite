<!-- 3.8 — verbatim from docs/PLAN.md §3.8 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.8 Smartnode list (DIP4)

- `getmnlistd(baseBlockHash, blockHash)` → `mnlistdiff`: `baseBlockHash, blockHash, cbTxMerkleTree (partial
  merkle tree), cbTx, deletedMNs[], mnList[] (SML entries), deletedQuorums[(llmqType u8, quorumHash)],
  newQuorums[CFinalCommitment]`. `baseBlockHash = 0` gives the full list.
- Verify in this order:
  1. `cbTxMerkleTree` proves `cbTx` is in block `blockHash` (merkle root == our header's `hashMerkleRoot`).
  2. Apply diff to the stored list; SML merkle root (entries sorted by `proRegTxHash`, leaf = SHA256d of
     the serialized SML entry) == `cbTx.merkleRootMNList`.
  3. Active quorum set root (leaves = SHA256d of each serialized active `CFinalCommitment`, sorted) ==
     `cbTx.merkleRootQuorums` (Core: `CalcCbTxMerkleRootQuorums`).
- **Ordering gotcha:** every "sorted" / "lowest" on a 256-bit value in Core uses `base_blob::Compare` =
  **`memcmp` over the raw stored bytes** (byte 0 first), *not* numeric order of the reversed hex string.
  This applies to the SML sort, the quorum-root sort and quorum selection scores (§3.9).
- Quorum public keys (48-byte BLS G1, legacy serialization) come from `newQuorums[].quorumPublicKey`.
