# PROGRESS — raptor-lite Phase 0

Last updated: 2026-10-26 ~02:07 EDT (P0-06 DONE; P0-05 re-queued after 128/128 gave-up; orphaned regtest env cleaned)

## TL;DR — resume in 60s
- **gpu0 = P0-02 (GhostRider) still building** — crossbuild done, generating
  `tools/vectors/ghostrider/mainnet_gr.jsonl` mainnet vectors, then tests/commit.
- **P0-06 DONE** (01:51) — the 128-cap re-queue worked. Commit `beece54c` on
  `swarm/p0-06-contract`, G0 PASS, 59 tracked stub bodies. The back-half gate is now
  **P0-05** (regtest env) only.
- **P0-05 re-queued 02:05** after giving up at 128/128 (run 30: the two-run acceptance
  polling ate the budget; env + wiring + first live quorum are all already done and
  persisted in the worktree). Its orphaned live env (runner + 5 daemons,
  `run-1792992965`) was killed by the orchestrator at 02:05. Only the final acceptance
  pair + send-asset check + gate + commit remain — should fit in 128 easily.
- **Iteration cap is 128** on both worker profiles (+ main `delegation`), xhigh;
  main session runs 256. Config is re-read per spawn — no gateway restart needed.
- **Do NOT run `cargo xtask gate workspace`** while a Rust build is active
  (CPU/RAM contention). G1 is already green from P0-01.

## Board snapshot (2026-10-26 ~02:05 EDT, 16 cards)

### Done
- **P0-01** `t_0d2bcbe4` (gpu1) — workspace bootstrap. Merged to `main` as `8e4ae5e`
  (work `4a18021`); G1 gate green (fmt/clippy/tests/doc/deny/deps-check/unsafe-check/
  vectors; regtest skipped until P0-05).
- **P0-03** `t_2ac24def` (gpu1) — `tools/regtest/build-raptoreumd.sh`. Builds & caches
  Raptoreum Core `develop@458a069` to `~/.cache/raptor-lite/`.
  ⚠️ Cosmetic: script's final version-check reported `v2.0.04.01-unk` (exited 1); the
  binary itself is fine. P0-03-R will confirm impact.
