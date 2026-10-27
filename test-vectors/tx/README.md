# tx/

Raw Raptoreum transactions (types 0–6), captured live on the P0-05 regtest
env (5 nodes: 4 smartnodes + faucet, DIP3, LLMQ_5_60 quorum, InstantSend +
ChainLock, SPORK_22_SPECIAL_TX_FEE active). Each JSON carries:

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

## Deferred types

Types 7–10 (`TRANSACTION_FUTURE` = 7, `TRANSACTION_NEW_ASSET` = 8,
`TRANSACTION_UPDATE_ASSET` = 9, `TRANSACTION_MINT_ASSET` = 10) plus asset
transfers are **not** part of the `tx/` corpus: full coverage of these
special types is DEFERRED to P1-B1 / P1-A2 (see card P0-07B). The `assets/`
sibling folder does contain real regtest examples of type 8 and type 10
captured via `create-asset`/`mint-asset` — they live in `assets/` because
that folder owns the asset pipeline provenance, so `tx/` stays the clean
"basic types 0–6" set this card defines. No stub files for deferred types
are present anywhere.
