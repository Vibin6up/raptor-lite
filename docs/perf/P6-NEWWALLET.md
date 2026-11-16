# P6-A2p — new wallet → synced, product path: where the wall time goes (PLAN §2.3)

Measured on release builds against mainnet (public P2P peers, port 10226 only; the local node used its
read-only RPC for the suite's other sections, not this one). This card adds the suite's `new_wallet`
section (item 1 of the card) and measures the **product path** — `rl-cli create` + `rl-cli sync` in a fresh
data dir — which the `sync` section does not measure (it is `sync_probe`: headers only, no wallet, no scan;
its 13.67 s median in P6-BASELINE.md is a different thing).

**Environment**

- Host: WSL (32 cores, shared). Release builds via `CARGO_TARGET_DIR=/home/superinodez/.cache/rl-target/gpu1`.
- Tip moved 1473963 → 1473965 across the runs. 17 seeds from `crates/rl-p2p/seeds/mainnet.json`.
- Every stderr line is timestamped **from outside**: a background `while read` loop prepends monotonic
  seconds from the sync's start. No product change (the builder's `TRACE pmt` lines carry no clock).
- Load was not sampled per run (the section records wall/blocks/peers, not load); at measurement end
  `loadavg` was 3.11. The two slower runs (61.2 s / 61.4 s) were slower because of **dead-peer handshake
  timeouts**, not load — see the phase table.

## 1. Five runs of `mainnet-ro --only new_wallet`

| # | Wall (ms) | vs 15 s target | Blocks scanned | Live peers (mempool phase) | Create (ms) | Peer-up lines | Pass-2 shape | Result |
|---|---|---|---|---|---|---|---|---|
| 1 | 61 210 | 4.1× | 65 | 4 | 473 | 8 | B (redial) | PASS |
| 2 | 39 367 | 2.6× | 63 | 4 | 231 | 8 | A (reuse) | PASS |
| 3 | 39 871 | 2.7× | 63 | 4 | 275 | 8 | A (reuse) | PASS |
| 4 | 61 381 | 4.1× | 63 | 4 | 310 | 8 | B (redial) | PASS |
| 5 | 41 806 | 2.8× | 64 | 4 | 263 | 8 | A (reuse) | PASS |

**Median 41.8 s** (range 39.4–61.4 s). `time_ms` is recorded, never enforced — same as the `sync` section
(PLAN note 11-07, P6-BASELINE.md). All runs reached `synced: true`, `phase: steady_state`,
`tip_agreed: true`, `scanned_height == tip_height`; blocks scanned = 63–65 (one batch; the wallet's
birthday ≈ now−2 h, so the scan range is a single 500-block batch per PLAN §5.8 — the P6-A2n fix, merged
as `2ee91803`). "Peer-up" counts `live scan:`/`live mempool:` peer lines in the run; the mempool phase
reports 4 peers' filters in every run.

**The two shapes.** Run 1/4 (B): the second steady round redials **all 8 endpoints** from scratch and
`lbdn.raptoreum.com` (a **documented dead DNS seed**) costs a 10 s handshake timeout inside the round,
plus (run 4) a 10 s mempool-peer connect timeout and another 10 s in the next dial round. Run 2/3/5 (A):
the second round logs `pass 1: reusing the round's tip-probe handshakes` — no new dial round — and the
second pass is ~16–18 s (requeue + audit slice + mempool settle only). That single mechanism accounts for
the whole 22 s gap between the groups.

## 2. Phase table — run 2 (39.4 s, shape A) with run 1 (61.2 s, shape B) alongside

Timestamps from the externally stamped stderr (run 2's column; run 1's deltas in parentheses where they
differ). One new wallet, tip 1473964.

