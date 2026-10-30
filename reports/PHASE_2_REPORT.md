# Phase 2 report — 2026-10-30
Commits: `8cfb519f` (P2-I integration tip — all ten P2 build branches + p2-gate-f in main) · `b62ed26d` (`swarm/p2-a2-merkle` A2 checkpoint-Merkle fix merged into main by this card after the P2-A2-F-R2 CLEAN verdict) · Tag: `phase-2` (re-pointed at this report commit, P1-G precedent) · Gate profile: P2 (`--phase 2`)

## Result: GREEN

`cargo xtask gate phase --phase 2` → **exit 0** in a single run (no gate-level defects surfaced;
the A2-F2 merge landed before the gate started, so G1 ran on the final tree). Full log:
`/home/superinodez/.hermes/profiles/worker-gpu1/cache/scratch/p2g_g2.log`.
Profile P2 = G1 workspace gate + fuzz-smoke + mainnet-ro + bench `--check` (PLAN §9.5).
Fail closed: no suite skipped; nightly cargo-fuzz was present, so all four fuzz targets ran —
no documented skip was needed. Regtest was torn down before the run (clean slate, 0 stray nodes);
the p0-04 mainnet node (pid 920) stayed up for the checkpoints cross-check.

| Suite | Result | Notes |
|---|---|---|
| fmt / clippy -D / doc -D | PASS | `cargo fmt --check`; clippy `--workspace --all-targets -- -D warnings`; `RUSTDOCFLAGS=-D warnings` |
| unit + property tests | 521 passed | 0 failed, 0 ignored across 63 binaries incl. doc-tests (A2-F2 added 2 vs P1's 519) |
| vectors (LOCK verified) | 78/78 PASS | `cargo xtask vectors check` — corpus grew 69 → 78 (P2 wave: dgw/pow-policy/sync/store/keys/import vectors) |
| regtest E2E | PASS | fresh env `run-1793375286`, UP in 27.0 s: CL block `2e189ac8…` @170, quorum `f257256e…`, IS-locked tx `110d2401…` (instantlock=True); e2e fresh tx `11f950a6…` IS-locked in 0.5 s; env left running (gate design) |
| cargo deny / deps-check / unsafe-check | PASS | deny clean; 13 members vs 30 allowlist entries; unsafe confined to `rl-ghostrider/src/ffi.rs` |
| fuzz-smoke (60 s × 4) | PASS | `header`, `pmt` (rl-primitives), `p2p_frame` (rl-p2p), `dumpwallet` (rl-wallet — new P2 target): 60 s each, no crash (p2p_frame final cov 2883 / ft 6276; dumpwallet cov 220 / ft 448) |
| mainnet-ro (p2p / sync / checkpoints) | PASS | see sections below — all three sections PASS |
| bench `--check` (§2.3 budgets) | PASS | 7/7 budgets met — see *Measured budgets* |

## mainnet-ro sections (live mainnet, port 10226 only)

| Section | Result | Numbers |
|---|---|---|
| p2p | PASS | 19/19 seed handshakes within 30 000 ms per-peer deadline, run 425 ms, 16/16 /16 groups |
| sync | PASS | synced=true, tip **1,462,126**, **8 534 ms < 15 000 ms budget** (§2.3 cold-start target met — A4-F's ≤4-thread tip-window PoW gate holds on a cold dir), 173 366 bytes, 19 tip peers on 17/16 groups |
| checkpoints | PASS | 152/152 rows match local Core `getblockhash` (node tip 1 462 126, cookie-auth RPC 127.0.0.1:18776), 0 mismatches |

## Measured budgets (bench `--check`, P2-BENCH)

| Budget | Measured | Limit | Margin |
|---|---|---|---|
| cold_start_ms | 2 ms | 1 000 ms | 500× |
| first_address_ms | 263 ms | 2 000 ms | 7.6× |
| peak_rss_create_bytes | 72 876 032 (~69.5 MiB) | 150 000 000 | 47% |
| peak_rss_restore_bytes | 73 662 464 (~70.3 MiB) | 150 000 000 | 51% |
| peak_rss_address_bytes | 6 553 600 (~6.3 MiB) | 150 000 000 | 96% |
| peak_rss_xpub_bytes | 5 505 024 (~5.2 MiB) | 150 000 000 | 96% |
| data_dir_bytes | 102 400 (~100 KiB) | 60 000 000 | 99.8% |

## Checkpoint provenance summary

`crates/rl-spv/checkpoints_mainnet.json` (committed by P2-A5-2 `09959b8b`): **152 checkpoint rows**
(height 0 `b79e5df0…` genesis → height 1 460 000 `7c85dafa…`, each with hash / nBits / time /
chainwork / merkleRoot) + **60 pre-header raw headers** for cold-start DGW + provenance metadata
(sources: mainnet P2P peer `24.21.130.241:10226` and ElectrumX `x1/x2.raptoreum.com:50001`).
Cross-checks that held at this gate: all 152 row hashes equal the local Core node's `getblockhash`
(mainnet-ro checkpoints section), and the A2-F2 re-review (verdict CLEAN on `f164c7a9`, t_56eaf58a)
independently verified the prefix-root construction — one shared `checkpoint_prefix_root`
(raw-digest leaves, plain sha256d, single final reversal) matching independent Python hashlib
outputs for n=2/3/4 (the reviewer's live ElectrumX counterexamples) and n=2101, with the
M_5145/M_1352257 anchors byte-equal to the committed table and the live servers. That fix
(P2-A2-F `09a10f2e` + P2-A2-F2 `f164c7a9`) was merged into main as `b62ed26d` immediately before
this gate run — the hard precondition Claude's cmt (10:50) required for tagging `phase-2`.

## Merged cards (P2 wave)

All merged by P2-I (`t_1759ecf4`) into main, plus the A2 fix merged by this card after its
re-review went CLEAN:

| Card(s) | Branch → tip | Review |
|---|---|---|
| P2-A2 (store: headers.dat + chain.sqlite + HeaderChain) | `swarm/p2-a2-store` → `1bb2ee2b` | merged via P2-I (post-review) |
| P2-A1-1/A1-2 (rl-p2p transport + PeerManager) | `swarm/p2-a1-transport` → `5f81baeb` | merged via P2-I (post-review) |
| P2-A3 (DGW + `check_pow`) | `swarm/p2-a3-dgw` → `43f36f12` | merged via P2-I (post-review) |
| P2-A4 (PoW policy engine) | `swarm/p2-a4-pow-policy` → `080d6fd4` | A5-R CLEAN (cmt 314, lane-wide) |
| P2-A5-1/A5-2/A5-3 (sync driver + checkpoints + mainnet-ro suite) | `swarm/p2-a5-sync` → `0a1443c0` → merge `3d5e84de` | A5-R CLEAN (cmt 314); acceptance re-run green on final binary (7 921 ms < 15 s) |
| P2-B1 (wallet database + vault) | `swarm/p2-b1-store` → `4bbba7b0` | merged via P2-I (post-review) |
| P2-B2 (keychain BIP39/32/44 + watch-only + imported) | `swarm/p2-b2-keys` → `871e48db` | merged via P2-I (post-review) |
| P2-B3 (importers: dumpwallet / WIF / birthday) | `swarm/p2-b3-import` → `e73609e7` | merged via P2-I (post-review) |
| P2-B4-1/B4-2 (rl-core runtime v0 + rl-cli) | `swarm/p2-b4-core-v0` → `3d28515a` | merged via P2-I (post-review) |
| P2-BENCH (xtask `bench --check`) | `swarm/p2-bench` → `13d495a0` | merged via P2-I (post-review) |
| P2-gate-f (gate hardening fixes) | `swarm/p2-gate-f` → `aaa8aa43` | merged via P2-I (post-review) |
| P2-A2-F + P2-A2-F2 (A2 checkpoint Merkle-root fix) | `swarm/p2-a2-merkle` → `f164c7a9` → merge `b62ed26d` (this card) | A2-F-R CHANGES REQUESTED (cmts 311–313) → fix round 2 → **A2-F-R2 CLEAN** on `f164c7a9` (t_56eaf58a) |

Integration-level G1 fixes from P2-I: `fccda272` (13 broken intra-doc links, doc-only) +
`8cfb519f` (rl-spv path-dep versions + hex_lit MITNFA deny allowlist; no deps added, no lock change).
No new dependencies were added anywhere in the phase: `deps-allowlist.toml` unchanged (13 vs 30).

## Open issues / residuals

- **GitHub push remains a human step**: `main` + tag `phase-2` pushed to the LOCAL origin
  (`/home/superinodez/git/raptor-lite.git`) only. Michael runs `git push github main phase-2`.
- **Fuzz sub-workspace lock churn**: nightly `cargo fuzz build` re-resolves
  `crates/rl-p2p/fuzz/Cargo.lock` (a 220-line diff — extra pins such as `bytes`/`either` appear
  when the nightly resolver runs). Reverted in this run to keep the commit scoped to the two owned
  files; it reproduces on every fuzz-target build. Candidate tooling card: commit the resolved
  lock or pin the fuzz workspace resolver.
- **Fuzz sub-workspace lint**: `crates/*/fuzz` remain outside the main gate's clippy scope
  (P1 residual, unchanged this phase).
- **Stale-regtest-env pitfall**: `cmd_e2e` reuses a live `_serve` runner without `cmd_up`'s
  stale-env teardown (P1 residual). Worked around here with `regtest down` before the run, per
  the card. The gate's own E2E then left its fresh env running (runner pid 1025669,
  `run-1793375286`) — same as P1.
- **p0-04 mainnet node left running** (pid 920, tip 1 462 126 and advancing) — reuse target for
  later capture/checkpoint work, untouched by this gate.
- **Mainnet spend**: not in the phase-2 profile; the `mainnet-spend` suite (port-10226,
  `RL_ALLOW_MAINNET_SPEND` required — phase-gate-only per AGENTS rule 9) is gated behind
  phase-4+ wiring in `xtask/src/gate.rs`.

## Next phase pointer

`cargo xtask gate phase --phase 3` re-runs this same three-suite profile (fuzz-smoke + mainnet-ro
+ bench) — run it when the next wave lands. The `gate.rs` catch-all arm adds `mainnet-spend` +
`upstream-watch` for phase 4+. Until then: mainnet spend work stays out until its card exists.

## Screenshots (P5+)

(none)

## What to try yourself (optional)

    cargo xtask help
