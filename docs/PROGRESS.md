# PROGRESS — raptor-lite Phase 0

Last updated: 2026-10-26 ~08:40 EDT (P0-02 DONE; P0-07 running; both first-round reviews came back **changes-requested** with real findings — fix cards created; P0-04 re-queued with handoff)

## TL;DR — resume in 60s
- **5 of 7 build cards done:** P0-01, P0-02 (`8c8b0d7b`, 07:00), P0-03, P0-05 (`8fa620b1`),
  P0-06 (`beece54c`, rebased to `c5a71c01` by its reviewer). Remaining builds: **P0-07**
  (running on gpu0) and **P0-04** (re-queued ready, prio 82 — next on gpu0 after P0-07).
- **gpu0 = P0-07** (vector corpus v1, since 08:05) — it spawned a mainnet-probe
  `raptoreumd` (port 10226, rpcuser=probe/probe, datadir ~/.cache/raptor-lite/mainnet-probe)
  that is still syncing mainnet. That's its live data source — **do not kill it**;
  P0-04's handoff tells it it may reuse it read-only once synced.
- **gpu1 = fix cards** — P0-05-F (`t_bbaf5add`) + P0-06-F (`t_2fb1109e`) ready; gpu1 will
  drain them, then P0-05-R2/P0-06-R2 re-reviews promote (parent-gated, reviewer gpu0).
- **The reviews earned their keep:** P0-05-R found 4 real bugs in rl_env.py (incl. the
  asset pipeline claim being non-reproducible — see below). P0-06-R found `network.rs`
  froze **Bitcoin-default** consensus params (prefixes/ports/subsidy/max-money all wrong) —
  contract sign-off withheld until fixed.
- **Iteration cap is 128** on both worker profiles (+ main `delegation`), xhigh; main
  session runs 256. Config is re-read per spawn — no gateway restart needed.
- **Do NOT run `cargo xtask gate workspace`** while a Rust build is active (CPU/RAM
  contention). G1 is already green from P0-01.

## Review findings (authoritative — fix cards reference these)

### P0-05-R (`t_486db781`) → changes-requested, 4 verified findings (comment id 23)
- **F1**: `regtest-env.json` `sporks_enabled` is INVERTED — `rl_env.py` tests `v != 0`;
  Core semantics: spork active iff `value < GetAdjustedTime()` (0 = always on).
- **F2**: `mocktime` verb — (a) bases on wall clock because this fork's
  `getblockchaininfo` has NO `"time"` key (use `getblock` tip time); (b) multiplies by
  1000 — `setmocktime` takes SECONDS.
- **F3**: `e2e`/`fund` IS-wait structurally unsatisfiable with mocktime ON — poll runs
  on wall clock, quorum IS-signing on the mocked clock (Core's own pattern: bump
  mocktime 3s per poll; proven: same tx locks in 0.5s with bumps vs never without).
- **F4**: `create/mint/send-asset` deterministically fail after a plain `up` —
  `ensure_assets_ready` batch-mines 170→830 without advancing mock clock → no DKG
  session completes → quorum stale → special txs never IS-lock. **This contradicts the
  P0-05 acceptance claim** ("full pipeline IS-locked & confirmed") — not reproducible
  on `8fa620b1` via the documented verb flow. P0-05 is technically "done" but NOT
  shippable until P0-05-F lands.
- Reviewer's failing suite staged in worktree: `tools/regtest/test_rl_env_review.py`
  (uncommitted; P0-05-F commits it alongside fixes).

### P0-06-R (`t_4ee6e4f5`) → changes-requested, contract sign-off WITHHELD (comment id 24)
- **F1 (blocker)**: `crates/rl-primitives/src/network.rs` freezes Bitcoin defaults.
  Correct values (spec 01-networks.md + Core develop@458a069): mainnet P2PKH **60** /
  P2SH **16**; regtest P2PKH **140** / P2SH **19**; P2P ports **10226 / 19899**;
  regtest block time **120**; halving **210240 / 150**; initial subsidy **5000 RTM**;
  max money **21M coins**. 9 failing tests staged in
  `crates/rl-primitives/tests/spec01_network_values.rs` (0 passed / 9 failed).
  Module's own `*_per_spec` unit tests codify the wrong values — correct, don't delete.
- **F2 (blocker)**: mainnet block time 60 (code, matches Core) vs spec's 120 → rule 11
  needs an ERRATA entry + spec 01 update in the same commit.
