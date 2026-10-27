# assets/

Regtest asset-lifecycle transactions captured from the P0-05 regtest env
(5 nodes; SPORK_22_SPECIAL_TX_FEE + the asset sporks gated on by
`ensure_assets_ready`). Captured through P0-05's xtask asset pipeline
(`cargo xtask regtest create-asset / mint-asset / send-asset`, P0-05
worktree), which waits for IS locks before mining (P0-05-F fixes,
commit cceb9c42).

Each JSON carries `source` (the exact xtask invocation + env commit),
`captured_at`, `height`/`block_hash`, `raw_hex` and the node's decoded
view.

Files:

- `newasset_create.json` — `create-asset RLVEC<suffix> --maxmint 1000
  --decimals 2`: a root asset (tx **type 8** = TRANSACTION_NEW_ASSET).
  The asset id IS the create txid. The name suffix makes reruns unique
  (root-asset names are global).
- `mintasset.json` — `mint-asset <asset_id>`: mints the asset to the
  faucet (tx **type 10** = TRANSACTION_MINT_ASSET).
- `asset_transfer.json` — `send-asset <asset_id> 1.5 <addr>`: a 1.5-unit
  transfer to a fresh address (the asset-transfer form used by regtest;
  full asset-transfer coverage — including update-asset / type 9 — is
  DEFERRED to P1-B1 / P1-A2, per card P0-07B).

## Deferred

- `TRANSACTION_UPDATE_ASSET` (type 9) and any further transfer variants
  are DEFERRED to **P1-B1 / P1-A2** (owning cards for the full asset
  suite). No stubs are present; only the three transactions above.
