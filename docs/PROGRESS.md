# PROGRESS — raptor-lite Phase 0

Last updated: 2026-10-26 ~01:16 EDT (wave-2 in flight; 128-iter cap applied)

## TL;DR — resume in 60s
- **Two GPUs actively building.** gpu0 = P0-02 (GhostRider), gpu1 = P0-05 (live regtest).
- **P0-01 & P0-03 DONE.** **P0-06 BLOCKED** — it gave up after hitting the old 64-iter
  cap twice; it is ~99% done (everything compiles/tests/documented) and was **re-queued
  this session** to retry under the new 128 cap.
- **Iteration cap bumped 64 → 128** on both worker profiles (+ main `delegation`), so
  every *new* worker spawn gets 128. No gateway restart needed (config is re-read per
  spawn). The two in-flight runs were spawned before the edit and may still be on 64 —
  if they hit the cap they auto-requeue and retry at 128.
- **Do NOT run `cargo xtask gate workspace`** while the two Rust builds are active
  (CPU/RAM contention). G1 is already green from P0-01.
- P0-06 is the **gate for the back half** (P0-07 → P0-I integrate → P0-G tag). Full
  board snapshot + resume steps below.

## Board snapshot (2026-10-26 ~01:15 EDT, 16 cards)

### Done
- **P0-01** `t_0d2bcbe4` (gpu1) — workspace bootstrap. Merged to `main` as `8e4ae5e`
  (work `4a18021`); G1 gate green (fmt/clippy/tests/doc/deny/deps-check/unsafe-check/
  vectors; regtest skipped until P0-05).
- **P0-03** `t_2ac24def` (gpu1) — `tools/regtest/build-raptoreumd.sh`. Builds & caches
  Raptoreum Core `develop@458a069` to `~/.cache/raptor-lite/`.
  ⚠️ Cosmetic: script's final version-check reported `v2.0.04.01-unk` (exited 1); the
  binary itself is fine. P0-03-R will confirm impact.

### Running (live)
- **P0-02** `t_bf36ef16` (gpu0, run 31) — GhostRider vendor + pow_hash + vectors.
  Vendored Cryptonote C cross-built clean: `crossbuild.log` → "Finished `dev` profile
  in 51.39s, exit=0". Now on vectors/tests/commit. (Prior attempts hit the 64-cap;
  hard work is done.)
- **P0-05** `t_88ccf901` (gpu1, run 30) — regtest env (`rl_env.py` + `xtask regtest`).
  **Live probe PASSED**: quorum formed (h=150), chainlocked block + is-locked tx at
  h=170, 5 nodes alive, "Tests successful". Finalizing env + xtask + commit.

### Ready (queued, waiting for a worker slot)
- **P0-04** `t_5b5c30cc` (gpu0, prio 82) — BLS + ChainLock spike (dash-pkc verify +
  §3.9 quorum selection).
- **P0-01-R** `t_9720a9b7` (gpu0, 55) — review: workspace bootstrap.
- **P0-03-R** `t_3f348580` (gpu0, 53) — review: build-raptoreumd.sh.

### Blocked
- **P0-06** `t_b2bdff12` (gpu1, prio 81) — contract freeze (`rl-primitives` core +
  `rl-core` api + ADR-0001). **GAVE UP** after 2× 64-cap timeouts (runs 25 & 27).
  Worker's own note: everything compiles/tests/documented; only the `P1-CHECKLIST.md`
  (63 `unimplemented!()` bodies: 46 primitives + 17 api), a `cargo fmt` pass,
  `cargo xtask gate card --crate rl-primitives --card P0-06`, and the commit remain.
  **Re-queued this session** → gpu1 picks it up after P0-05 (prio 81) at 128.
  ⚠️ Gates P0-06-R and P0-07 → P0-I → P0-G.
  Scope note from worker: realized PLAN §4.7's `SecretString` as
  `pub type SecretString = Zeroizing<String>` (zeroize 1.9 has no `SecretString`;
  `zeroize_string` is separate). Non-owned files touched: `xtask/src/{checks,gate}.rs`
  (the G0 unimplemented-exception wiring P0-01 left unwired) + `Cargo.lock`.