- **F3**: spec-01 constants missing from the frozen module — magic bytes, genesis
  hashes + merkle root, BIP44 coin types (200/1), xpub/xprv prefixes, LLMQ types,
  spork address, DNS seeds. Without them lanes A/B hardcode their own copies.
- Verified clean: api.rs §4.7 verbatim (17/17 + adversarial pass), stub audit 59/59
  tracked, §4.3 layering (rl-primitives zero deps), G0 green post-rebase.
- Reviewer rebased the branch `beece54c` → **`c5a71c01`** (2 doc-only main commits made
  the 2-dot diff flag PROGRESS.md); P0-06-F builds from `c5a71c01`, no re-rebase.

### P0-02-R (`t_24260ecd`) → CLEAN 07:15, approved `8c8b0d7b`
G0 gate green; all 81 vendored GhostRider files byte-identical to Core@458a069;
build.rs mirrors contrib/ghostrider-py/setup.py exactly.

## Board snapshot (2026-10-26 ~08:40 EDT, 20 cards)

### Done (6 builds + 1 review)
- **P0-01** `t_0d2bcbe4` — workspace bootstrap; merged to `main` as `8e4ae5e`; G1 green.
- **P0-02** `t_bf36ef16` — GhostRider vendor + pow_hash + mainnet vectors. DONE 07:00,
  commit `8c8b0d7b` (2,202 real mainnet vectors verified; pow_hash matches).
- **P0-03** `t_2ac24def` — build-raptoreumd.sh; Core develop@458a069 cached.
- **P0-05** `t_88ccf901` — regtest env + xtask regtest; `8fa620b1`; acceptance 27.0s×2 —
  **but P0-05-R found F1–F4; treat as pending P0-05-F.**
- **P0-06** `t_b2bdff12` — contract freeze; `beece54c`→`c5a71c01` — **pending P0-06-F
  + P0-06-R2 sign-off.**
- **P0-02-R** `t_24260ecd` — review CLEAN 07:15 (`8c8b0d7b` approved).

### Running
- **P0-07** `t_67df8a9b` (gpu0, since 08:05) — vector corpus v1; mainnet-probe node
  syncing (port 10226). Don't touch the probe node.

### Ready (queued)
- **P0-04** `t_5b5c30cc` (gpu0, prio 82) — BLS + ChainLock spike. Re-queued 08:40 after
  runs 26+36 gave up (64-cap, then 128-cap); artifacts STAGED uncommitted in the
  worktree (hash.rs w/ dash-num, capture_p2p.py, ADR-0003, lib.rs/Cargo.toml mods).
  Handoff comment 26: verify staged work first, do NOT re-implement, timebox network
  waits (~10 min cap — internet was flaky overnight, back up now), may reuse P0-07's
  probe node read-only once synced.
- **P0-05-F** `t_bbaf5add` (gpu1, 65) — fix F1–F4 (body has full spec).
- **P0-06-F** `t_2fb1109e` (gpu1, 64) — fix F1–F3 (body has full spec).
- **P0-01-R** `t_9720a9b7` (gpu0, 55) — review: workspace bootstrap.
- **P0-03-R** `t_3f348580` (gpu0, 53) — review: build-raptoreumd.sh.

