# P6 — performance baseline (PLAN §2.3)

Measured fresh on release builds against mainnet (read-only RPC + public peers only).
Every number below comes from the run logs named in **Log paths** at the bottom. No code changed in this card —
it is a baseline for the P6 fixes to compare against.

**Environment**
- Host: 32-core (WSL). Release builds via `CARGO_TARGET_DIR=/home/superinodez/.cache/rl-target/gpu0`.
- Local mainnet node `raptoreumd` (read-only RPC `127.0.0.1:18776`, cookie auth) alive throughout; tip moved
  1473409 → 1473426 across the runs. Public P2P peers on port 10226 (17 seeds, `crates/rl-p2p/seeds/mainnet.json`).
- Electrum: `x1.raptoreum.com:50001` refused, `x2.raptoreum.com:50001` reachable — the suite used **x2**.
- **Load caveat (honest):** the card asks to prefer `uptime` load < 4. The sync runs were the cleanest
  (load 8.3–10.1); the fast_restore / p2p_restore / watch runs ran at load 10.6–29.5 because a concurrent
  `p6-tests-small` e2e run (11 procs) plus our own scan CPU kept the box busy. The 3-run variance for sync
  was ±1.5%, so conditions were stable enough for that row; the network-bound rows carry the higher load as noted.

## 1. PLAN §2.3 budget table

| Row | Target | Median | Range | Runs | Load (1-min) | Method |
|---|---|---|---|---|---|---|
| Cold start → UI interactive (warm DB) | < 1.0 s | **98 ms** | — | 1 | local | `cargo xtask bench --check` → `gui_bench` (process start → first Home frame, warm 5,000-row wallet). v0 proxy `rl-cli version --json` cold start = 4 ms. |
| New wallet → first receive address | < 2 s | **307 ms** | 300–345 ms | 5 | local | `rl-cli create` + `rl-cli address` timed per fresh dir. (`bench --check` `first_address_ms` = 278 ms, median of 3.) |
| New wallet → synced (50 Mbit) | < 15 s | **13.67 s** | 13.62–13.85 s | 3 | 8.3–10.1 | `mainnet-ro --only sync` (`time_ms`; recorded, not enforced — see PLAN note 11-07). |
| Restore, birthday < 1 year | < 60 s | **6.55 s** | 6.1–10.3 s | 7 | varied | `mainnet-ro` birthday sub-run: `scan_probe --xpub --gap 50 --from 1464000` — a **probe** scan of the 100-address watch set over 9,429 blocks (≈13 days before tip), **not a product restore** (`fr-r1.out` lines 4–5: “PASS — 100 address(es), 10277 ms < 60000”). A 1-year-old birthday through the product path is **unmeasured** — the product-path number is the 176 s diagnostic row below. |
| Restore, full history, P2P only | < 10 min | **28.97 min** | — | 1 | 29.0 | `mainnet-ro --only watch`: `scan_probe` full history (`--from 1`, 1,473,391 blocks). **2.9× over budget.** Enforced only under `--nightly`. |
| Restore, full history, Electrum on | < 30 s | **27.64 s** | 26.4–37.4 s | 3 | 10.6–14.0 | `mainnet-ro --only fast_restore` `xpub.ms` (`restore --fast --xpub`; recorded; enforced under `--nightly`). Run 3 (37.4 s) misses 30 s — consistent with PLAN note 11-07 (≈28 s of serial Electrum requests by design). |
| RAM steady state | < 150 MB RSS | GUI idle **32 MB**; CLI peaks create **78.9 MB** / restore **79.9 MB** / address 13.4 MB / xpub 9.4 MB | — | bench | local | `bench --check` `peak_rss_*` + `gui_rss` (GUI RSS after 10 s idle). A restore's *peak* is reported, not budgeted. Full-history restore peak RSS: see §4. |
| Disk steady state | < 60 MB (≈120 MB transient full-history) | new wallet **94 KB**; 1-month restore **3.7 MB** | — | bench + phase | local | `bench --check` `data_dir_bytes` (fresh wallet) + measured restore dirs (see §4). |
| GUI binary (stripped) | — (no budget) | **45.5 MB** | — | 1 | — | Stripped copy of the release `rl-gui` binary (`strip`). **Information only:** Michael dropped the binary-size budget for v1 (PLAN §2.3 “Binary size, 11-15” note, main `02b52021`) — the size is recorded but nothing tests for it. |
| UI thread stalls | none > 16 ms | **4 ms** (longest frame) | — | 1 | local | `bench --check` `gui_bench` (longest frame scrolling 5,000 Activity rows). |
| Idle CPU when synced | < 1 % | **6.9 %** of one core | — | 1 (126 s) | 0.7 | `rl-cli sync --follow` idle window, CPU % from `/proc/<pid>/stat` (after the startup rescan reached steady state). |