### Todo (parent-gated — auto-promote when parents hit done)
- **P0-02-R** `t_24260ecd` (gpu1, 54) — parent P0-02.
- **P0-04-R** `t_da946aaa` (gpu1, 52) — parent P0-04.
- **P0-05-R** `t_486db781` (gpu0, 51) — parent P0-05.
- **P0-06-R** `t_4ee6e4f5` (gpu0, 50) — parent P0-06.
- **P0-07** `t_67df8a9b` (gpu0, 62) — vector corpus v1; parents **P0-05 AND P0-06**.
- **P0-07-R** `t_cfb7737e` (gpu1, 49) — parent P0-07.
- **P0-I** `t_cb59d804` (gpu1, 20) — integrate; parents = all 7 `-R` reviews.
- **P0-G** `t_58d994e7` (gpu1, 10) — phase gate G2 → tag `phase-0`; parent P0-I.

## Config change THIS session — iteration cap 64 → 128
Why: P0-02 and P0-06 both hit the 64-iteration cap twice. In each case the hard work
was finished but the wrap-up (checklist / gate / commit) didn't fit in the remaining
budget. Bumped for **all** agents to give them more working room.

Changed (backups saved as `<file>.bak.iter128`; all validated as YAML before writing):
- `~/.hermes/profiles/worker-gpu0/config.yaml` — `agent.max_turns` 64→128,
  `delegation.max_iterations` 64→128.
- `~/.hermes/profiles/worker-gpu1/config.yaml` — `agent.max_turns` 64→128,
  `delegation.max_iterations` 64→128.
- `~/.hermes/config.yaml` — `delegation.max_iterations` 64→128
  (`agent.max_turns` left at 256 — it was already above 128; do not cut it down).

How it applies: the worker iteration budget is read from each profile's config **fresh
at every spawn** (`gateway/session_kanban.py` → `_load_gateway_config()` re-reads disk
per run; `managed_worker` uses `policy.max_turns`). So **no gateway restart** is needed —
the next dispatched worker picks up 128 automatically. The two in-flight runs (P0-02,
P0-05) were spawned before the edit; if either hits the old 64 it auto-requeues and the
retry runs at 128.

## Conventions (for swarm workers)
- Worktrees: `/home/superinodez/src/raptor-lite/.worktrees/<card-slug>`; branch
  `swarm/<card-slug>`. Dispatcher provisions the worktree before spawn — if
  `git worktree add` reports "already exists", that's expected; just continue in it.
- **Origin is the local bare repo `/home/superinodez/git/raptor-lite.git`.
  NEVER push to GitHub.**
- G1 command: `cargo xtask gate workspace` (warm sccache → ~minutes). **Do not run it
  while the two Rust builds are active** (CPU/RAM contention) — G1 is already green.
- xtask helpers are self-contained (no external crypto/parsing crates); validate against
  truly independent oracles (hashlib, openssl CLI), never a second implementation from
  the same mental model.

## Resume steps (fresh /new session)
1. **Sanity:** `ps -eo pid,etime,args | grep managed_worker` (expect 2 alive);
   `hermes kanban list --board raptor-lite` (or the `kanban_list` tool). Expect
   gpu0=P0-02 and gpu1=P0-05 running, P0-06 in `ready` (just re-queued).
2. **P0-06** `t_b2bdff12` was re-queued to `ready` this session; gpu1 claims it after
   P0-05 (prio 81) and should finish it at 128 (only wrap-up remains). If it sits in
   `ready` but is never claimed (dispatcher's per-task failure counter may be at its
   2-attempt limit), re-run `hermes kanban unblock t_b2bdff12` and/or check the
   dispatcher retry limit in `config.yaml`.
3. **Let the wave cascade.** Don't hand-run the gate mid-build.
4. **Cascade to watch:** P0-06 done → unlocks P0-07 + P0-06-R; P0-05 done → P0-05-R;
   P0-02/P0-04 done → their -R reviews; P0-07 done → P0-07-R.
5. **Terminal phase:** once all 7 `-R` reviews are done → **P0-I** (integrate: merge all
   approved `swarm/*` branches) → **P0-G** (G2 gate → tag `phase-0`).
6. Update this file as cards complete and **keep it pushed to the local bare origin**.

## Where to look
- Board card IDs: `~/.hermes/cache/scratch/p0_ids.txt`
- Worker scratch logs: `~/.hermes/profiles/worker-gpu{0,1}/cache/scratch/*.log`
  (gpu0 newest = `crossbuild.log`; gpu1 newest = `probe.log`)
- Gateway / dispatcher log: `~/.hermes/logs/gateway.log` (spawn + gate lines; a
  "dispatcher stuck" warning while both workers are busy is a known false positive)
- Config backups from this session: `.../config.yaml.bak.iter128`