### Todo (parent-gated — auto-promote when parents hit done)
- **P0-05-R2** `t_f30dffc4` (gpu0, 57) — re-review P0-05-F; gated by `t_bbaf5add`.
- **P0-06-R2** `t_f6ef02eb` (gpu0, 56) — re-review P0-06-F; gated by `t_2fb1109e`.
- **P0-04-R** `t_da946aaa` (gpu1, 52) — parent P0-04.
- **P0-07-R** `t_cfb7737e` (gpu1, 49) — parent P0-07.
- **P0-I** `t_cb59d804` (gpu1, 20) — integrate; parents = ALL `-R` reviews (now incl.
  the -R2 re-reviews: add edges manually if the original P0-I parents don't cover them).
- **P0-G** `t_58d994e7` (gpu1, 10) — phase gate G2 → tag `phase-0`; parent P0-I.

## Lane state & dispatcher warnings
- "dispatcher stuck: ready queue non-empty / 0 workers spawned" = **lane starvation,
  not a fault**: per-profile concurrency is 1; if one lane is in a long slow phase
  (e.g. P0-02's 4h vector generation) and every ready card belongs to that profile,
  the other lane idles and the warning fires (saw up to 1089+ ticks). Diagnosis:
  `hermes kanban list --status ready` — if all ready cards are one profile's,
  reassign a profile-independent card (a review is the natural pick) to the idle lane:
  ```
  export HERMES_KANBAN_BOARD=raptor-lite   # CLI has no --board flag; board comes from env
  hermes kanban reassign <task_id> worker-gpu1 --reason "lane rebalance"
  ```
  Applied 05:18 (P0-05-R/P0-06-R → gpu1). Current balance (08:40): gpu0 = P0-07 then
  P0-04(82) > P0-01-R(55) > P0-03-R(53) > P0-05-R2(57)/P0-06-R2(56) when promoted;
  gpu1 = P0-05-F(65) > P0-06-F(64) > P0-04-R(52) > P0-07-R(49). No reassignment needed.

## Config change 2026-10-26 ~01:16 — iteration cap 64 → 128
Why: P0-02 and P0-06 both hit the 64-iteration cap twice; wrap-up didn't fit. Bumped
for all agents (backups `config.yaml.bak.iter128`; validated YAML):
`agent.max_turns` 64→128 + `delegation.max_iterations` 64→128 in both worker profiles;
main `delegation.max_iterations` 64→128 (main `agent.max_turns` left at 256).
Budget is re-read at every spawn — no gateway restart. In-flight runs keep old budget.

## Conventions (for swarm workers)
- Worktrees: `/home/superinodez/src/raptor-lite/.worktrees/<card-slug>`; branch
  `swarm/<card-slug>`. Dispatcher provisions before spawn — "already exists" is fine.
- **Origin is the local bare repo `/home/superinodez/git/raptor-lite.git`.
  NEVER push to GitHub.**
- G1 command: `cargo xtask gate workspace` (warm sccache → ~minutes). Do not run while
  a Rust build is active — G1 is already green.
- xtask helpers are self-contained (no external crypto/parsing crates); validate
  against truly independent oracles (hashlib, openssl CLI).
- A worker whose run dies mid-card leaves its worktree intact but spawned processes
  orphaned. Orchestrator: `ps aux | grep raptoreumd` before re-queueing; say so in the
  resume comment. (Happened on P0-05 run 30.) **Known-live exception right now:**
  P0-07's mainnet-probe node (port 10226, pid chain under the gpu0 managed_worker) —
  owned by a RUNNING worker, not an orphan.
- CLI kanban commands need `HERMES_KANBAN_BOARD=raptor-lite` in env (no `--board`
  flag); `reassign <task> <profile>` moves a ready card between lanes.
- Review verdicts: Clean → `kanban_complete` {approved:true}. Problems → failing tests
  + comment + `kanban_block` changes-requested → orchestrator spawns fix card for the
  ORIGINAL builder + fresh re-review (max 2 fix rounds, then human).

## Resume steps (fresh /new session)
1. **Sanity:** `ps -eo pid,etime,args | grep managed_worker` (expect ≥1 alive —
   exactly how many lanes have work); `hermes kanban list` with
   `HERMES_KANBAN_BOARD=raptor-lite`. Expect gpu0=P0-07, gpu1=fix cards.
2. **Let the wave cascade.** Don't hand-run the gate mid-build.
3. **Cascade to watch:** P0-07 done → P0-04 (gpu0) + P0-07-R (gpu1); P0-05-F done →
   P0-05-R2 (gpu0); P0-06-F done → P0-06-R2 (gpu0); P0-04 done → P0-04-R (gpu1);
   P0-01-R/P0-03-R drain on gpu0 behind P0-04. All -R done → P0-I (check its parent
   edges cover the -R2 cards) → P0-G.
4. **If a lane idles again** while the other is in a long phase: lane rebalance above.
5. **If P0-04 gives up a 3rd time** (128-cap): its long pole is the live mainnet clsig
   capture — check `tools/vectors/clsig/` for partial outputs, extend the handoff with
   what's actually remaining, consider splitting capture from implementation.
6. Update this file as cards complete and **keep it pushed to the local bare origin**.

## Where to look
- Board card IDs: `~/.hermes/cache/scratch/p0_ids.txt`
- Worker scratch logs: `~/.hermes/profiles/worker-gpu{0,1}/cache/scratch/*.log`
- Gateway / dispatcher log: `~/.hermes/logs/gateway.log` (spawn + gate lines)
- Config backups: `.../config.yaml.bak.iter128`
