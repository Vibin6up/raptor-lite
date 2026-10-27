# clsig/

Live mainnet ChainLock (`clsig`) captures: relayed P2P messages observed on a
persistent peer connection (passive listen — the node's `mempool` handler
requires NODE_BLOOM and disconnects, so no mempool request is sent).

- `chainlocks.json` — captured ChainLocks: exactly **one** historical
  ChainLock was observed in the 300 s listen window (height 1,122,354, block
  `34f06550d4d7260e07cadd1d5472f08819d347a34d3a91dac7a13f82da96268f`). Each
  entry carries the raw fields (msg, captured_at, payload_hex, height,
  block_hash, 96-byte BLS signature) plus a `quorum_selection` object added
  by `derive`. For this historical entry there is no captured mnlistdiff
  with target == the CL block hash, so `quorum_selection` holds only the
  note "no mnlistdiff with target == CL block hash; candidates unavailable"
  — the spec 09 annotation (signing-quorum candidates, score, lowest-score
  winner, requestId, BLS sign_hash) is only computable when a captured
  mnlistdiff covers the CL's target block, and none did here.
- InstantSend locks: **0 observed** in the same window (recorded as
  `islocks: 0` in `test-vectors/.state.json`), so this folder has no
  islocks file.

Wire format: CChainLockSig (src/llmq/quorums_chainlocks.h) — i32 nHeight,
uint256 blockHash, CBLSSignature (96 bytes, legacy). Each file carries
`source`, `captured_at`, and the peer used.
