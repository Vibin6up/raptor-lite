# Phase 0 report — 2026-10-27
Commit: `30102ceb` (all Phase 0 work merged to main by P0-I) · Tag: `phase-0` (points at this report commit) · Gate profile: P0

## Result: GREEN

`cargo xtask gate phase --phase 0` → **exit 0** (2026-10-27 08:21 EDT; full log `/tmp/p0g_g2.log`).
Profile P0 = G1 workspace gate + ADR-0001/0002/0003 present (PLAN §11). Fail closed: no suite was
skipped — every in-scope step ran and passed.

| Suite | Result | Duration | Notes |
|---|---|---|---|
| fmt / clippy -D / doc -D | PASS | warm cache | `cargo fmt --check`; clippy `--workspace --all-targets -- -D warnings`; `RUSTDOCFLAGS=-D warnings` |
| unit + property tests | 103/103 passed | slowest bin 63.4 s | 34 test binaries, 0 failed, 0 ignored — incl. xtask gate_enforcement 6/6, rl-bls 22/22, contract lib 45/45 |
| vectors (LOCK verified) | 54/54 PASS | seconds | `cargo xtask vectors check` — all 54 corpus files byte-match the LOCK |
| regtest E2E | PASS | env UP 28.0 s | 5-node env: CL block `a6844b29…`@170, quorum `a57bd344a6eb…`@150, IS-locked tx `f998167f…` (instantlock=True); fresh tx IS-locked in **0.5 s**; `down` clean, 0 strays |
| cargo deny / deps-check / unsafe-check | PASS | — | deny clean; 13 members vs 29 allowlist entries; FFI confined to `rl-ghostrider/src/ffi.rs` |
| ADR-0001 (layering + contract freeze) | PASS | — | `docs/adr/ADR-0001.md` present, non-empty |
| ADR-0002 (PoW constants) | PASS | — | `docs/adr/ADR-0002.md` present, non-empty |
| ADR-0003 (BLS backend) | PASS | — | `docs/adr/ADR-0003.md` present, non-empty |
| mainnet-ro / mainnet-spend / bench / fuzz-smoke / upstream-watch | n/a | — | not in the P0 profile; join the gate from the phase 1/2 profiles (fail-closed wiring already in `xtask/src/gate.rs`) |

## Merged cards (via P0-I `t_cb59d804`, dependency order)

| Card | Title | Branch tip → merge commit | Review rounds |
|---|---|---|---|
| P0-01 | Workspace bootstrap | `619d562f` → `12da9376` | R (F1–F6 changes-requested) → fix `t_b87eab14` → R2 clean; residual adversarial bypasses deferred to parked P1-prep card `t_eb79b420`; human approved branch as scoped (Option A) |
| P0-02 | rl-ghostrider | `8c8b0d7b` → `8f21e7a3` | R CLEAN (1 round) — 81 vendored files byte-identical to Core@458a069; pow_hash re-proven vs a fresh reference build on all 2,202 vectors (0 mismatches); windows-gnu PE32+ link verified; ADR-0002 constants reproduced (31.8/357.4 H/s vs 29.7/341.2) |
| P0-03 | build-raptoreumd.sh | `0e0c3cd4` → `9052b2a1` | R CLEAN (1 round) — 458a069 pinned (checkout --detach + HEAD guard), idempotent (2 runs 0.29 s, sha/mtime unchanged), `--without-gui` load-bearing |
| P0-04 | BLS verify + chainlock selection | `260aad7f` → `fb63937a` | R (F1 blocking consensus bug + F2) → fix `t_1054faf8` → R2 CLEAN (22/22, G0 PASS; mined heights spot-checked byte-exact on the live node) |
| P0-05 | regtest env + xtask regtest | `d8a2e162` → `541c9f6b` | R (F1–F4 — acceptance claim voided) → fix `t_bbaf5add` (`cceb9c42`) → R2 CLEAN (4/4; clean-room down→up 28 s; rebased onto main) |
| P0-06 | Contract freeze (rl-primitives, ADR-0001) | `e8de8fda` → `6a14be71` | R (F1–F3, 9 params corrected) → fix `t_2fb1109e` (`ec57107d`) → R2 (F1–F3 confirmed; new blocking F4: `Chain::name()` mainnet must be "main") → fix `t_6f495ab0` (`515b6270`) → R3 FINAL CLEAN (tip `e8de8fda`; spec01 10/10; lib 45/45; ~25 frozen values spot-checked vs Core@458a069) |
| P0-07 | Vector corpus v1 (split A/B/C) | `02947666` → `d2bbf623` | R (data corpus verified CLEAN — dgw 200/200, SML root re-derived, watch 200/200/199; F1–F3 README/provenance findings) → fix `t_52830a49` → R2 APPROVED (54/54 vectors + README consistency oracle exit 0; diff exactly 5 files; corpus data byte-identical; adversarial 4/4) |

