# tx/

Raw Raptoreum transactions (types 0–10 + asset transfers), captured live on
the P0-05 regtest env (5 nodes: 4 smartnodes + faucet, DIP3, LLMQ_5_60
quorum, InstantSend + ChainLock, SPORK_22_SPECIAL_TX_FEE active). Each JSON
carries:

- `source` — the exact command/xtask verb + env commit that produced the tx
- `captured_at` — wall-clock UTC of capture
- `height` / `block_hash` — where the tx landed
- `raw_hex` — the wire bytes as returned by `getrawtransaction`
- `type` — the tx type field reported by the node (`getblock` verbose)
- `decoded` — `decoderawtransaction` output

Files:

- `type0_normal.json` — plain RTM payment (faucet → new address, 1 RTM).
- `type1_protx_register.json` — `protx register_fund` (collateral 10 RTM,
  15 RTM payout pre-funded; tx type 1 = TRANSACTION_PROVIDER_REGISTER).
- `type2_protx_update_service.json` — `protx update_service` (new service
  address; operator BLS key signs; type 2 = TRANSACTION_PROVIDER_UPDATE_SERVICE).
- `type3_protx_update_registrar.json` — `protx update_registrar` (operator
  key change only; voting/payout untouched; fees come from the funded
  payout; type 3 = TRANSACTION_PROVIDER_UPDATE_REGISTRAR).
- `type4_protx_revoke.json` — `protx revoke` (signed with the CURRENT
  operator key installed by the type-3 update; reason 0; type 4 =
  TRANSACTION_PROVIDER_REVOKE).
- `type5_coinbase.json` — regtest coinbase with the special RTM CBtx
  (mnListMerkleRoot + merkleRootQuorums commitments; type 5 =
  TRANSACTION_COINBASE).
- `type6_quorum_commitment.json` — final DKG commitment mined by the
  framework (type 6 = TRANSACTION_QUORUM_COMMITMENT).

## Types 7–10 + asset transfers (added by P1-B1)

These are now captured in this folder via `tools/vectors/p1b1_vectors.py`,
run against a fresh P0-05 regtest env (`tools/regtest/rl_env.py up` —
SPORK_22_SPECIAL_TX_FEE active, assets forked at height 830; futures fork
active from block 1). The driver brings up the env, generates each tx with
the faucet wallet, and records `getrawtransaction` bytes + the node-reported
txid (display-reversed SHA256d, i.e. the same string Core RPC returns):

- `type7_future.json` — `CFutureTx` (nVersion 3): funded with a dedicated
  1.000256 RTM UTXO (future amount 1.0 + spork-22 fee 0.000256), built with
  `createrawtransaction` per-output `future_*` fields, signed and broadcast.
  Also records `inputs_hash` (CalcTxInputsHash over vin prevouts, wire order).
- `type8_newasset.json` — `createasset` (root asset `RLVECP1B1`, maxMint 1000,
  2 decimals); root assets skip rootId/vchSig.
- `type9_updateasset.json` — `updateasset` (maxMintCount 1000 → 500).
- `type10_mintasset.json` — `mintasset` (mints the asset's configured amount).
- `asset_transfer.json` — `send-asset` 1.5 RTM of the minted asset to a new
  address; the output script is P2AHS with an embedded `"rtm@"` CAssetTransfer
  (asset id = the create-tx's txid, amount in base units = 150000000).

Regtest caveats recorded in the driver: asset mutations are exclusive
(one mint/update tx in the mempool at a time — a block is mined between
type 9 and type 10); InstantSend locks run on the mock clock, which must be
advanced monotonically (`rl_env.mock_bump`), never via the `mocktime` CLI
verb (it re-anchors to the tip block time and can jump backwards, expiring
the quorum's signing session).

The `assets/` sibling folder still holds the P0-05 asset pipeline provenance
examples; the files above are the `tx/` corpus entries for the special types.
