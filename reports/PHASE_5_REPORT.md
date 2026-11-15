# Phase 5 Report — GUI (Slint)

_Gated on **main `e31e2cb2`** — `cargo xtask gate phase --phase 5`, exit 0._

## Result: GREEN

| Step | Result |
|---|---|
| G1 | PASS (fmt/clippy/doc/deny/deps/unsafe/vectors + all live suites; 0 real E2E-SKIP lines) |
| fuzz-smoke | PASS (4×60 s) |
| mainnet-ro | PASS (all sections; tip 1,473,166) |
| mainnet-spend | PASS (1511 s / 5400 s budget) |
| bench | PASS (data-dir 94,208 bytes, limit 60 MB) |
| upstream-watch | PASS (0 watched files changed since 458a069) |
| ui-shots | PASS (26 screens written under target/ui-shots/, manifest.json) |

Single run on main `e31e2cb2` (the P5-FX-CATCHUP-R merge — last of the pre-gate
fixes), started 00:51 EST with the approved DONE-mode spend exports
(`RL_SPEND_FUTURE_DONE`/`RL_SPEND_FUTURE_DONE_LOCK`; the gate itself sets
`RL_ALLOW_MAINNET_SPEND` and `RL_SPEND_CLI`, both confirmed unset in the
shell), exit 0 at 04:10 EST (~3 h 19 min). Pre-gate step (0) verified: main
== origin/main, clean tree, origin/main contains `swarm/p5-fx-scan`,
`swarm/p5-fx-bench` and `swarm/p5-fx-catchup`, and
`cargo test -p rl-wallet --test secret_scan` green (7/7, 0 hits). Gate log:
`~/.hermes/profiles/worker-gpu1/cache/scratch/p5-g-gate-2.log` (run 1's log
`p5-g-gate-1.log` preserved). Gate history: run 1 red at mainnet-spend (the
wallet's SML startup looped on a duplicate-entry — fixed by P5-G-F1 — and its
20 s polls could not finish the catch-up — mitigated by P5-FX-CATCHUP);
run 2 spend-only PASS (3140 s); run 3 red at G1's secret scan (031b's
unallowlisted 24-word fixture — fixed by P5-FX-SCAN); run 4 (this run)
green.

## G1 (workspace, 13 members)

fmt, clippy `-D warnings`, doc `-D warnings`, cargo deny, deps-check (13
members vs 34 allowlist entries), unsafe-check (FFI confined to
rl-ghostrider/src/ffi.rs), ignore/todo drift and the 237-file vector LOCK all
ok. `cargo test --workspace`: 195 test binaries ok, 0 failed, and zero real
`E2E-SKIP:` lines — the four occurrences in the log are the P5-I-F1
`[xtask child]` fixture re-echoes, which the scanner (line-start match)
correctly ignores. All live suites ran on the gate's own fresh harness
(e2e-regtest scenarios, e2e-assets, e2e-futures, follow_regtest growth 60/60,
restore, filteradd, asset_live, scan hardening + acceptance, the ui
bootstrap/onboarding/send/lock live tests) and the harness was torn down by
the gate at the end. Release build ok.

## fuzz-smoke

4 targets × 60 s, no crash: `header` and `pmt` (rl-primitives), `p2p_frame`
(rl-p2p), `dumpwallet` (rl-wallet).

## mainnet-ro (tip 1,473,166; read-only against the operator's mainnet node)