Diagnostic row (card item, not an explicit §2.3 line): **P2P restore, 1-month birthday (single wallet)** —
`mainnet-ro --only p2p_restore`: store-only `restore --xpub --birthday 2026-10` = 0.28 s + full P2P `sync`
(`sync_ms`) = **176.3 s median** (range 154.7–178.3 s; total ≈ 176.6 s), 3 runs, load 10.2–29.5. This is the
restore whose time is broken down in §2.

## 2. P2P birthday restore, phase by phase

One instrumented product run: fresh dir, `rl-cli restore --xpub --birthday 2026-10` (store-only, 0.273 s),
then `rl-cli sync` (non-`--json`, every progress line timestamped). Birthday month `2026-10` is exactly what
the suite's `p2p_restore` section used (`birthday_month` = wallet first-activity month − 1). Scan range
1440495 → tip 1473412 = **32,917 blocks**. This particular run hit a slow peer, so its scan was the
outlier-slow case; the three suite `p2p_restore` runs (faster peers) are the cross-reference.

| # | Phase | Wall (this run) | What runs in it |
|---|---|---|---|
| 1 | Header pass | **~32 s** (0 → 32.1 s) | Fetch headers in 2,000-block batches (80 B each) from one peer, extend the store down to the birthday checkpoint and up to tip; background PoW audit starts (first audit 4.0 s window). |
| 2 | Finality (SML + sporks + ChainLock) | **~1.4 s** (33.0 → 34.4 s) | SML fetched at tip−8 (freshly), 6 sporks inserted, ChainLock clsig checked → **cannot be pinned** (base 1459940 < tip) → no-ChainLock mode. |
| 3 | P2P scan (birthday ckpt → tip) — **dominant** | **~934 s** (34.6 → 969 s) | Fetch + bloom-filter scan of 32,917 filtered blocks. Batches are fanned out **in parallel across the scanner's 2–4 peers** (`MAX_SCAN_PEERS = 4`, `crates/rl-spv/src/scan/scanner.rs:88`; `MIN_SCAN_PEERS = 2`, `crates/rl-spv/src/bloom/policy.rs:133`; `request_batch`, scanner.rs:1544) — **4 peers were up in this run** (`live scan: peer up` ×4 at +35 s, `phase-sync-ts.log` lines 66–69) — but a height completes only when **every** live peer in the confirmation mask confirms it (`(old_conf \| bit) & m == m`, scanner.rs:2087; outside the defence/audit phases the mask is the live set, scanner.rs:1506). So the rate is set by the **slowest** peer's throughput — ~34 blocks/s in this run. |
| 4 | Rescan (pass 2) | **~306 s** (971 → 1278 s) | **Pass 2** (`begin_second_pass`, scanner.rs:1057, P3-A4-4C): pass 1 **minted outpoints**, so the scanner rescans **1442495 (the mint height) → tip** under a fresh filter load across the live peers (a new `nTweak`) — *not* the whole birthday range (pass 1 ran 1440495 → tip). The ×4 `live scan: peer up` lines at +969 s (`phase-sync-ts.log` lines 87–90) are pass 2's **own** fresh connections — a consequence of the fresh load, not its trigger. Pass 2 runs at most once (it cannot mint anything pass 1 missed). |
| 5 | Post-scan tail | **~112 s** (1278 → 1390.5 s) | Mempool fetch + settle (6 s) → steady-state round → **background PoW audit catches up 41,552 un-audited headers** → final tip update (1473412 → 1473424); includes a retry of a flaky peer (`lbdn.raptoreum.com` handshake early-eof). |
| — | **Total sync wall** | **~1390 s (23.2 min)** | `sync_wall_ms = 1,390,627` |

**Cross-reference:** the three suite `p2p_restore` runs (faster peers, ~200 blocks/s) totaled
**155–178 s** for the same range. The phase *structure* is identical; only the scan rate differs.

## 3. Idle CPU when synced + peer connects/min

