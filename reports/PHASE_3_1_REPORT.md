# Phase 3.1 report — 2026-11-03

## Result: GREEN

| Suite | Result |
|---|---|
| G1 workspace (G0 all crates + deny + suites) | PASS |
| fuzz-smoke | PASS |
| mainnet-ro | PASS |
| mainnet-spend | PASS |
| bench | PASS |

Single run on main `1407ddde` (P3-H5-R3 merge), all suites exit 0; the gate then refused
to re-tag (`tag phase-3 already exists — refusing to re-gate`, exit 1) — the only failure
this card accepts for a re-gate. Gate log:
`~/.hermes/profiles/worker-gpu1/cache/scratch/p3-g7-gate.log`. Pre-gate quick steps
(fmt / clippy / doc / cargo-deny) all passed on the same base before the gate started.

## Merged cards — the Fable 5.1 review fixes (11-02)

Main holds the 12 Fable fixes from `handoffs/reviews/fable-p3-report.md` (all CLEAN-reviewed
and merged), each closing its finding:

- `fced074c` [P3-H1] rl-spv, rl-core — **F14** (Critical): mempool merkleblocks proven
  against stored headers; a peer `Gone` no longer becomes `Mined` at the tip
- `1e6eb36b` [P3-H2] rl-spv — **F15** (High, 1/2): every post-checkpoint header audited
  (the 61-of-2000 truncation is gone), audits awaited
- `50084d42` [P3-H3] rl-spv — **F15** (High, 2/2): `pow_verified_through` from completed
  audits, persisted; `tip_from` reads the honest mark capped at the stored tip
- `abb4911c` [P3-H4] rl-spv, rl-core — **F16**: no Final by depth on an unagreed mainnet
  tip (the §5.13 agreement — ≥ 3 peers, ≥ 2 /16s, unanimous — now gates it)
- `199eb473` [P3-H5] rl-wallet — **F7**: an own broadcast holds its inputs until mined
  (`Available` no longer over-reports by the amount just sent)
- `9cecbace` [P3-H6] rl-wallet, rl-core — **F17**: no foreign unconfirmed coins in
  selection; `Unverified` rows out of the Pending balance
- `e1027cd5` [P3-H7] rl-spv, rl-core — **F20 + F22**: withheld txids are re-asked (resume
  point capped at the lowest withheld height − 1) and scanner bans persist with their
  reason into the address book
- `8b9ecec3` [P3-H8] rl-primitives — **F8 + F9**: SIGHASH_SINGLE blanks the spent output
  as `CTxOut()` (nValue −1, ff×8) and ORDER/HALF_ORDER are the true secp256k1 n / n>>1;
  new node-captured vectors
- `bea5d38f` [P3-H9] rl-core, rl-wallet — **F10 + F12**: sub-dust sends are refused before
  any row is persisted, and `verify_signed` matches Core's strict script check
- `88f54b3c` [P3-H10] rl-wallet, rl-core — **F1 + F2 + F6**: restore keeps keys the seed
  can't regenerate, xpubs at depth ≥ 3 are refused, dumpwallet `script=1` lines are handled
- `bbcc1ec5` [P3-H11] rl-p2p, rl-spv — **F19 + F21**: `header_at` no longer indexes past
  the end of the best chain; decoder allocations are bounded by the frame
- `175ef72f` [P3-H12] rl-ghostrider, rl-store — **F5 + F28 + F29**: restore removes stale
  `-wal`/`-shm` sidecars, the shim length is `size_t`, deny.toml matches PLAN §8.3

Plus the follow-ups the review rounds pinned, and one lockfile fix:

- `6c19168e` [P3-H3-F1] — `tip_from` pinned to the audit mark by unit tests; heights
  still live in the pool are not re-queued
- `99ea13db` [P3-H5-F1] — a mined spend overrides an unmined hold (ledger `on_mined`)
- `5c6ce573` [P3-H11-F1] — `bounded_capacity` helper at all 12 sites + Linux VmPeak
  subprocess test pinning the allocation bound
