# P1-CHECKLIST — tracked `unimplemented!()` bodies from the P0-06 contract freeze

**Frozen by:** card P0-06 (contract freeze, 2026-10-26).
**Total bodies:** **0** — every row landed with its owning card.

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

## rl-core — 0 bodies

## Summary by owning card

| Card | Bodies | Module scope |
|---|---|---|
| **Total** | **0** | |