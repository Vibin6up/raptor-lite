# P1-CHECKLIST — tracked `unimplemented!()` bodies from the P0-06 contract freeze

**Frozen by:** card P0-06 (contract freeze, 2026-10-26).
**Total bodies:** **51** — 34 in `crates/rl-primitives/src/`, 17 in `crates/rl-core/src/api.rs`.

This is the single authorized exception to AGENTS.md rule 2 (no
`unimplemented!()`). P0-06 freezes the §3 type shapes and the PLAN §4.7 API
with stub bodies; each owning card listed below removes its bodies and the
corresponding rows when it lands.

## Gate interaction

- `xtask`'s G0 ignore/todo-drift check (`xtask::checks::ignore_diff`) treats
  new `unimplemented!()` markers as a violation **except** for `--card P0-06`,
  which is the only card allowed to add them.
- After P0-06 merges to `main`, these 51 bodies are part of the `main`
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

## rl-primitives — 34 bodies

### `crates/rl-primitives/src/block.rs` (1)

| Line | Item | Owning card |
|---|---|---|
| 74 | `check_pow` (hash ≤ target) | P2-A3 |

### `crates/rl-primitives/src/special.rs` (4)

| Line | Item | Owning card |
|---|---|---|
| 74 | `parse_coinbase_v2` | P1-A2 |
| 86 | `serialize_coinbase_v2` | P1-A2 |
| 165 | `parse_asset_payload` | P1-B1 |
| 197 | `serialize_asset_payload` | P1-B1 |

### `crates/rl-primitives/src/tx.rs` (17)

| Line | Item | Owning card |
|---|---|---|
| 98 | `RawTx::encode` | P1-B1 |
| 106 | `RawTx::decode` | P1-B1 |
| 114 | `RawTx::txid` | P1-B1 |
| 120 | `RawTx::hash_for_sighash` | P1-B1 |
| 134 | `RawTx::from_bytes` | P1-B1 |
| 148 | `RawTx::to_bytes` | P1-B1 |
| 229 | `future_input_check` | P1-B1 |
| 311 | `asset_output_parse` | P1-B1 |
| 329 | `asset_output_serialize` | P1-B1 |
| 341 | `input_hash` | P1-B1 |
| 365 | `sighash_type0` | P1-B3 |
| 371 | `sighash_type1` | P1-B3 |
| 377 | `sighash_type2` | P1-B3 |
| 383 | `sighash_type3` | P1-B3 |
| 389 | `sighash_legacy` | P1-B3 |
| 396 | `sighash_sha256d` | P1-B3 |
| 403 | `sighash_raptor` | P1-B3 |

### `crates/rl-primitives/src/script.rs` (5)

| Line | Item | Owning card |
|---|---|---|
| 80 | `Op::from_u8` | P1-B2 |
| 87 | `Op::to_u8` | P1-B2 |
| 94 | `Op::is_valid` | P1-B2 |
| 101 | `Script::encode` | P1-B2 |
| 109 | `Script::decode` | P1-B2 |

### `crates/rl-primitives/src/address.rs` (6)

| Line | Item | Owning card |
|---|---|---|
| 96 | `encode_address` | P1-B2 |
| 105 | `decode_address` | P1-B2 |
| 114 | `pubkey_to_address` | P1-B2 |
| 130 | `encode_wif` | P1-B2 |
| 145 | `decode_wif` | P1-B2 |
| 158 | `build_uri` | P1-B2 |

## rl-core — 17 bodies (all in `src/api.rs`)

| Line | Item | Owning card |
|---|---|---|
| 112 | `Core::start` (runtime v0) | P2-B4 |
| 121 | `Core::shutdown` | P2-B4 |
| 132 | `Core::new_wallet` | P2-B4 |
| 141 | `Core::open_wallet` | P2-B4 |
| 150 | `Core::close_wallet` | P2-B4 |
| 159 | `Core::list_wallets` | P2-B4 |
| 217 | `query_balance` | P3-B4 |
| 223 | `query_tx` | P3-B4 |
| 229 | `query_addresses` | P3-B4 |
| 236 | `query_chain_height` | P3-B4 |
| 242 | `snapshot_wallet` | P3-B4 |
| 248 | `subscribe` | P3-B4 |
| 254 | `unsubscribe` | P3-B4 |
| 261 | `get_settings` | P3-B4 |
| 268 | `set_settings` | P3-B4 |
| 315 | `wallet_send` (draft) | P3-B3 |
| 324 | `wallet_sign` | P3-B3 |
| 333 | `wallet_browse` | P3-B3 |

## Summary by card

| Card | Bodies | Module scope |
|---|---|---|
| P1-A2 | 6 | special (4) + CoinbaseV2 encode/decode (2) |
| P1-B1 | 15 | tx core, txid, future, asset payload, inputs hash |
| P1-B2 | 11 | script (5) + address/WIF/URI (6) |
| P1-B3 | 1 | legacy sighash |
| P2-A3 | 1 | `check_pow` (DGW engine) |
| P2-B4 | 6 | `Core` runtime v0: start/shutdown + wallet lifecycle |
| P3-B3 | 3 | draft/confirm spending |
| P3-B4 | 8 | spv↔wallet wiring: queries, snapshot, subscribe, settings |
| **Total** | **51** | |