- `97839e79` [P3-H5-F2] — e2e scenario 4 expects the F7 balance after a reorg
  (pre − input + change; the old assert double-counted the spent input)
- `4ae91591` — Cargo.lock only: async-executor 1.14.0 → 1.14.1 (1.14.0 yanked upstream
  just after P3-G6)

## G1 (workspace, 13 members)

fmt, clippy `-D warnings`, doctests, doc `-D warnings` and cargo deny all ok.
deps-check: 13 members against 30 allowlist entries. unsafe-check: 12 crates (FFI confined
to `rl-ghostrider/src/ffi.rs`). Vector suite: 230 vector files verified against LOCK
(227 at P3-G6 + the P3-H8 sighash vectors). All workspace test binaries green serial,
incl. the two `mempool_regtest` mode-switching runs and `scan_regtest_acceptance` live;
regtest E2E suite ok; rl-cli e2e (live harness) ok — `e2e_regtest_scenarios` 530.78 s on
the in-gate harness, all four scenarios green (scenario 4 with the [P3-H5-F2] expectation).

## fuzz-smoke

4 targets × 60 s, no crash: header, pmt, p2p_frame, dumpwallet. This run did not rewrite
the two fuzz-subworkspace lockfiles (`crates/rl-p2p/fuzz/Cargo.lock`,
`crates/rl-wallet/fuzz/Cargo.lock`) — nothing to include.

## mainnet-ro (tip 1,464,839)

All sections PASS:

- p2p: 18/18 handshakes in budget (437 ms)
- sync: 13,744 ms < 15 s (§2.3 budget), tip 1,464,838, 18 tip peers on 16 /16s
- checkpoints: 152/152, 0 mismatches
- sml: smartnode list @ 1,464,831 — 56 quorums, both coinbase roots verify (15,077 ms)
- chainlock: best CL (height 1,122,354) verifies, reported not live (steady state)
- watch: full-history scan of 1,464,849 blocks, Electrum match (x1.raptoreum.com:50001),
  3,247,843 ms wall (the 600 s budget is enforced under `--nightly` only; slower than
  P3-G6's 2,259 s — mainnet advanced ~600 blocks and block content varied)
- birthday restore: from 1,464,000, 20 addresses, 3,084 ms — well under the enforced
  60 s budget
- bloom: PASS (4 peers, 3 filter elements, 77 decoys, 5,446 reloads, 114,577 false-positive
  txs observed)

## mainnet-spend — 2-confirmation success cycle (P3-G-F5)

Success criterion this run: 2 confirmations (the CLI's Final rule is 6 confirmations; the
suite never waited for Final). Faucet check: 149,799,992,997 sats confirmed spendable
wallet-wide — above the 10 RTM floor. The suite reused the `rl-test` wallet, so the faucet
sent it another 1 RTM.

- receive `9402acc636418f2036bdc4b139550be3a29c443b445ccc4df1b6e3b71bd86570`: 1 RTM from
  the node faucet; not visible/pending at 59 s, CLI shows confirmed at 133 s (1 conf on
  the node); **success at 189 s** (2 confirmations: CLI confirmed, node 2).
- send `a88a81813bb78d924c66a48231456e2ef27825bf9c5d0432a0e099bc135a7095`: 0.5 RTM, fee
  452 sats; pending until ~510 s, CLI shows confirmed shortly after; **success at 564 s**
  (2 confirmations: CLI confirmed, node 2); node confirms the receipt (50,000,000 sats).
- PASS — the cycle finished at 564 s against the 90-minute (5,400 s) run budget.

## bench

All budgets pass: cold_start 3 ms (limit 1000), first_address 254 ms (limit 2000),
peak_rss_create 72.5 MiB (76,021,760 B) / peak_rss_restore 73.5 MiB (77,070,336 B) /
peak_rss_address 9.25 MiB (9,699,328 B) / peak_rss_xpub 7.5 MiB (7,864,320 B)
(150 MiB limit each), data_dir 100 kB (102,400 B; limit 60 MB).

## Open issues / blocked cards

(none — phase gate is green)

## Screenshots (P5+)

(none)

## What to try yourself (optional)

    cargo xtask help
