# merkle/

Real-mainnet Merkle vectors captured by `tools/vectors/merkle_mainnet.py`
(P2-BO-3) from the local mainnet node **p0-04** — /Raptoreum Core:2.0.4.1/
(version 2000401), read-only RPC `http://127.0.0.1:18776/` with `.cookie`
auth. The node was never stopped, restarted or reconfigured.

- `mainnet_blocks.json` — 8 multi-transaction blocks from the
  scan range heights 1457296..1462295 (tip 1462295, 5000 blocks
  back): tx counts 2, 3, 4, 5, 6, 7, 8, 44 plus the largest
  block seen (44 txs at height 1461727). Per block:
  `height`, `hash`, `merkleroot`, `txids` (RPC display strings),
  `header_hex` (`getblockheader <hash> false`, raw 80 wire bytes). Three
  blocks with >= 3 txs (heights 1462292, 1461727, 1462060)
  add `proofs`: `gettxoutproof` for one txid (index `len//2`) and for two
  non-adjacent txids (indices 0 and `len-1`), each `proof_hex` = 80-byte
  block header + `CPartialMerkleTree` over the block's txids, with
  `matched` = `verifytxoutproof` of the proof.

Every hash in the file is an RPC **display string** (Core prints uint256
reversed; AGENTS.md rule 7). Exact commands used: `getblockcount`,
`getblockhash <height>`, `getblock <hash> 1`, `getblockheader <hash> false`,
`gettxoutproof <txids>`, `verifytxoutproof <hex>`. Regenerate with
`python3 -I tools/vectors/merkle_mainnet.py`, then
`cargo xtask vectors lock`. The generator self-checks (exit non-zero on any
mismatch): a Python Core-rule Merkle over the txids (leaves
`bytes.fromhex(t)[::-1]`, sha256d of each pair, last node of an odd level
duplicated, root reversed once for display) equals `merkleroot`;
`sha256d(header_hex)` reversed equals `hash`; every proof starts with
`header_hex`; and `matched` equals the requested txids in order.

Consumed by `crates/rl-primitives` (card P2-BO-3): the header decodes to a
`BlockHeader` whose `hash()` and `merkle_root` reproduce the recorded
strings, `merkle::merkle_root` over the txids reproduces the header root,
and each proof's PMT extracts the matched txids, the header root and the
block's tx count.