- **p2p**: 17/17 handshakes (426 ms, 16/16 groups).
- **sync**: 11,765 ms — inside the 15 s target of PLAN §2.3 (recorded, not
  enforced, until the end of v1 — Michael's 11-14 call).
- **checkpoints**: 152/152, 0 mismatches.
- **sml**: 56 quorums, 19,198 ms @ 1,473,158.
- **chainlock**: best CL (height 1,122,354) verified, not live (steady state).
- **is**: spork 2 active, 0 isdlocks (steady state, not live).
- **watch**: full history 1,473,166 blocks, 1,487,112 ms (~24.8 min) — over
  the 10-min recorded target of PLAN §2.3 (enforced only under `--nightly`);
  Electrum match x1.raptoreum.com:50001. Birthday restore from 1,464,000,
  100 addresses: 6,557 ms < 60 s budget.
- **bloom**: 4 peers, fp_txs 106,126 (record).
- **fast_restore**: xpub 26,033 ms < 30 s budget, 43 txs, 449,986,300 sats.
- **p2p_restore**: restore 262 ms / sync 148,203 ms (~2.5 min); 42 txs vs ref
  43 (hidden 1, uncovered_below null, no clamp).
- **asset_resolve**: RAPTOR_LITE verified (decimals 8, asset height 1,464,619)
  from the Electrum rung. Note: in this run the fresh-wallet `rl-cli sync`
  hit its 1800 s hang guard (sync_exit 124, synced false, tip unknown) while
  P5-G-PF3 on the same code synced (exit 0, tip 1,473,110); the section
  passed because resolve is the oracle (open issue 8 below).

## mainnet-spend (DONE mode — fees only; 1 RTM faucet receipt + 0.5 RTM send)

PASS in **1511 s** (budget 5400 s).
- **receive** `edabc768…`: 1 RTM; 2 confs at **323 s**. The new 600 s
  catch-up sync (P5-FX-CATCHUP) runs before the first faucet send, so the
  wallet scans up to the tip before waiting — run 1's 90-minute "never
  visible" timeout is gone.
- **send** `01454407…`: 0.5 RTM, fee 452 sats; 2 confs at **533 s**; node
  confirms receipt (50,000,000 sats).
- **future**: SKIP — done verified (lock `8d176167…` spent by `92b967f9…`,
  10,749,995,310 sats to the node); topup 0, special fee 0, no fresh lock —
  the kill rule never triggered.
- **assets**: RAPTOR_LITE `5b53dae7…` 0.12345678 units (recv `031463a0…` /
  self-xfer `e249a136…`, fee 910); INODEZ `e50495b6…` 1 unit (recv
  `2c0e30c3…` / self-xfer `b8fe8729…`, fee 910; 2 confs at 1511 s). No RTM
  moved.
- **backup**: `rl-test-20261115-040631.sqlite` (mode 600).

## bench

- `gui_cold_start_ms` 116 (limit 1000) pass.
- `gui_rss_bytes` 32,043,008 ≈ 30.6 MiB (limit 150 MiB) pass.
- `gui_max_frame_ms` 4 (limit 16) pass.
- `gui_restore_peak_rss_bytes` 32,931,840 ≈ 31.4 MiB (informational).
- `data_dir_bytes` 94,208 (limit 60 MB) pass — now measures create + 20
  addresses (the 20-unused-address brake; open issue 7).

## upstream-watch

`upstream-watch: PASS — develop @ 6ad61b50191f vs pinned 458a069: no watched
file changed (1 commit(s) since)`.

## ui-shots

26 screens rendered headless (light + dark, 1024×700 and 480×360 — 104 PNGs)
and copied to `reports/p5-shots/`, plus `target/ui-shots/manifest.json`.

## Merged cards

All phase-5 work merged into main since the phase-4 tag (163 non-merge
commits; full list: `git log --no-merges phase-4..main`):

- **GUI build (PLAN §7)**: app threading and the driver seam (P5-A0-1/-2/-3,
  A0-F1/-F2/-F3); rl-core methods for the GUI and the closed lane
  (P5-C1-1/-2); router, toasts, lock screen + auto-lock (P5-A1-1/-2);
  onboarding create / restore / import / services (P5-A2-1/-2/-3/-E,
  A2-2-F1); Home, Activity, Tx detail, Futures (P5-B1-1..-4, B1-F1/-F2/-F3);
  send form, review sheet, future send (P5-A3-1/-2/-E, A3-2-F1/-F2,
  A3-F1/-F2); assets + IPFS preview (P5-A4-1/-2/-1b, A4-F1/-F2); receive +
  address book (P5-B2-1/-2/-1b, B2-F1/-F2/-F3); settings network/security/
  about (P5-B3-1/-2/-1b, B3-F1/-F2); component kits 1+2 (P5-B0-1..-5,
  B0-1-F1, B0-F1); Slint cookbook parts 1+2 (P5-B0-2/-3); visual consistency
  pass (P5-V, V-F1..-F6); suites: G1 live-e2e enforcement (P5-T1/-T1-F1),
  ui-shots xtask (P5-T2), the phase-5 gate profile with GUI budgets +
  screenshots in this report (P5-T3), pre-flight (P5-PF, P5-PF-F1);
  integration (P5-I, P5-I-F1); review cleanups (P5-X1/-X2).
- **Fable P5 review fix pass** (31 findings; every build + review merged
  CLEAN): P5-FX-001..-031c — navigation (002a), cancel/pause scan
  (004a/b/c), restart + SOCKS5 (005), gui.toml save (006), auto-lock +
  toast queue + secret wipe (007/014/021), send lane (008/009/010), shell +
  bootstrap (001/003/012/030a/030b), chips (029), activity/history paging
  (020a-d), wallet-name validator (015), restore (016a..i), receive +
  growth brake (019a/-F1), labels (018), asset meta + verify (024a/b),
  address-book polish (025), G1-scan (027/-F1), spend-wait (028a/-F1), style
  (031b/-c), flake + flickable fixes (T5/T6), coalescer (017a/b/c), and the
  remaining lanes.
- **Gate fixes for this gate's red runs**: P5-G-F1 (SML apply — Core encodes
  an MN update as a re-add; replace-on-re-add; run 1's blocker), P5-FX-SCAN
  (031b's W24 seed-grid fixture → the allowlisted BIP39 vector; run 3's
  blocker), P5-FX-BENCH (data-dir bench fits the 20-address brake),
  P5-FX-CATCHUP (one 600 s catch-up sync before the 20 s polls).

## Open issues / blocked cards

Nothing blocks the tag (phase gate green). P6 backlog:

1. P2P restore limits (PLAN §2.3: birthday < 60 s, full history < 10 min) are
   **recorded, not enforced**, until the end of v1 (Michael's 11-14 call).
   This gate's measured times: birthday 6,557 ms (within the 60 s budget);
   full-history watch 1,487,112 ms (~24.8 min, over the 10-min recorded
   target — enforced only under `--nightly`); p2p_restore sync 148,203 ms
   (~2.5 min).
2. RB-R note N1: an own Pending row with relay >= 2 isn't reloaded after a
   restart.
3. RB-R note N2: `spv_publish_peers` lacks the stale-thread guard.
4. JRN-R note: journey 4 pins 009's request build, but its second
   `wire_send` replaces the bootstrapped send door, so the production
   door/routing isn't exercised (plus a stale comment at
   `journeys.rs:494-503` and an un-asserted toast wait).
5. Per-crate G0 doesn't run rl-wallet's secret scan, so 031b's
   unallowlisted 24-word fixture slipped to the phase gate (run 3). Run the
   scan in G0.
6. A one-shot rl-cli sync shorter than one scan batch saves no progress
   (`SCAN_BATCH_BLOCKS=2000` persists per full batch or at the tip), so
   short `--timeout` polls can't catch up a stale wallet (the stale-wallet
   half of run 1's red; mitigated operationally by P5-FX-CATCHUP's 600 s
   catch-up sync).
