# clsig/

Live mainnet ChainLock (`clsig`) captures: relayed P2P messages observed on a
persistent peer connection (passive listen — the node's `mempool` handler
requires NODE_BLOOM and disconnects, so no mempool request is sent).

- `chainlocks.json` — captured ChainLocks; each entry is annotated by
  `derive` with the spec 09 quorum-selection context: signing quorum
  candidates (type 2, mined at/before signHeight-8, newest 4),
  `score = SHA256d(llmqType || quorumHash || requestId)`, lowest-score
  winner, `requestId = SHA256d(ser_string("clsig") || nHeight)`, and the
  BLS `sign_hash = SHA256d(type || quorumHash || requestId || blockHash)`
  for later signature verification.
- `islocks.json` — any InstantSend locks observed in the same window.

Wire format: CChainLockSig (src/llmq/quorums_chainlocks.h) — i32 nHeight,
uint256 blockHash, CBLSSignature (96 bytes, legacy). Each file carries
`source`, `captured_at`, and the peer used.
