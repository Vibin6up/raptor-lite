# PROGRESS — raptor-lite Phase 0

Last updated: 2026-10-25 (session: P0-01 completion + handoff)

## Status

**P0-01 (workspace bootstrap) is DONE and merged to `main` (merge `8e4ae5e`).**
`cargo xtask gate workspace` (G1) passes end-to-end: fmt, clippy `-D warnings`,
tests, doc `-D warnings`, cargo deny, deps-check (13 members / 29 allowlist
entries), unsafe-check (FFI confined to `rl-ghostrider/src/ffi.rs`), vectors.
Regtest E2E intentionally SKIPped until P0-05 wires `tools/regtest/rl_env.py`.

## What landed (P0-01, commit `4a18021`)

- 13-crate workspace: `rl-core`, `rl-primitives`, `rl-gui` (slint), `rl-spv`,
  `rl-p2p`, `rl-ghostrider` (FFI), `rl-wallet`, `rl-store`, `rl-services`,
  `rl-electrum`, `rl-bls`, `rl-cli` + `xtask`.
- `xtask`: `gate` (G0 card / G1 workspace / G2 phase), `deps-check`,
  `unsafe-check`, `owned-check`, `vectors lock|check`, `regtest` (skeleton),
  dispatch bins.
- `docs/spec/` 15-chapter spec + `ERRATA.md`; `docs/adr/`; `.cards/` ownership;
  `test-vectors/LOCK.sha256`; `deny.toml`; `deps-allowlist.toml`;
  `rust-toolchain.toml`; `clippy.toml`; MIT `LICENSE`.

## Decisions & fixes (this session)

1. **sha256 (hand-rolled, self-contained per PLAN)** — one-char bug: the Ch
   function used the 8th register (`hh` = h7) instead of `g` (h6):
   FIPS 180-4 `Ch(e,f,g) = (e∧f) ⊕ (¬e∧g)`. Verified against Python `hashlib`
   on all vectors ("" → e3b0c442…, "abc", "a"×1000). K-table and H0 were
   verified genuine via exact integer arithmetic (icbrt / isqrt); padding and
   the 64-round loop were already correct.
2. **glob test `question_mark`** — test vector was impossible (`ADR-00??.md`
   is a 10-char segment vs a 17-char path). Impl correct; test rewritten to
   `ADR-????-????????.md` (exercises `?` positively and negatively).
3. **toml test `sections_and_values`** — asserted `num` at document top level;
   it lives under `[workspace.dependencies]`. Impl correct; assertion fixed to
   read the deps table.
4. **rustdoc** — usage block in `xtask/src/main.rs` had bare angle brackets
   (`<c>`, `<ID>`, …) → `invalid_html_tags` under `-D warnings`. Backticked.
5. **deny.toml** (cargo-deny 0.20.2) — rewritten:
   - `[graph]`: `all-licenses`/`target` are not valid keys → `targets =
     [{ triple = "x86_64-unknown-linux-gnu" }]` (Phase 0 = workstation only).
   - `[licenses].allow`: added `BSD-2-Clause`, `BSD-3-Clause`, `Unicode-3.0`
     (ICU4X stack), `Unlicense` (ksni); dropped unmatched `OpenSSL` /
     `Unicode-DFS-2016`.
   - Slint stack (1.18.x) declares
     `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`
     — non-SPDX terms can't go in `allow`; added per-crate
     `[[licenses.exceptions]]` (crate + allow list) for the 11 Slint crates
     present in the graph (3 not in graph: linuxkms/testing/skia backends).
   - `[advisories]`: `unmaintained = "workspace"` (ttf-parser, zbus_names,
     zvariant* are transitive winit/accesskit deps; upstream-watch P2 tracks),
     `yanked = "warn"`. Vulnerabilities remain deny-by-default.

## Conventions (for swarm workers)

- Worktrees: `/home/superinodez/src/raptor-lite/.worktrees/<card-slug>`;
  branch `swarm/<card-slug>`.
- **Origin is the local bare repo `/home/superinodez/git/raptor-lite.git`.
  NEVER push to GitHub.**
- G1 command: `cargo xtask gate workspace`. Warm sccache → ~minutes.
- xtask helpers are self-contained (no external crypto/parsing crates);
  validate against truly independent oracles (hashlib, openssl CLI), never a
  second implementation from the same mental model.

## Resume step (next session)

1. Verify: `git log -2 --oneline` on `main` shows `8e4ae5e` merge + this file;
   `cargo xtask gate workspace` green (spot check).
2. Unblock the 15 parked cards (IDs in
   `~/.hermes/cache/scratch/p0_ids.txt`, excluding `P0-01=t_0d2bcbe4`):
   `hermes kanban unblock t_9720a9b7 t_bf36ef16 t_2ac24def t_5b5c30cc
   t_b2bdff12 t_24260ecd t_3f348580 t_da946aaa t_486db781 t_4ee6e4f5
   t_88ccf901 t_67df8a9b t_cfb7737e t_cb59d804 t_58d994e7`
   — note `P0-01-R=t_9720a9b7` (review of the bootstrap) will run as part of
   this; `P0-I` (integrate) and `P0-G` (phase gate → tag phase-0) fan in last.
3. Wave order is priority-ordered by the dispatcher: P0-02 (92) → P0-03 (91) →
   P0-04 (82) → P0-06 (81) → P0-05 (72) → P0-07 (62), with `-R` reviews
   (55…49) interleaved per build, then integrate (20) → gate (10).
