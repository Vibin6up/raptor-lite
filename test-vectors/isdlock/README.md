# isdlock/

Regtest InstantSend locks captured on the P0-05 regtest env (5 nodes:
4 smartnodes + faucet, DIP3, LLMQ_5_60 quorum, ChainLocks active).

## Files

One JSON per lock message observed on the wire: `isdlock_<txid>.json`
(an `isdlock_unparsed.json` would hold a lock whose payload failed local
parse; none in this corpus). Each file carries:

- `source` — how it was captured (passive p2p listen on node0, message
  `isdlock`, protocol 70220, nVersion=1)
- `captured_at` — unix timestamp
- `raw_payload_hex` — the raw message bytes exactly as received
- parsed fields — txid, block height, and the quorum/commitment metadata
  `p2p_capture.py` extracts from the payload

The listener ran for the whole capture run (types 0–6 + asset pipeline +
mnlistdiff), so the set reflects every InstantSend lock the network
issued while transactions were being created, minted, sent, and quorum
commitment blocks mined.

## Scope notes

- Regtest only by design — no mainnet networking on this card. Mainnet
  finality vectors live in the P0-07A corpus (`clsig/chainlocks.json`
  holds the single historical ChainLock at h1,122,354).
- The locks are real wire messages from a live regtest chain: heights
  and hashes reference the capture run's chain state and are not
  reproducible across env rebuilds. What downstream tests validate is
  the serialization format and structure, not the exact values.
