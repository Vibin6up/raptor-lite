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

## Mined heights (resolved 2026-10-27, P0-04-F)

`quorums.bin` carries only the DKG-interval base heights. The block that actually
MINED each of the four captured commitments was resolved from the same local
non-pruned node (tip **1,459,668** per `getblockchaininfo` at resolution time) via
`quorum info 2 <quorumHash>` → `minedBlock` → `getblock <minedBlock>.height`
(cookie-auth POST per the P0-04 capture notes:
`CRED=$(cat ~/.cache/raptor-lite/p0-04-node/.cookie); curl -s -u "$CRED" -X POST …
http://127.0.0.1:18776/`):

| activation_height | mined_height | mined block (internal byte order) | confirmations |
|-------------------|--------------|-----------------------------------|---------------|
| 1,064,160 | **1,064,182** | `7f8f21f17f8a2d68167c1b56f17e4496059e3489a81af4717ec4149e1cf74c55` | 395,487 |
| 1,065,600 | **1,065,622** | `4c08378d9e3be66c7a4d2ef41166cf61b9a3eff2a52c6b41cbec112373497165` | 394,047 |
| 1,068,120 | **1,068,142** | `ee69a44a737d2619d8afae8ce5d56a09e277a8e79ddf75a2eeb78d7688a3ab7a` | 391,527 |
| 1,068,480 | **1,068,501** | `6f866f72b664c0284d4cb6ada03963af9e35a89c300ca97d3d34be8646ed9c1f` | 391,168 |

Context: `quorum list 6` shows exactly six type-2 commitments on the chain so far
(two older: base 1,063,440 → mined 1,063,462; base 1,063,080 → mined 1,063,102).
All four mined heights are ≤ 1,122,346 (the sign-height−8 start), so the mined-based
pool at the captured sign height is identical to the base-based one — and the
`quorum list` active window (node's own `ScanQuorums` at tip) matches the capture
exactly, newest-mined-first. These mined heights feed the `mined_height` field of
`rl-bls` `Quorum` (hardcoded in `crates/rl-bls/src/lib.rs::vectors::MINED_HEIGHTS`
with this table as provenance; `quorums.bin`'s frozen layout is unchanged).

## Semantics used by the tests

- `activation_height` = height of the DKG-interval base block (the block whose
  hash is `quorum_hash`).
- `mined_height` = height of the block that MINED the commitment (see
  "Mined heights" above). Core's §3.9 pool filter compares THIS (not
  `activation_height`) against `sign_height − 8` (`GetMinedCommitmentsUntilBlock`,
  `nMinedHeight`); when the two disagree, Core wins.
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