| # | Phase (run 2) | Wall | What it waits for |
|---|---|---|---|
| 1 | `pass 1: handshaking 8 peers` → first batch `[0.029]→[0.529]` | **0.5 s** | 8 outbound version handshakes; 4 succeed here, 3 are refused (`Connection refused`), 1 (`lbdn`) never answers. A run whose answers are slower costs 10 s per dead seed (run 1: `[0.030]→[10.032]`). |
| 2 | Header batches `[0.532]→[1.390]` (2 batches) | **0.9 s** | 13 963 headers (4.2 MB) from the newest checkpoint 1460000, 2 000-header batches from one fast peer (run 1: 1.6 s — the batch after the lbdn timeout). |
| 3 | **Tip-window gate** (final batch, 720 headers) `[1.390]→[6.109]` | **4.7 s** | GhostRider verification of the last 720 headers on the dedicated pool before the tip may count (run 1: 4.7 s, `[1.569]→[6.287]`). |
| 4 | **Audit slice 1** `[6.109]→[10.128]` | **4.0 s** | Background PoW re-verification, newest-first, capped 4-s slice: `13304 queued, 1920 passed … in 4.0 s` (run 1: 4.0 s). The rest stays un-audited by design. |
| 5 | `pass 1: tip=… synced=true` `[10.157]` | — | Headers + audit slice converge; pass 1 done. |
| 6 | SML → sporks → clsig `[10.172]→[11.819]` | **1.7 s** | `getmnlistd` to tip−8 (fresh fetch), 6 sporks inserted, best-CLSIG polled (RTT per item, serial). clsig 1122354 cannot be pinned (base 1459940 < tip) → **no-ChainLock mode**. |
| 7 | **Scan** `[11.877]→[14.837]` | **3.0 s** | Bloom-filter scan 1473901 → 1473964 (63 blocks, one batch) fanned out to **4 scan peers** (partitioned filters); a height completes when every live peer confirms. Run 1: 5.7 s (a flaky scan peer). |
| 8 | **Mempool settle 1** `[14.837]→[19.404]` | **4.6 s** | `filterload` → 4 peers' mempool fetched → **3 s quiet window** → **6 s settle timer** (of which ~4.4 s elapse before the next line here; full 9 s in run 1: `[18.849]→[27.854]`). 0 events, 0 matches. |
| 9 | Second steady round, pass "1" `[19.844]` | — | Shape A: `reusing the round's tip-probe handshakes`. Shape B (run 1 `[30.571]`): redial all 8, +10 s lbdn timeout, `[30.571]→[40.579]`. |
| 10 | **Audit slice 2** `[22.683]→[26.683]` | **4.0 s** | Same 4-s cap: `13304 queued, 1920 passed … in 4.0 s` again (the mark persisted from slice 1; the slice is capped, not incremental here). |
| 11 | **Mempool settle 2** `[26.702]→[36.475]` | **9.8 s** | Fresh mempool peer set (4 `peer up` lines) → 3 s quiet → 6 s settle. 0 events. Run 1: `[40.579]→[49.861]` (9.3 s). |
| 12 | Exit tail `[36.475]→[39.367]` | **2.9 s** | Steady-state writes, peer teardown, clean exit. |

Run 1 totals the same list with shape B's extra dial round (+10 s lbdn, +1.2 s refused peers) and a later
pass-2 tail → 61.2 s.

## 3. Relaunch at tip (P6-A2m shape)

One relaunch run, same dir after the first sync reached tip (`relaunch.trace`): **48.6 s**, `synced: true`,
scan advanced 1 block (1473964 → 1473965 — the resume-at-tip fix from P6-A2m, `3de3f13f`, means the relaunch
rescans only new blocks, not the ~32.6 k that P6-BASELINE.md §3 caught pre-fix).

