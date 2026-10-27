# P1-CHECKLIST — tracked `unimplemented!()` bodies from the P0-06 contract freeze

**Frozen by:** card P0-06 (contract freeze, 2026-10-26).
**Total bodies:** **59** — 42 in `crates/rl-primitives/src/`, 17 in `crates/rl-core/src/api.rs`.

This is the single authorized exception to AGENTS.md rule 2 (no
`unimplemented!()`). P0-06 freezes the §3 type shapes and the PLAN §4.7 API
with stub bodies; each owning card listed below removes its bodies and the
corresponding rows when it lands.

## Gate interaction

- `xtask`'s G0 ignore/todo-drift check (`xtask::checks::ignore_diff`) treats
  new `unimplemented!()` markers as a violation **except** for `--card P0-06`,
  which is the only card allowed to add them.
- After P0-06 merges to `main`, these 59 bodies are part of the `main`
  baseline: no later card needs the exception, and any card that adds a new
  body fails G0.
- Line numbers below are the post-`cargo fmt` positions at the P0-06 commit;
  re-locate by the item name if a contract-change card shifts the file.

## Removal protocol (for every owning card)

1. Implement the listed bodies in your card.
2. Delete your rows from this file in the same commit.
3. Re-run `cargo xtask gate card --crate <your-crate> --card <ID>` — G0 must
   pass with your rows gone.
4. Do not delete rows for other cards' items; do not weaken a body into a
   weaker stub.

## rl-primitives — 42 bodies

### `crates/rl-primitives/src/block.rs` (5)

| Line | Item | Owning card |
|---|---|---|
| 38 | `BlockHeader::hash` (sha256d of the 80-byte serialization) | P1-A1 |
| 46 | `Encodable for BlockHeader::encode` (80 bytes LE) | P1-A1 |
| 52 | `Decodable for BlockHeader::decode` | P1-A1 |
| 68 | `target_from_bits` (compact target ↔ U256, spec 03) | P1-A1 |
| 74 | `check_pow` (hash ≤ target) | P2-A3 |

### `crates/rl-primitives/src/merkle.rs` (4)

| Line | Item | Owning card |
|---|---|---|
| 14 | `merkle_root` (odd-last duplication rule) | P1-A1 |
| 33 | `MerkleProof::verify` (recompute root, byte-for-byte) | P1-A1 |
| 41 | `Encodable for MerkleProof::encode` (leaf + nodes/flags) | P1-A1 |
| 47 | `Decodable for MerkleProof::decode` | P1-A1 |

### `crates/rl-primitives/src/special.rs` (4)

| Line | Item | Owning card |
|---|---|---|
| 31 | `ProTxPayload::parse` (type-specific decode, types 1–4/6) | P1-A2 |
| 39 | `Encodable for ProTxPayload::encode` | P1-A2 |
| 45 | `Decodable for ProTxPayload::decode` | P1-A2 |
| 61 | `QuorumCommitment::hash` (CFinalCommitment digest) | P1-A2 |

### `crates/rl-primitives/src/tx.rs` (17)

| Line | Item | Owning card |
|---|---|---|
| 32 | `Encodable for OutPoint::encode` | P1-B1 |
| 38 | `Decodable for OutPoint::decode` | P1-B1 |
| 56 | `Encodable for TxIn::encode` | P1-B1 |
| 62 | `Decodable for TxIn::decode` | P1-B1 |
| 78 | `Encodable for TxOut::encode` | P1-B1 |
| 84 | `Decodable for TxOut::decode` | P1-B1 |
| 182 | `RawTx::txid` (SHA256d of serialization) | P1-B1 |
| 190 | `Encodable for RawTx::encode` (spec 04 layout incl. vExtraPayload) | P1-B1 |
| 196 | `Decodable for RawTx::decode` | P1-B1 |
| 216 | `Encodable for CoinbaseV2::encode` (CbTx, type 5) | P1-A2 |
| 222 | `Decodable for CoinbaseV2::decode` | P1-A2 |
| 256 | `Encodable for FutureTx::encode` (type 7, CFutureTx) | P1-B1 |
| 262 | `Decodable for FutureTx::decode` | P1-B1 |
| 269 | `inputs_hash` (CalcTxInputsHash over vin prevouts) | P1-B1 |
| 290 | `Encodable for AssetTransfer::encode` (CAssetTransfer, spec 06) | P1-B1 |
| 296 | `Decodable for AssetTransfer::decode` | P1-B1 |
| 313 | `Decodable for AssetMeta::decode` (NewAsset metadata, type 8) | P1-B1 |