- **P0-06** `t_b2bdff12` (gpu1) — contract freeze. Finished 01:51, commit `beece54c`
  on `swarm/p0-06-contract` (single commit, trailer `Card: P0-06`). G0 PASS (fmt,
  clippy -D warnings, tests 40/40, missing_docs, deps-check 13 members/29 allowlist,
  unsafe-check, ignore/todo drift, vectors LOCK, owned files 21 within globs).
  rl-core additionally clippy-clean + 4 tests pass. ADR-0001 written (layering +
  freeze semantics); `docs/spec/P1-CHECKLIST.md` tracks **59** `unimplemented!()`
  bodies (handoff's "63" was off — verified 42 rl-primitives + 17 rl-core::api; by
  card: P1-A1 8, P1-A2 6, P1-B1 15, P1-B2 11, P1-B3 1, P2-A3 1, P2-B4 6, P3-B3 3,
  P3-B4 8). `SecretString = Zeroizing<String>` (zeroize 1.9 has no SecretString; PLAN
  line 651 allows Zeroizing<…>). G0 unimplemented-exception wired for `--card P0-06`
  only (after merge, stubs are the main baseline). Non-owned files (disclosed):
  `xtask/src/{checks,gate}.rs` + `Cargo.lock`. Branch was fast-forwarded
  13fcb4a → dfc8cc00 (main's PROGRESS.md wave-2 commit) before its commit.

### Running (live)
- **P0-02** `t_bf36ef16` (gpu0, run 31) — GhostRider vendor + pow_hash + vectors.
  Vendored Cryptonote C cross-built clean: `crossbuild.log` → "Finished `dev` profile
  in 51.39s, exit=0". Now generating `tools/vectors/ghostrider/mainnet_gr.jsonl`
  (mainnet watch set via `tools/vectors/ghostrider/generate.py`), then tests/commit.
  (Prior attempts hit the 64-cap; hard work is done.)

### Ready (queued)
- **P0-04** `t_5b5c30cc` (gpu0, prio 82) — BLS + ChainLock spike (dash-pkc verify +
  §3.9 quorum selection). Next up on gpu0 after P0-02.
- **P0-05** `t_88ccf901` (gpu1, prio 72) — regtest env. **Re-queued 02:05** after run
  30 gave up at 128/128 (failures=2 → auto-blocked; orchestrator unblocked with a
  resume comment). Worktree complete: `rl_env.py` + xtask wiring written, live quorum
  verified (formed ~11.5s, CL block + IS-locked tx at h=170, 5 nodes). Remaining per
  worker handoff: final acceptance pair (2× `up` <10min + `down`, record both
  durations), `send-asset` vs a **minted** asset (add mint step or prerequisite
  note), `cargo xtask gate card --card P0-05`, one commit "P0-05 regtest env +
  xtask regtest", `kanban_complete` with the two durations.
- **P0-01-R** `t_9720a9b7` (gpu0, 55) — review: workspace bootstrap.
- **P0-03-R** `t_3f348580` (gpu0, 53) — review: build-raptoreumd.sh.
- **P0-06-R** `t_4ee6e4f5` (gpu0, 50) — review: contract freeze.

### Todo (parent-gated — auto-promote when parents hit done)
- **P0-07** `t_67df8a9b` (gpu0, 62) — vector corpus v1; parents **P0-05 AND P0-06**
  (P0-06 now done — waiting on P0-05 only).
- **P0-02-R** `t_24260ecd` (gpu1, 54) — parent P0-02.
- **P0-04-R** `t_da946aaa` (gpu1, 52) — parent P0-04.
- **P0-05-R** `t_486db781` (gpu0, 51) — parent P0-05.
- **P0-07-R** `t_cfb7737e` (gpu1, 49) — parent P0-07.
- **P0-I** `t_cb59d804` (gpu1, 20) — integrate; parents = all 7 `-R` reviews.
- **P0-G** `t_58d994e7` (gpu1, 10) — phase gate G2 → tag `phase-0`; parent P0-I.

## Lane-balance note (why "dispatcher stuck" warnings are expected right now)
All non-P0-05 ready cards are assigned to `worker-gpu0`, which is busy with P0-02.
With `kanban.max_spawn: 2` and per-profile concurrency, gpu1 sits idle until a ready
card exists for its profile — the P0-05 re-queue fills that lane immediately. The
"ready queue non-empty / 0 workers spawned" warning is a false positive whenever
both lanes are occupied OR a lane is starved of ready cards for its profile. Check
`ps` + worktree mtimes before touching anything.

## Config change 2026-10-26 ~01:16 — iteration cap 64 → 128
Why: P0-02 and P0-06 both hit the 64-iteration cap twice. In each case the hard work
was finished but the wrap-up (checklist / gate / commit) didn't fit in the remaining
budget. Bumped for **all** agents to give them more working room.

Changed (backups saved as `<file>.bak.iter128`; all validated as YAML before writing):
- `~/.hermes/profiles/worker-gpu0/config.yaml` — `agent.max_turns` 64→128,
  `delegation.max_iterations` 64→128.
- `~/.hermes/profiles/worker-gpu1/config.yaml` — same.
- `~/.hermes/config.yaml` — `delegation.max_iterations` 64→128
  (`agent.max_turns` left at 256 — it was already above 128; do not cut it down).

How it applies: the worker iteration budget is read from each profile's config **fresh
at every spawn** (`gateway/session_kanban.py` → `_load_gateway_config()` re-reads disk
per run; `managed_worker` uses `policy.max_turns`). So **no gateway restart** is needed
— the next dispatched worker picks up 128 automatically. In-flight runs spawned before
the edit keep their old budget; if they hit it, they auto-requeue and the retry runs
at 128.

## Conventions (for swarm workers)
- Worktrees: `/home/superinodez/src/raptor-lite/.worktrees/<card-slug>`; branch
  `swarm/<card-slug>`. Dispatcher provisions the worktree before spawn — if
  `git worktree add` reports "already exists", that's expected; just continue in it.
- **Origin is the local bare repo `/home/superinodez/git/raptor-lite.git`.
  NEVER push to GitHub.**
- G1 command: `cargo xtask gate workspace` (warm sccache → ~minutes). **Do not run it
  while a Rust build is active** (CPU/RAM contention) — G1 is already green.
- xtask helpers are self-contained (no external crypto/parsing crates); validate
  against truly independent oracles (hashlib, openssl CLI), never a second
  implementation from the same mental model.
- A worker whose run dies mid-card leaves its worktree intact but its spawned
  processes (regtest daemons, build farms) **orphaned**. Orchestrator: `ps aux | grep
  raptoreumd` and kill stale envs before re-queueing; say so in the resume comment so
  the retry worker verifies instead of re-spawning. (Happened on P0-05 run 30,
  2026-10-26 02:05.)

## Resume steps (fresh /new session)
1. **Sanity:** `ps -eo pid,etime,args | grep managed_worker`; `hermes kanban list
   --board raptor-lite`. Expect gpu0=P0-02 running, gpu1=P0-05 running (claimed after
   the 02:05 re-queue).
2. **Let the wave cascade.** Don't hand-run the gate mid-build.
3. **Cascade to watch:** P0-05 done → P0-05-R + P0-07 (its last parent); P0-02 done →
   P0-02-R; P0-04 done → P0-04-R. Reviews then drain on whichever lane frees.
4. **Terminal phase:** once all 7 `-R` reviews are done → **P0-I** (integrate: merge
   all approved `swarm/*` branches) → **P0-G** (G2 gate → tag `phase-0`).
5. Update this file as cards complete and **keep it pushed to the local bare origin**.

## Where to look
- Board card IDs: `~/.hermes/cache/scratch/p0_ids.txt`
- Worker scratch logs: `~/.hermes/profiles/worker-gpu{0,1}/cache/scratch/*.log`
- Gateway / dispatcher log: `~/.hermes/logs/gateway.log` (spawn + gate lines; a
  "dispatcher stuck" warning while both workers are busy is a known false positive —
  see Lane-balance note)
- Config backups: `.../config.yaml.bak.iter128`
