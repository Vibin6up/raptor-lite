# mainnet/

`watch.json` — SmartNode-list watch corpus (§3.8): **3 public mainnet
addresses × 10–200 transactions each**, all real mainnet data.

## What a "transaction" is here

RTM mainnet has **superblocks disabled** (`nSuperblockStartBlock = INT_MAX`,
`src/chainparams.cpp`, reference source develop@458a069). MN rewards are paid
as **coinbase outputs**: `CSmartnodePayments::GetBlockTxOuts` pays exactly one
SML payee per block (rotating over the deterministic simplified MN list).
So an address's transaction history in this corpus = the sequence of coinbase
payment outputs sent to that address's P2PKH script (`76a914<h160>88ac`).
Each entry records the true block height, block hash, vout index and value —
re-verifiable via RPC `getblock(hash, 2)` or by re-scanning the chain.

## Addresses (base58check, mainnet `PUBKEY_ADDRESS` prefix 0x3C → "R…")

| address | txs | first h | last h |
|---|---|---|---|
| `RHkVoh5Fq4VxbLqGb1sMRzPgu6tiuQx2i9` | 200 | 443204 | 608946 |
| `RRiiUQpVGbLhDA9ZbEXhfd1Fa9XgHLfuX1` | 200 | 208947 | 317510 |
| `RBeXcNDTHi97PY6gfubMckLLVNYuHGD5qb` | 199 | 209516 | 317521 |

Selection: all coinbase payee scripts across the full chain (5475 distinct)
were counted; these are the 3 highest-count addresses whose **full-chain**
payment count already lies in [10, 200] (no truncation —
`payments_in_window == len(txs)` for each). Note: no address on the
*current* (tip) smartnode list qualifies — long-running MNs exceed 200
payments, recently registered ones have <10 — so the three are historical
payees (not on the list at tip; `mn_context` is null).

## Provenance

- **Source**: local fully-synced mainnet `raptoreumd` (read-only; P0-04 env) —
  P2P full-chain fetch from `127.0.0.1:18775`, then coinbase output scan.
  No external endpoint: the explorer has no address-tx-list API and
  Blockchair does not support RTM; no public RTM ElectrumX was found
  (but-electrumx not located via the GitHub API).
- **Tool**: `tools/vectors/mainnet_watch.py` (fetch/scan/selftest), run at
  repo commit `2fd528eb`; wire notes baked in: getdata CInv `MSG_BLOCK = 2`
  (Dash-style), RTM packed tx header `version | type<<16`
  (`src/primitives/transaction.h`).
- **Chain**: genesis `b79e5df0…cae0`, capture tip height **1,459,760**,
  `captured_at` `2026-10-27T08:23:38Z` (see `source`/`captured_at` in the file).
- **Verification**: every recorded payment (200+200+199 = 599) was
  re-fetched via RPC `getblock(hash, 2)` on the same node and compared
  field-by-field (height, vout, value, script) — all OK; per-address status
  recorded in `spotcheck[]` inside `watch.json`. The scan also anchors
  heights: the first fetched block must be the genesis child
  (`getheaders` from the genesis locator starts at height 1).

## Reproduce

```
python3 tools/vectors/mainnet_watch.py fetch --peer 127.0.0.1:18775 \
  --out <scratch>/mainnet_full.bin            # ~1.46M blocks, ~11.9 GB
python3 tools/vectors/mainnet_watch.py scan \
  --blocks <scratch>/mainnet_full.bin \
  --out test-vectors/mainnet/watch.json \
  --count 3 --limit 200 \
  --rpc 127.0.0.1:18776 --cookie <node>/.cookie --verify-all
python3 tools/vectors/mainnet_watch.py selftest   # synthetic parse fixture
```