Phases (timestamps from `relaunch.phases`): pass-1 handshake round 0.03→10.04 s — **this particular run drew
a bad peer pool (7 of 8 handshakes failed**; 4 × `connect timed out` at 10 s, 3 × refused) so the round alone
cost ~10 s; requeue + audit slice **2.0 s** (721 un-audited headers above the mark — the slice is incremental
here, unlike run 2's capped re-run); pass 1 synced at 13.6 s; SML/sporks/clsig 1.5 s; mempool settle 1
**9.8 s** (15.6→22.7); a second dial round (23.1→36.0, two more 10 s timeouts); audit slice 0 s; mempool
settle 2 **6.0 s** (42.6→48.6); exit ~0 s. P6-A2m measured the same shape at ~50 s — consistent. Without the
dead/flaky peers the same structure would be ≈ 25–28 s (audit 2 s + sml/sporks/clsig 1.5 s + two settles
~19 s + requeue/exit ~3 s), i.e. **the mempool settles are the floor of every run, fresh or relaunched**.

## 4. The 358 s case (P6-A2n run 1)

P6-A2n's outlier run (`worker-gpu0/.../a2n-mainnet/sync1.trace`) shows ~20 s of visible phase work plus, per
that log, a **15 s dead-seed handshake** in the scan phase (`lbdn.raptoreum.com:10226: no handshake within
15s` — the scan dial's 15 s `HANDSHAKE_WAIT`, `scan/tcp.rs:347`). The trace has no timestamps, so the
~300 s residual cannot be pinned to a line; it is most consistent with **repeated dead/flaky-peer stalls
across the four dial rounds a sync performs** (pass-1 handshake, scan dial, pass-2 handshake, mempool peer
dials): each dead endpoint costs 10–15 s per round it appears in, and the embedded seed list carries
**documented-dead** entries (`lbdn.raptoreum.com` is named dead in the mainnet-ops reference; `51.89.21.112`
was probed dead at seed-generation time yet the file lists 17 seeds including it). My 7 measurement runs
(5 suite + fresh + relaunch) never reproduced the outlier (max 61.4 s); they did reproduce every stall
mechanism piecewise (10 s live-handshake timeouts in runs 1, 4, relaunch; 15 s scan-dial timeout in P6-A2n
run 1). The externally timestamped section makes the next such outlier localizable instead of silent.

## 5. For each phase over 1 s: rule, can it shrink / move after "synced"?

| Phase (median cost) | What it waits for | PLAN rule requiring it | Shrink / defer? Maps to |
|---|---|---|---|
| **Mempool settle ×2** (~18 s, largest) | 3 s quiet window + 6 s settle timer per pass (`live/mod.rs:3255`), fresh mempool peer set each pass | §5.9: an unconfirmed tx is **Unverified** until a second peer relays it, an InstantSend lock covers it, or a block includes it. The rule pins the *semantics*, not these specific timers or the per-pass repetition. | For a new wallet the cross-check set is **empty (0 events, 0 matches in all 7 runs)** — the settle verifies nothing. It can run **after** "synced": the JSON `synced` verdict is about headers+scan reaching tip, not mempool settle. For a funded wallet the unconfirmed-tx display would land one steady round later — **product call, new card** (needs Michael). Related: **P6-A2b2** (todo, worker-gpu1 — keep the bloom session live across steady rounds) removes most of the per-round redial behind it. |
| **Audit slices ×2** (8 s) | 4 s capped PoW re-verification slice per pass, newest-first (`driver.rs:1233`) | §5.5 row 3: background PoW re-verifies from the tip; the next run resumes at the persisted mark — "the rest is explicit deferred work". | Already capped by design; for any wallet the mark persists, so **slice 2 can run after "synced"** (the process exits; the remainder is the next run's job by construction). Combined with the settle above, "sync" could return after pass 1 + slice 1: ≈ −14 s. **New card** (changes when `synced` is emitted relative to the steady rounds — needs Michael). |
| **Tip-window gate** (4.7 s) | GhostRider verification of the last 720 headers, dedicated pool (`pow/verify.rs:331`) | §5.5: the tip may **not count as synced** until the tip window verifies. | Cannot shrink below the 720-constant (ADR-0002) or run after "synced" — it *defines* synced. It **can overlap** with phases 6 (SML/sporks/clsig) and 4 (audit), which don't depend on the gate's result — scheduling change, **new card** (verify dependencies first). |
| **Pass-2 redial** (shape B: +10–14 s; shape A: ~0) | Passes 2+ always dial fresh (P4F-13 comment, `live/mod.rs:4421`); dead seeds included | §5.3: 8 peer slots, ≥2 /16 — no rule demands redialing peers that just failed in the same run. | **P6-A2b** (ready, worker-gpu0 — fewer reconnects per steady round, same detection) owns the steady-pump side; the initial-sync dial list skipping **failed-in-run** endpoints is the same family — extend P6-A2b or name it from there. Independently: drop documented-dead seeds from `crates/rl-p2p/seeds/mainnet.json` (**new fix** — generation-time probe said dead; the file still ships them). |
| **Header batches** (0.9–1.6 s) | 13.9 k headers ≈ 4.2 MB from the newest checkpoint, 2 000-block batches, one fast peer | §5.4: new wallet starts at the newest checkpoint; parallel segments only for full history. | No — data volume bound. |
| **Scan** (2.7–5.7 s) | One 63–65-block batch fanned to 4 scan peers; a height completes when every live peer confirms | §5.8: bloom scan from the wallet's birthday; partitioned filters; confirmation mask. | At the single-batch floor (one RTT + slowest peer). Dead/flaky scan peers add 15 s stalls — same dead-seed fix. **P6-A2o** (merged) already stops one lagging peer holding a batch open. |
| **SML / sporks / clsig** (1.5–1.7 s) | Serial best-effort RTTs: `getmnlistd`→tip−8, sporks, best-CLSIG poll | §5.2 steps 4–6 (best-effort, a failure never stops the sequence); §5.6 DIP4 trust; §5.7. | None gate "synced". All three can **overlap** the tip-window gate (independent fetches) — fold into the overlap card. In current no-ChainLock mode (last clsig 1122354 ≪ tip) the clsig RTT verifies nothing final — deferring it past "synced" changes nothing verified; a fresher clsig arrives in the first steady round anyway. |
| **Handshake round 1** (0.5 s clean; 10–15 s per dead seed) | 8 outbound version handshakes | §5.3: 8 slots, ≥2 /16. | Dead-seed removal (above) + in-run failure skip (P6-A2b family). |
| **Relaunch-at-tip extra** (this run: ~16 s of 48.6 s) | A fresh process sees every phase as stale → full dial rounds + two settles | §5.2/§5.9 as above; no persistence of phase freshness across processes today. | **P6-A2e** (todo — persist phase freshness so a new process skips still-valid work: SML ≤ 1 h, sporks ≤ 5 min, …) is exactly this; **P6-A2m** (merged) already cut the relaunch rescan from ~32.6 k to a few blocks. |

## 6. Findings (fix candidates)

1. **Mempool settle ×2 is the floor (~18 s of every run)** — verify nothing for a new wallet; candidate to
   complete after "synced" (steady rounds keep running in the GUI; CLI exits and the next run resumes).
   Needs a product decision (funded-wallet display timing). New card.
2. **Audit slice 2 can run after "synced"** — mark persists by design; with item 1, a `rl-cli sync` could
   return ~14 s earlier without changing what is verified. New card (same decision owner).
3. **Dead seeds in the embedded list** (`lbdn.raptoreum.com` documented dead; 10–15 s per dial round it
   appears in; hit in runs 1, 4, the relaunch run, and P6-A2n run 1). Regenerate/prune `seeds/mainnet.json`.
   New fix.
4. **In-run handshake failure memory** — pass 2 (and later rounds) redial endpoints that failed seconds
   earlier in the same process. Same family as **P6-A2b** (fewer reconnects per round); extend it or split.
5. **Overlap independent startup phases** (SML/sporks/clsig fetch + audit slice ∥ tip-window gate) — ≈ −5 s;
   verify no hidden dependency first. New card.
6. **Phase freshness across processes** — relaunched wallets re-pay every phase; **P6-A2e** owns it.
7. **`cargo xtask suite <name>` drops all suite-specific flags** (`xtask/src/dispatch.rs` `suite_env`:
   `rest[1..]` is never appended to the script command). `cargo xtask suite mainnet-ro --only new_wallet`
   silently runs the **full** suite (~40 min, live P2P + the full-history watch scan); `--selftest`
   behaves the same. The suite's own header says `--selftest / --dry-run / --only NAME` are *direct
   invocations only* (`sh tools/suites/mainnet-ro.sh …`), which is what the Check line should mean;
   if a gate ever needs `--only` through xtask, `suite_env` must forward `rest[1..]`.

No product code changed in this card; all of the above becomes new cards from these findings.

## Log paths (scratch dir `/home/superinodez/.hermes/profiles/worker-gpu1/cache/scratch/a2p-newwallet/`)

- Suite runs 1–5: `run{1..5}.out` (full externally-timestamped stderr + the section's PASS/FAIL line,
  `"time_ms"`, blocks, peers; per-run data dirs `dir<ts>` inside the file).
- Relaunch-at-tip harness: `relaunch.sh` (the timestamp loop, reusable), outputs under `relaunch/`
  (`fresh.trace`/`fresh.json`, `relaunch.trace`/`relaunch.json`, `*.phases` = TRACE lines stripped).
- Prior-card evidence read (not reproduced): `/home/superinodez/.hermes/profiles/worker-gpu0/cache/scratch/a2n-mainnet/`
  (`runs2.log`, `sync1.trace` = the 358 s case, `sync2_{1,2,3}.trace`).