`rl-cli sync --follow` in an already-synced dir. **Finding:** a fresh `sync` on the already-synced dir
**rescanned ~32.6 k blocks** (~16 min at the observed ~34 blocks/s) before reaching real `steady_state`, so the
idle window is only valid *after* that rescan. Evidence: `idle2.out` shows the scan running 1440837 → 1473426
(`sync: scanning 1440837/1473426 peers 0` … `eta 947s` … `sync: steady_state 1473426/1473426 peers 0`), and the
wallet DB persists `scanned_height = 1440837` in `phasedir.aQsRUx/main/wallets/main.sqlite` (settings, read via
`sqlite3 'file:<path>?mode=ro'`) — **not at tip** (1473426/1473429), 342 blocks above the phase run's scan base
1440495. Every launch therefore resumes the main scan from that stale floor; `idle2.out` shows a single scan
sequence with no pass-2 fresh load, so this is pass 1 resuming from the floor — **not** the §2 row 4 pass-2
behaviour. Why the floor sat at 1440837 after the phase run reached steady state is open; P6-A2m investigates.
First measurement attempt caught the rescan mid-flight (5.04 % of one core — invalid, discarded). Corrected
measurement (steady state reached, then a 120 s window):

| Metric | Value | Budget | Note |
|---|---|---|---|
| Idle CPU (126 s, one core) | **6.9 %** | < 1 % | `/proc/<pid>/stat` utime+stime over the window (utime +728 ticks, stime +144 ticks). **~7× over budget.** At true steady state the wallet still does periodic `live: sml` / `sporks:` / `clsig` polls, keeps the background PoW audit running, and manages peers — see `idle2.out` event stream. |
| Peer connects | 12 distinct remote peers in 126 s; 10 of them short-lived (1–2 samples), 2 persisted (~19/50 samples) | (Fable P5 023 claimed ~12 / 8 s) | `ss -tnp` sampled every 5 s. The idle wallet **churns** its peer set — it settles on ~2 stable peers but keeps dialing/replacing others, so connections are frequent. 5 s sampling can't resolve an exact per-minute rate, but the churn is real and of the same (high) order Fable reported. |

## 4. Disk and peak RSS

| State | `headers.dat` | `chain.sqlite` | `wallets/main.sqlite` | Total dir |
|---|---|---|---|---|
| After `create` (fresh wallet) | — | — | — | **94 KB** (`bench data_dir_bytes`) |
| After 1-month restore + sync | **3.32 MB** (3,478,800 B) | **260 KB** (266,240 B) | **128 KB** (131,072 B) | **3.7 MB** (3,876,112 B) |
| After full-history restore | **112 MB** (117,874,640 B = 80 B × 1,473,430 headers, genesis→tip) | **264 KB** (270,336 B) | **92 KB** (94,208 B) + transient 3.9 MB WAL | **~117 MB** mid-scan (122,391,984 B; ~113 MB after WAL checkpoint) |

The 1-month store is tiny because it only keeps headers from the birthday checkpoint (1440495) to tip; a
full-history restore keeps headers from genesis. Note the per-header on-disk size differs by case: the
1-month file carries ~105.7 B/header (raw 80 B + per-header PoW-audit metadata), while the full-history store is
the compact **80 B/header** raw layout — so the full-history `headers.dat` is **112 MB**, matching the §2.3
note's "≈120 MB transient during full-history restore" (it is above the 60 MB steady-state budget by design —
that budget applies to a wallet synced from a recent checkpoint, which stores only a small header tail).

**Peak RSS**
- CLI command peaks (`bench --check`): create 78.9 MB, restore (313 KB dump fixture) 79.9 MB, address 13.4 MB, xpub 9.4 MB. GUI idle 32 MB.
- **Full-history restore peak RSS: ~1.15 GB (1,199,596 KB VmHWM)** — sampled every 30 s (`fhp-runner.log`).
  Sample timeline: the **header store was done by sample 5 (11:43:55, ~2 min)**, with RSS already 444 MB
  (`peak_rss_kb=444396`); RSS then **held at 446–557 MB through sample 23**; at **sample 24 (11:53:56) it jumped
  +642,816 KB in one 30 s interval** (556,780 → 1,199,596 KB) — during the background PoW audit catch-up
  (`fhp-sync.err` line 1488: `sync: pow verified through 1354176 of tip 1473432`) and **before the scan**: the
  scan's own `live scan: peer up` lines are the last lines of `fhp-sync.err`, so the scan had just begun when
  the run stopped (~11:59). **What holds the memory is unknown** — nothing in the logs names the holder or the
  allocator, so the peak cannot yet be attributed to any working set. That is **~7.7× the 150 MB steady-state
  budget**. A 1-month restore stays far lower (tens of MB); the spike is specific to the full-history pass.

## 5. Where the time goes (P2P restore)