### `crates/rl-primitives/src/script.rs` (5)

| Line | Item | Owning card |
|---|---|---|
| 45 | `Script::is_p2pkh` (25-byte shape) | P1-B2 |
| 51 | `Script::is_p2sh` (23-byte shape) | P1-B2 |
| 57 | `Script::is_witness_program` | P1-B2 |
| 64 | `Script::is_asset_script` (exact `IsAssetScript`, spec 06) | P1-B2 |
| 72 | `Script::asset_transfer` (parse trailing CAssetTransfer) | P1-B2 |

### `crates/rl-primitives/src/address.rs` (6)

| Line | Item | Owning card |
|---|---|---|
| 44 | `Address::display` (base58Check / bech32 per `Params`) | P1-B2 |
| 50 | `Address::parse` (prefix validation) | P1-B2 |
| 57 | `wif_encode` (prefix ‖ key ‖ [0x01] ‖ checksum) | P1-B2 |
| 64 | `wif_parse` (prefix + checksum validation) | P1-B2 |
| 84 | `PaymentUri::render` (`raptoreum:` BIP-21-style) | P1-B2 |
| 89 | `PaymentUri::parse` | P1-B2 |

### `crates/rl-primitives/src/sighash.rs` (1)

| Line | Item | Owning card |
|---|---|---|
| 67 | `legacy_sighash` (v3 folds `vExtraPayload` in) | P1-B3 |

## rl-core — 17 bodies

### `crates/rl-core/src/api.rs` (17)

| Line | Item | Owning card |
|---|---|---|
| 482 | `Core::start` | P2-B4 |
| 487 | `Core::shutdown` | P2-B4 |
| 492 | `Core::subscribe` (broadcast receiver) | P3-B4 |
| 497 | `Core::snapshot` (cached balances/sync/tip/peers) | P3-B4 |
| 504 | `Core::create_wallet` | P2-B4 |
| 509 | `Core::restore_wallet` | P2-B4 |
| 514 | `Core::unlock` | P2-B4 |
| 519 | `Core::lock` | P2-B4 |
| 526 | `Core::history` | P3-B4 |
| 531 | `Core::tx_detail` | P3-B4 |
| 536 | `Core::assets` | P3-B4 |
| 541 | `Core::futures` | P3-B4 |
| 546 | `Core::receive_address` | P3-B4 |
| 553 | `Core::draft_send` | P3-B3 |
| 558 | `Core::draft_asset_send` | P3-B3 |
| 567 | `Core::confirm` (sign + broadcast) | P3-B3 |
| 574 | `Core::set_settings` | P3-B4 |

## Summary by owning card

| Card | Bodies | Module scope |
|---|---|---|
| P1-A1 | 8 | block (4) + merkle (4) |
| P1-A2 | 6 | special (4) + CoinbaseV2 encode/decode (2) |
| P1-B1 | 15 | tx core, txid, future, asset payload, inputs hash |
| P1-B2 | 11 | script (5) + address/WIF/URI (6) |
| P1-B3 | 1 | legacy sighash |
| P2-A3 | 1 | `check_pow` (DGW engine) |
| P2-B4 | 6 | `Core` runtime v0: start/shutdown + wallet lifecycle |
| P3-B3 | 3 | draft/confirm spending |
| P3-B4 | 8 | spv↔wallet wiring: queries, snapshot, subscribe, settings |
| **Total** | **59** | |
