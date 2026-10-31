# merkleblock/

Real-mainnet `merkleblock` (BIP37) vectors captured by card P3-A4-4F from
the local mainnet node **p0-04** — /Raptoreum Core:2.0.4.1/
(version 2000401), read-only RPC `http://127.0.0.1:18776/` with `.cookie`
auth. The node was never stopped, restarted or reconfigured.

- `mainnet_1tx_height1462530.json` — `gettxoutproof` for the sole (coinbase)
  txid of a 1-transaction block. 119 bytes: 80-byte header + a 39-byte
  `CPartialMerkleTree` (1 hash, 1 flag byte).
- `mainnet_3tx_height1462540.json` — `gettxoutproof` for a non-coinbase
  txid (index 1) of a 3-transaction block. 183 bytes: 80-byte header + a
  103-byte `CPartialMerkleTree` (3 hashes, 1 flag byte).

Per file: `height`, `blockhash`, `txid` (the requested txid),
`block_tx_count`, `matched` (the `verifytxoutproof` result — equal to the
requested txid), and `raw` = the exact hex the RPC returned. Every hash in
a file is an RPC **display string** (Core prints uint256 reversed;
AGENTS.md rule 7).

`raw` is the full `CMerkleBlock` serialization and nothing else: 80-byte
block header followed by `CPartialMerkleTree` (`nTransactions u32 LE |
cs hashCount | 32-byte hashes in traversal order | cs flagLen | flag
bytes`). Core `CMerkleBlock::SERIALIZE_METHODS` (src/merkleblock.h:153
@458a069) reads only `obj.header` and `obj.txn` — the matched txids
(`vMatchedTxn`) are never serialized. These bytes are what a filtered
peer receives on the wire as a `merkleblock` message payload; they are
also what a node with the wrong codec (expecting a `totalTransactions`
u32 before the tree and a matched-txid list after it) misparses — the
bug P3-A4-4F fixes.

Exact commands used: `getblockhash <height>`, `getblock <hash> 1`,
`gettxoutproof '["<txid>"]' <blockhash>`, `verifytxoutproof <hex>`.
Regenerate the same way against the node, then `cargo xtask vectors lock`.

Consumed by `crates/rl-p2p` (`tests/merkleblock_vectors.rs`): each `raw`
decodes through `Payload::decode` ("merkleblock"); the header decodes to a
`BlockHeader` whose `merkle_root` equals the PMT's extracted root; the
extracted matches include the requested txid (display hex → stored bytes
via `from_display_hex`) and equal `matched`; and re-encoding gives the
identical bytes.
