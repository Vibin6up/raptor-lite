# clsig — captured mainnet ChainLock vector (P0-04)

Real Raptoreum mainnet data captured against a fully-synced local `raptoreumd`
node (binary built from Raptor3um/raptoreum develop@458a069, datadir
`~/.cache/raptor-lite/p0-04-node`, P2P port 18775) on 2026-10-26.

## Files

| file            | bytes    | contents |
|-----------------|----------|----------|
| `clsig.bin`     | 132      | One `CChainLockSig`: `i32le nHeight ‖ blockHash (32B, internal byte order) ‖ BLS signature (96B)`. |
| `quorums.bin`   | 340      | The 4 ChainLock-signer quorums at the sign height. Layout: `u32le count(4)` then per entry `u32le activation_height ‖ quorumHash (32B) ‖ quorumPublicKey (48B compressed G1)`. |
| `quorums.json`  | ~14 KB   | Provenance: all 56 `newQuorums` of the raw diff (type, quorumHash, base-block height, bitset sizes, 48-byte public keys). |
| `mnlistdiff.raw`| 244,986  | Raw P2P `mnlistdiff` response to `getmnlistd(0 → 1122354)`. Head: `baseHash(32B, zero) ‖ blockHash(32B)`; then PMPT+cbTx, deleted MNs, MN list, deleted quorums, then the 56 `CFinalCommitment v2` entries (verified to parse byte-exact to EOF). |

## Ground truth (verified against the node, 2026-10-26)

- `clsig.bin` → height **1,122,354**; block hash equals `getblockhash(1122354)`
  (internal byte order); the block has 337k+ confirmations.
- `mnlistdiff.raw` target block = 1,122,354 (same block the ChainLock seals).
- Every `quorumHash` in `quorums.json` is the hash of a real DKG-interval base
  block (each resolves via `getblock`).
- ChainLock quorum type on mainnet: `consensus.llmqTypeChainLocks = LLMQ_400_60`
  (= 2, 400 members, `signingActiveQuorumCount = 4`) — `chainparams.cpp` mainnet,
  `llmq/quorums_parameters.h`. The 4 type-2 entries in `quorums.bin` are exactly
  the commitments a node retains (pruned to the active window), i.e. the pool
  `GetMinedCommitmentsUntilBlock` would scan at 1,122,354 − 8 = 1,122,346.

## Semantics used by the tests

- `activation_height` = height of the DKG-interval base block (the block whose
  hash is `quorum_hash`); Core compares it against `sign_height − 8`.
- `quorumHash` = `CFinalCommitment::quorumHash` = the DKG-interval base-block
  hash (NOT the block that mined the commitment; the mined block is tracked
  separately by Core).
- Selection (§3.9 / `SelectQuorumForSigning`): lowest
  `SHA256d(u8 llmqType ‖ quorumHash ‖ selectionHash)` among the 4 most recent
  qualifying commitments; ChainLock `selectionHash` = `requestId` =
  `SHA256d(varint(5) ‖ "clsig" ‖ u32le(height))`.

## Reproduction

`tools/vectors/capture_p2p.py` (one persistent P2P connection to the local
node): version handshake → `mempool` → wait for `MSG_CLSIG` (29) inv →
`getdata` → `CChainLockSig` (132B) → `getmnlistd` → `mnlistdiff` (raw) → parse
`CFinalCommitment v2` entries.