7. The bench `data_dir_bytes` now measures create + 20 addresses (the
   20-unused-address brake, P5-FX-019a / P5-FX-BENCH).
8. mainnet-ro asset_resolve: in this run the fresh-wallet `rl-cli sync` hit
   its 1800 s hang guard (sync_exit 124, synced false) while P5-G-PF3 on the
   same code synced (exit 0, tip 1,473,110); the section passed because
   resolve is the oracle. The suite's EXIT trap deleted sync.err, so the
   cause is unknown. P6: keep sync.err on a non-zero exit and check whether
   a fresh-wallet sync can hang.

## Screenshots

_The 26 screens' PNGs (104 files) are committed under `reports/p5-shots/`
alongside this report._

- app: app-light-1024x700.png, app-dark-1024x700.png, app-light-480x360.png, app-dark-480x360.png
- activity: activity-light-1024x700.png, activity-dark-1024x700.png, activity-light-480x360.png, activity-dark-480x360.png
- address-book: address-book-light-1024x700.png, address-book-dark-1024x700.png, address-book-light-480x360.png, address-book-dark-480x360.png
- asset-detail: asset-detail-light-1024x700.png, asset-detail-dark-1024x700.png, asset-detail-light-480x360.png, asset-detail-dark-480x360.png
- assets: assets-light-1024x700.png, assets-dark-1024x700.png, assets-light-480x360.png, assets-dark-480x360.png
- futures: futures-light-1024x700.png, futures-dark-1024x700.png, futures-light-480x360.png, futures-dark-480x360.png
- home: home-light-1024x700.png, home-dark-1024x700.png, home-light-480x360.png, home-dark-480x360.png
- lock: lock-light-1024x700.png, lock-dark-1024x700.png, lock-light-480x360.png, lock-dark-480x360.png
- onboarding-create: onboarding-create-light-1024x700.png, onboarding-create-dark-1024x700.png, onboarding-create-light-480x360.png, onboarding-create-dark-480x360.png
- onboarding-import: onboarding-import-light-1024x700.png, onboarding-import-dark-1024x700.png, onboarding-import-light-480x360.png, onboarding-import-dark-480x360.png
- onboarding-restore: onboarding-restore-light-1024x700.png, onboarding-restore-dark-1024x700.png, onboarding-restore-light-480x360.png, onboarding-restore-dark-480x360.png
- receive: receive-light-1024x700.png, receive-dark-1024x700.png, receive-light-480x360.png, receive-dark-480x360.png
- send: send-light-1024x700.png, send-dark-1024x700.png, send-light-480x360.png, send-dark-480x360.png
- settings: settings-light-1024x700.png, settings-dark-1024x700.png, settings-light-480x360.png, settings-dark-480x360.png
- tx-detail: tx-detail-light-1024x700.png, tx-detail-dark-1024x700.png, tx-detail-light-480x360.png, tx-detail-dark-480x360.png
- about: about-light-1024x700.png, about-dark-1024x700.png, about-light-480x360.png, about-dark-480x360.png
- asset-review-sheet: asset-review-sheet-light-1024x700.png, asset-review-sheet-dark-1024x700.png, asset-review-sheet-light-480x360.png, asset-review-sheet-dark-480x360.png
- asset-review-sheet-unique: asset-review-sheet-unique-light-1024x700.png, asset-review-sheet-unique-dark-1024x700.png, asset-review-sheet-unique-light-480x360.png, asset-review-sheet-unique-dark-480x360.png
- kit-1: kit-1-light-1024x700.png, kit-1-dark-1024x700.png, kit-1-light-480x360.png, kit-1-dark-480x360.png
- kit-2: kit-2-light-1024x700.png, kit-2-dark-1024x700.png, kit-2-light-480x360.png, kit-2-dark-480x360.png
- onboarding-services: onboarding-services-light-1024x700.png, onboarding-services-dark-1024x700.png, onboarding-services-light-480x360.png, onboarding-services-dark-480x360.png
- onboarding-welcome: onboarding-welcome-light-1024x700.png, onboarding-welcome-dark-1024x700.png, onboarding-welcome-light-480x360.png, onboarding-welcome-dark-480x360.png
- send-review: send-review-light-1024x700.png, send-review-dark-1024x700.png, send-review-light-480x360.png, send-review-dark-480x360.png
- send-review-future: send-review-future-light-1024x700.png, send-review-future-dark-1024x700.png, send-review-future-light-480x360.png, send-review-future-dark-480x360.png
- settings-network: settings-network-light-1024x700.png, settings-network-dark-1024x700.png, settings-network-light-480x360.png, settings-network-dark-480x360.png
- settings-security: settings-security-light-1024x700.png, settings-security-dark-1024x700.png, settings-security-light-480x360.png, settings-security-dark-480x360.png
