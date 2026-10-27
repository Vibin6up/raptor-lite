# PROGRESS — raptor-lite Phase 0

Last updated: 2026-10-26 ~20:05 EDT (Plan v1.1 on main `bfeaacb6`; P0-07A mainnet corpus
captured + locked; p0-04-node up for P0-04 reuse)

## TL;DR — resume in 60s
- **Plan v1.1 is on main (`bfeaacb6`).** Verified 2026-10-26: mainnet produces NO
  ChainLocks (newest h1,122,354, ~July 2025) and NO InstantSend locks, though
  sporks 2/19 are on. Final = 6 confirmations (all headers through the 6th
  PoW-verified, tip agreed by >=3 peers on >=2 /16s); live CL still finalizes at
  once; ALL post-checkpoint headers GhostRider-verified (no sampling); CL/IS
  "live" only within `CL_LIVE_WINDOW`=24 of tip, else never wait/warn.
  Constants: FINALITY_DEPTH 6, CL_LIVE_WINDOW 24, MIN_TIP_PEERS 3.
- **P0-07A mainnet corpus DONE** (worktree `p0-07-vectors`): 25 vector files
  locked (`cargo xtask vectors lock`/`check` PASS); DGW 200/200 + 2100/2100;
  SML coinbase root re-derived byte-exact (sort = uint256::Compare = LE memcmp);
  clsig/ holds exactly the one historical ChainLock (h1,122,354); isdlock
  vectors are regtest-only. Wire-fix patch `p0-07a-wire-fix.patch` applied
  (5 client bugs in tools/vectors). P0-07B/C queue next.
- **4 of 7 build cards done:** P0-01, P0-03, P0-06, P0-05. Remaining builds: P0-02
  (in flight, gpu0), P0-04, P0-07. Then 7 reviews → P0-I integrate → P0-G gate.
