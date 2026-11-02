# Phase 3 report — 2026-11-02

## Result: GREEN

| Suite | Result |
|---|---|
| G1 workspace (G0 all crates + deny + suites) | PASS |
| fuzz-smoke | PASS |
| mainnet-ro | PASS |
| mainnet-spend | PASS |
| bench | PASS |

Single run on main `429a3d0d` (P3-G-R4 merge), exit 0. Gate log:
`~/.hermes/profiles/worker-gpu1/cache/scratch/p3-g6-gate.log`. Pre-gate quick steps
(fmt / clippy / doc / cargo-deny) all passed on the same base before the gate started.

## G1 (workspace, 13 members)

fmt, clippy `-D warnings`, doctests, doc `-D warnings` and cargo deny all ok.
deps-check: 13 members against 30 allowlist entries. unsafe-check: 12 crates (FFI confined
to `rl-ghostrider/src/ffi.rs`). Vector suite: 227 vector files verified against LOCK.
regtest E2E suite ok; rl-cli e2e (live harness) ok — `e2e_regtest_scenarios` 529.05 s on a
fresh harness.

## fuzz-smoke

4 targets × 60 s, no crash: header, pmt, p2p_frame, dumpwallet. `cargo fuzz build`
re-resolves the two fuzz-subworkspace lockfiles (`crates/rl-p2p/fuzz/Cargo.lock`,
`crates/rl-wallet/fuzz/Cargo.lock`); this gate's commit includes them.

## mainnet-ro (tip 1,464,289)

All sections PASS:

- p2p: 18/18 handshakes in budget (530 ms)
- sync: 9,788 ms < 15 s (§2.3 budget)
- checkpoints: 152/152, 0 mismatches
- sml: smartnode list @ 1,464,281 — 56 quorums, both coinbase roots verify (11,346 ms)
- chainlock: best CL (height 1,122,354) verifies, reported not live (steady state)
- watch: full-history scan of 1,464,296 blocks, Electrum match (x1.raptoreum.com:50001),
  2,259,405 ms wall (the 600 s budget is enforced under `--nightly` only)
- **birthday restore — first run inside a gate:** from 1,464,000, 20 addresses, 1,987 ms,
  well under the enforced 60 s budget (P3-G-F3: the test wallet now has a birthday, and
  `date_to_height` no longer calls an RPC Core lacks)
- bloom: PASS (4 peers, 5,444 reloads, 112,814 false-positive txs observed)

## mainnet-spend — first real-spend cycle inside a gate

Faucet check: 49,849,995,331 sats confirmed spendable wallet-wide — above the 10 RTM floor.
The floor now counts what `sendtoaddress` actually spends (P3-G-F3): change from an earlier
faucet send sat on an unlabeled address, so the label-only read had aborted P3-G5. The
suite reuses the `rl-test` wallet, so the faucet sends it another 1 RTM.

- receive b73727c5…: pending 60 s → confirmed 316 s → Final at 974 s in the CLI history;
  node `gettransaction` cross-check at 6 confirmations.
- send 4fd355de…: 0.5 RTM, fee 452 sats; Final at 1,995 s in the CLI history; node confirms
  the receipt (50,000,000 sats).
- PASS — the cycle finished at 1,995 s against the 90-minute (5,400 s) run budget (P3-G-F4
  raised it from 40 minutes after P3-G-S's send proved the broadcast but ran out of budget
  before Final while blocks were slow).
- The suite waits for Final at 6 confirmations. Michael's 11-02 rule ("for testing purposes
  and time management you can consider 2 confirmations as a success") was posted 25 s after
  P3-G-F4 finished, so it is not in this gate; it is still to come.

## bench

All budgets pass: cold_start 3 ms (limit 1000), first_address 270 ms (limit 2000),
peak_rss_create 75.7 MiB / peak_rss_restore 76.8 MiB / peak_rss_address 9.96 MiB /
peak_rss_xpub 7.86 MiB (150 MiB limit each), data_dir 100 kB (limit 60 MB).

## Merged cards

The phase-3 fix chain merged into main before this gate (all CLEAN-reviewed):

- `70fa6d22` P3-G-R — P3-G-F1 `c8825dbe`: a fresh mainnet wallet finishes startup
  (no-ChainLock mode when the guard window is not stored; `height` `Some` only when live)
- `3300b11e` P3-G-R2 — P3-G-F2 `e9130601`: rl-cli send broadcasts on mainnet
  (endpoints from `--connect` else embedded mainnet seeds; confirm checks draft +
  broadcaster before signing)
- `57034edf` P3-G-R3 — P3-G-F3 `dbffee0c`: spend suite — faucet floor counts the wallet;
  test wallet has a birthday
- `429a3d0d` P3-G-R4 — P3-G-F4 `dbb6b433`: spend suite — 90-minute run budget

plus two direct main fixes: P3-G2's doc-link fix (a rustdoc link P3-G-F1 added pointed at
the private `pinned_height`) and P3-G5's `pulldown-cmark` 0.13.5 → 0.13.6 bump for
RUSTSEC-2026-0433 (Cargo.lock-only).

## Open issues / blocked cards

(none — phase gate is green)

## Screenshots (P5+)

(none)

## What to try yourself (optional)

    cargo xtask help