Integration (P0-I): 7 branches merged in dependency order (01→02→03→04→06→05→07); conflicts resolved
toward declared ownership (xtask `checks.rs` union, Cargo.lock superset, PROGRESS.md→main); two
integration-only fixes — `b248d001` (rustdoc -D: private `ffi` intra-doc links, `byte\[25\]` escaping)
and `299b6b42` (cargo-deny: CC0-1.0 + BSL-1.0 allowed via dash-pkc chain; rl-core path-dep version pin) —
neither a lane regression. G1 green end-to-end before P0-G re-ran it.

## De-risk outcomes (the three Phase 0 bets)

1. **GhostRider cost + constants (P0-02 + ADR-0002).** Measured **29.7 H/s** single-thread /
   **341.2 H/s on 8 threads (42.7 per thread)** on the Threadripper 1950X (review reproduced
   31.8/357.4 H/s independently). Constants frozen: `TIP_WINDOW = 720` (full-window verify ≈ 5–8 s
   on 4 threads — mandatory, synchronous with "synced") and `SAMPLE = 1/32` (full-history restore
   ≈ 45 k headers ≈ 132 s of 8-thread hash time in background — invisible next to network time).
   All 81 vendored sources byte-identical to Core develop@458a069; `pow_hash` proven correct against
   2,200+ real mainnet headers; cross-compiles for `x86_64-pc-windows-gnu`. Byte order pinned: stored
   (LE) for comparison vs `nBits`, reversed for display (Core RPC convention).
2. **BLS + quorum selection on REAL mainnet data (P0-04 + ADR-0003).** Pinned `dash-pkc = "=0.2.0-beta"`
   (`BlsScChia` — plain `e(sig,G1) == e(H(msg),pk)` pairing check matching Core's legacy verify; pure
   Rust, `rl-bls` keeps `#![forbid(unsafe_code)]`; no FFI to dashbls). Verified a **live mainnet
   ChainLock h1,122,354** (LLMQ_400_60, size 400, pool 4 — captured raw P2P from the local full-sync
   node), including the full spec §3.9 selection path (`mined_height <= sign_height − 8`,
   newest-mined-first, per Core `CSigningManager::SelectQuorumForSigning` @458a069); three 1-bit tamper
   variants all fail; 22/22 tests. Review round 1 caught a real consensus bug (pool filter used base
   height instead of commitment *mined* height) — fixed and re-verified before merge.
3. **Regtest CL + IS timings (P0-05 + P0-07B).** 5-node regtest env comes **UP in 28.0 s**; ChainLock
   lands @170 (quorum @150); a fresh tx IS-locks in **0.5 s**; `xtask regtest down` exits clean with 0
   strays. The 54-file vector corpus (regtest tx types 0–6 + 11 isdlock captures + 3 assets +
   mnlistdiff full/incremental with recomputed SML roots; mainnet watch 3×~200 coinbase-payment txs;
   clsig; dgw 200/200) is locked and self-consistent (README consistency oracle green).

## Open issues / blocked cards

- **Parked P1-prep `t_eb79b420`** — residual adversarial bypasses found during P0-01 R2
  (gate-enforcement probes R2a/R2b/R3+R4). Deliberately deferred past Phase 0 (human-approved, Option A);
  must clear before Phase 1 build cards lean on gate enforcement.
- **P0-06 R3 non-blocking notes N1–N4** — bech32 HRP ungrounded (needs an ADR before P1-B2);
  `rpc_version()` dead code; Ports doc rationale; ERRATA card-labelling.
- **p0-04-node (pid 579805) intentionally left running** (lane reuse, documented in PROGRESS) — mainnet
  full-sync node (P2P 18775 / RPC 18776), tip ~1.46 M and advancing; the reuse target for Phase 1
  capture work.
- Phase 0 profile does not cover mainnet-ro / mainnet-spend / bench / fuzz-smoke / upstream-watch;
  they join the gate from the phase 1/2 profiles (fail-closed wiring already in `xtask/src/gate.rs`).

## Screenshots (P5+)

(none)

## What to try yourself (optional)

    cargo xtask help
    cargo xtask vectors check
    cargo xtask regtest up    # then: cargo xtask regtest down