- **gpu0 = P0-02 (GhostRider)** — crossbuild done; generating
  `tools/vectors/ghostrider/mainnet_gr.jsonl` mainnet vectors (slow CPU-bound hash
  work — file still growing at 05:14; being 4h in is normal, don't panic).
- **gpu1 = P0-05-R (review)** — claimed 05:18 after lane rebalance.
- **P0-05 DONE 03:23** (commit `8fa620b1`) — the 02:05 re-queue worked. Acceptance:
  two consecutive `up` runs reached CL block + IS-locked tx in **27.0s / 27.0s**
  (budget 10 min). Root cause of the earlier stalls fixed in-card: `up()` disabled
  mocktime → block time jumped 2021→2026, staling all quorums ~5.7y so nothing could
  IS-lock; now mocktime stays ON + `mine_until_confirmed()`. Asset pipeline
  create→mint→send verified IS-locked & confirmed. Clean `down`, no orphans.
- **P0-06 DONE 01:51** (commit `beece54c`) — G0 PASS, 59 tracked stub bodies in
  P1-CHECKLIST, ADR-0001.
- **Iteration cap is 128** on both worker profiles (+ main `delegation`), xhigh;
  main session runs 256. Config is re-read per spawn — no gateway restart needed.
- **Do NOT run `cargo xtask gate workspace`** while a Rust build is active
  (CPU/RAM contention). G1 is already green from P0-01.

## Board snapshot (2026-10-26 ~05:18 EDT, 16 cards)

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
  `xtask/src/{checks,gate}.rs` + `Cargo.lock`.
- **P0-05** `t_88ccf901` (gpu1) — regtest env + `xtask regtest`. Finished 03:23
  (run 33 — the 02:05 re-queue), commit `8fa620b1` on `swarm/p0-05-regtest-env`
  (trailer `Card: P0-05`). Gate G0 PASS (tools-only: fmt, clippy -D warnings, tests
  8/8, deps-check, unsafe-check, py_compile, vectors LOCK) including its acceptance
  chain `up && down && up && down`. Acceptance durations **27.0s + 27.0s** (CL block
  @170 + IS-locked tx each). Verified `send-asset` against a minted asset (create-
  asset TESTCOIN → mine to Round Voting → mint 100 → send 10; all 3 special txs
  IS-locked & confirmed). Scope notes: `.gitignore` gained `__pycache__/`+`*.pyc`
  (required for any Python card to pass the gate's py_compile step) +
  `.cards/P0-05.accept` added to owns globs.

### Running (live)
- **P0-02** `t_bf36ef16` (gpu0, run 31) — GhostRider vendor + pow_hash + vectors.
  Vendored Cryptonote C cross-built clean: `crossbuild.log` → "Finished `dev` profile
  in 51.39s, exit=0". Now generating `tools/vectors/ghostrider/mainnet_gr.jsonl`
  (mainnet watch set via `tools/vectors/ghostrider/generate.py`; 1686 lines at
  05:14, growing ~2 lines/25s — slow but alive), then tests/commit.
- **P0-05-R** `t_486db781` (gpu1) — review of P0-05, claimed 05:18 after reassign.

### Ready (queued)
- **P0-04** `t_5b5c30cc` (gpu0, prio 82) — BLS + ChainLock spike (dash-pkc verify +
  §3.9 quorum selection). Next up on gpu0 after P0-02.
- **P0-07** `t_67df8a9b` (gpu0, 62) — vector corpus v1. Both parents done
  (P0-05 + P0-06); auto-promoted 03:23.
- **P0-01-R** `t_9720a9b7` (gpu0, 55) — review: workspace bootstrap.
- **P0-03-R** `t_3f348580` (gpu0, 53) — review: build-raptoreumd.sh.
- **P0-06-R** `t_4ee6e4f5` (gpu1, 50) — review: contract freeze. Next on gpu1 after
  P0-05-R.

### Todo (parent-gated — auto-promote when parents hit done)
- **P0-02-R** `t_24260ecd` (gpu1, 54) — parent P0-02 (running).
- **P0-04-R** `t_da946aaa` (gpu1, 52) — parent P0-04.
- **P0-07-R** `t_cfb7737e` (gpu1, 49) — parent P0-07.
- **P0-I** `t_cb59d804` (gpu1, 20) — integrate; parents = all 7 `-R` reviews.
- **P0-G** `t_58d994e7` (gpu1, 10) — phase gate G2 → tag `phase-0`; parent P0-I.

## Lane rebalance 2026-10-26 05:18 (why the long "dispatcher stuck" warning fired)
After P0-05 finished (03:23) every ready card was assigned to `worker-gpu0`, which
was saturated on P0-02's slow vector generation — so gpu1 sat idle ~2h and the
dispatcher logged "ready queue non-empty / 0 workers spawned" every tick (up to
1119 ticks, 05:15). Not a dispatcher fault: per-profile concurrency is 1 and there
were simply no ready cards for worker-gpu1. Fixed by moving two review cards off
the hot lane (reviews of finished work have no lane affinity):

```
export HERMES_KANBAN_BOARD=raptor-lite   # CLI has no --board flag; board comes from env
hermes kanban reassign t_486db781 worker-gpu1 --reason "lane rebalance"   # P0-05-R
hermes kanban reassign t_4ee6e4f5 worker-gpu1 --reason "lane rebalance"   # P0-06-R
```

Dispatcher claimed P0-05-R on the next tick (spawned=1 at 05:18:11). **Rule of
thumb:** when one lane idles while the other is in a long slow phase, check
`hermes kanban list --status ready` — if the ready queue is all one profile's,
reassign a profile-independent card (a review is the natural pick) to the idle
lane before suspecting the dispatcher.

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
- CLI kanban commands need `HERMES_KANBAN_BOARD=raptor-lite` in env (no `--board`
  flag); `reassign <task> <profile>` moves a ready card between lanes.

## Resume steps (fresh /new session)
1. **Sanity:** `ps -eo pid,etime,args | grep managed_worker` (expect 2 alive);
   `hermes kanban list` with `HERMES_KANBAN_BOARD=raptor-lite`. Expect
   gpu0=P0-02 (vectors), gpu1=reviews draining.
2. **Let the wave cascade.** Don't hand-run the gate mid-build.
3. **Cascade to watch:** P0-02 done → P0-02-R (gpu1) + P0-04 (gpu0); P0-04 done →
   P0-04-R + P0-07 (gpu0); P0-07 done → P0-07-R. Reviews finish on whichever lane
   frees first.
4. **If a lane idles again** while the other is in a long phase: apply the lane
   rebalance above (reassign a review card from the hot lane's profile to the idle
   lane) before assuming the dispatcher is broken.
5. **Terminal phase:** once all 7 `-R` reviews are done → **P0-I** (integrate: merge
   all approved `swarm/*` branches) → **P0-G** (G2 gate → tag `phase-0`).
6. Update this file as cards complete and **keep it pushed to the local bare origin**.

## Where to look
- Board card IDs: `~/.hermes/cache/scratch/p0_ids.txt`
- Worker scratch logs: `~/.hermes/profiles/worker-gpu{0,1}/cache/scratch/*.log`
  (gpu0: `crossbuild.log`, `gen.log`)
- Gateway / dispatcher log: `~/.hermes/logs/gateway.log` (spawn + gate lines)
- Config backups: `.../config.yaml.bak.iter128`