1. **The P2P scan phase dominates** — 934 s of 1390 s (67 %) in the slow-peer run. It fetches filtered blocks
   **in parallel from its 2–4 scan peers** (4 in this run; `MAX_SCAN_PEERS = 4` scanner.rs:88, `MIN_SCAN_PEERS = 2`
   bloom/policy.rs:133), but a height completes only when **every** live peer in the confirmation mask confirms it
   (scanner.rs:2087), so the rate is set by the **slowest** peer's throughput (~34 blocks/s here vs ~200 blocks/s
   in the three suite runs → a 6× swing in total restore time for the same range).
2. **Pass 2 adds a mint→tip rescan** — 306 s (22 %). Because pass 1 minted outpoints, `begin_second_pass`
   (scanner.rs:1057, P3-A4-4C) rescans **1442495 (the mint height) → tip** under a fresh filter load across the
   live peers; the ×4 `live scan: peer up` lines at +969 s are that pass's own fresh connections, not its trigger.
   Pass 2 runs **at most once** (it cannot mint anything pass 1 missed), so this is a one-time cost, not a
   recurring rescan.
3. **The post-scan tail is real, not negligible** — 112 s (8 %): mempool settle + a background PoW audit catching up
   ~41,500 un-audited headers + a steady-state round (with a flaky-peer handshake retry). This is the shape of the
   "~69 s tail after the scan" P5 saw.
4. **Headers + finality are minor** — 32 s + 1.4 s (< 3 % combined) even for a 33,000-block birthday range.
5. **Full-history P2P is the extreme case** — the suite's `scan_probe` (multi-peer) measures 28.97 min, but an
   `rl-cli` scan at the observed ~34 blocks/s (slowest-peer-gated, item 1) would need **~12 hours** for 1.47 M
   blocks; a full-history restore through `rl-cli` is effectively infeasible at slow peer rates, which is why the
   suite measures this row with `scan_probe` (nightly profile).
6. **Observed issue (report-only — P6-W13 fixes it):** every `sync: scanning` / `steady_state` progress line
   shows **`peers 0`** while scan peers are actively scanning (e.g. `phase-sync-ts.log` line 65 vs lines 66–69;
   all of `idle2.out`). The runtime counter `SyncProgress.peers` (api.rs:246) is only fed by `on_new_peer`
   (spv.rs:3536), which **has no caller** (the “Fable 011” seam; spv.rs:5203–5205), and `publish_peers()`
   (spv.rs:3603) runs in the steady rounds only (driver.rs:965–967) — so the counter stays 0 through the
   startup/scan phases and scanner peers are never counted into it. CLI users literally read `peers 0` mid-scan;
   the GUI's sync-progress line shows no peer count at all (vm/onboarding_restore.rs:839), and its peer pill
   keeps the last published (pre-scan) value.

## Log paths (scratch dir `/home/superinodez/.hermes/profiles/worker-gpu0/cache/scratch/p6a2a/`)
- Suite runs: `sync-r{1,2,3}.out`, `fr-r{1,2,3}.out`, `pr-r{1,2,3}.out`, `watch-r1.out` (+ `.err`); per-run
  load/start/wall in `suite-summary.tsv`; runner log `suite-runner.log`.
- Bench: `bench.out` (budget JSON lines), `bench.err`; create+address×5 in `create-address.tsv` (`ca-*.err`).
- Phase-by-phase (item 2): `phase-sync-ts.log` (timestamped progress), `phase-runner2.log`,
  data dir `phasedir.aQsRUx/`; analyzers `phase-timeline.py`, `tail-region.py`, `analyze-phase.py`.
- Idle CPU (item 1): `idle2.out`/`idle2.err`, `idle2-conn.log`, `idle2-runner.log` (the discarded first attempt:
  `idle.out`, `idle-conn.log`).
- Full-history (item 3): `fhp-runner.log` (per-30 s peak-RSS + headers.dat growth samples), `fhp-sync.out`/`.err`,
  data dir `fhpartial.NfooYT/main/`; the run ran ~20 min (11:41:48 → 11:59:42): the header store was done by
  **~2 min** (`fhp-runner.log` sample 5), then the background PoW audit catch-up and the pre-scan tail for ~16 more
  minutes — the scan itself had just begun when the run stopped (its `live scan: peer up` lines are the last lines
  of `fhp-sync.err`), and at the observed ~34 blocks/s it would take ~12 h for the full history, which the disk/RSS
  numbers do not need.
- GUI binary size: stripped copy `rl-gui.stripped` (45.5 MB).
