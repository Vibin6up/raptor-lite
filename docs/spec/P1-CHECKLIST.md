# P1-CHECKLIST — tracked `unimplemented!()` bodies from the P0-06 contract freeze

**Frozen by:** card P0-06 (contract freeze, 2026-10-26).
**Total bodies:** **18** — 1 in `crates/rl-primitives/src/`, 17 in `crates/rl-core/src/api.rs`.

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

## rl-primitives — 1 bodies

### `crates/rl-primitives/src/block.rs` (1)

| 74 | `check_pow` (hash ≤ target) | P2-A3 |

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

| P2-A3 | 1 | `check_pow` (DGW engine) |
| P2-B4 | 6 | `Core` runtime v0: start/shutdown + wallet lifecycle |
| P3-B3 | 3 | draft/confirm spending |
| P3-B4 | 8 | spv↔wallet wiring: queries, snapshot, subscribe, settings |
| **Total** | **18** | |