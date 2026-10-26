# PROGRESS — raptor-lite Phase 0

Last updated: 2026-10-26 ~09:22 EDT (P0-06-F **DONE** `ec57107d` — F1–F3 fixed, 9/9 spec-01 tests pass; P0-06-R2 promoted to ready; both lanes busy: gpu0=P0-04 (run 40), gpu1=P0-01-R (run 42))

## TL;DR — resume in 60s
- **Builds:** P0-01, P0-02 (`8c8b0d7b`), P0-03, P0-05 (`8fa620b1` + fix `cceb9c42`),
  P0-06 (`c5a71c01` + fix `ec57107d`) all land. Remaining build work: **P0-04**
  (running gpu0, run 40) and the **P0-07 split** (A/B/C, queued gpu0 behind P0-04).
- **P0-07 finished its run ON CONTRACT, it did not fail:** worker committed the green
  portion (`6c675ffa`: `tools/vectors/p2p_capture.py` self-tested + `ghostrider/` copied
  from P0-02 + `LOCK.sha256`, `vectors check` PASS) then `kanban_block needs-split` per
  the card's DoD, leaving a full runbook (peer list, RTM ban mechanics, scratch paths)
  in the card comment. Orchestrator split per contract → **P0-07A** `t_ba4f801b` (70,
  ready) → **P0-07B** `t_18b1ea1a` (69, gated) → **P0-07C** `t_7e51c6ce` (68, gated);
  all gpu0, same worktree (sequential — shared `test-vectors/**` globs).
- **The P0-07 mainnet-probe node is DEAD (killed 09:10):** stuck at 0 blocks/0 peers
  after RTM's 120-min IP-ban wave (malformed-version misbehavior in early runs), RPC
  unresponsive. It was never going to sync; direct P2P capture (p2p_capture.py →
  validated peer list) does not need it. P0-04's handoff line "may reuse probe
  read-only" is now moot — its capture tool does direct P2P.
- **Lane balance (09:22):** gpu0 = P0-04 (running) then P0-07A → B → C → P0-05-R2(57)
  → P0-06-R2(56) → P0-03-R(53). gpu1 = P0-01-R (running, reassigned 09:08) →
  P0-04-R(52, when P0-04 done) → P0-07-R(49, when umbrella closed). gpu1 may sit
  briefly after P0-01-R if P0-04 outlasts it — that's the corpus chain's shape, not
  starvation; do NOT move the -R2 re-reviews off gpu0 (fix cards ran on gpu1;
  cross-review independence).
- **Iteration cap is 128** on both worker profiles, xhigh; main session 256. Re-read
  per spawn — no gateway restart.
- **Do NOT run `cargo xtask gate workspace`** while a Rust build is active. G1 already
  green from P0-01; cards use `cargo xtask gate card --card <id>`.

## Review findings (authoritative — fix cards reference these)

### P0-05-R (`t_486db781`) → changes-requested, 4 verified findings (comment id 23)
- **F1**: `regtest-env.json` `sporks_enabled` is INVERTED — `rl_env.py` tests `v != 0`;
  Core semantics: spork active iff `value < GetAdjustedTime()` (0 = always on).
- **F2**: `mocktime` verb — (a) bases on wall clock (fork's `getblockchaininfo` has NO
  `"time"` key — use `getblock` tip time); (b) multiplies by 1000 — `setmocktime` takes
  SECONDS.
- **F3**: `e2e`/`fund` IS-wait structurally unsatisfiable with mocktime ON — poll runs
  on wall clock, quorum IS-signing on the mocked clock (fix: bump mocktime per poll).
- **F4**: `create/mint/send-asset` deterministically fail after a plain `up` — no DKG
  completes → special txs never IS-lock. Contradicted the P0-05 acceptance claim.
- **RESOLVED by P0-05-F (`cceb9c42`)** — all four fixed, reviewer's failing suite
  (`tools/regtest/test_rl_env_review.py`) committed alongside. Branch rebased onto
  main (base now `5c0c2f98`). Awaiting P0-05-R2 re-review (`t_f30dffc4`, ready, gpu0).

### P0-06-R (`t_4ee6e4f5`) → changes-requested, contract sign-off WITHHELD (comment id 24)
- **F1 (blocker)**: `network.rs` froze Bitcoin-default params. Correct: mainnet P2PKH
  **60**/P2SH **16**; regtest P2PKH **140**/P2SH **19**; P2P ports **10226/19899**;
  regtest block time **120**; halving **210240/150**; subsidy **5000 RTM**; max money
  **21M**. 9 failing tests staged (`crates/rl-primitives/tests/spec01_network_values.rs`).
- **F2 (blocker)**: mainnet block time 60 (code/Core) vs spec 120 → ERRATA + spec update
  in same commit.
- **F3**: spec-01 constants missing from frozen module (magic bytes, genesis hashes,
  BIP44 coin types 200/1, xpub/xprv prefixes, LLMQ types, spork address, DNS seeds).
- **RESOLVED by P0-06-F (`ec57107d`)** — all nine params corrected to spec-01/Core@458a069
  values (reviewer's 9 staged tests now pass), ERRATA + spec-01 update, constants
  added. Awaiting P0-06-R2 re-review (`t_f6ef02eb`, ready, gpu0).

### P0-02-R (`t_24260ecd`) → CLEAN 07:15, approved `8c8b0d7b`
All 81 vendored GhostRider files byte-identical to Core@458a069; G0 green.

## P0-07 runbook (from the 09:02 checkpoint comment — embedded in split cards, kept here)
- **Peers (port 10226, handshake-verified):** `192.210.140.11`, `151.244.85.183`,
  `139.99.201.216`, `143.20.33.28` (Core 2.0.3.1), `193.181.35.196` (2.0.3.0).
  Tip was ~1459221 at 09:00 — re-probe first.
- **BAN MECHANICS (cost hours):** malformed `version` → `Misbehaving(+100)` → 120-min
  IP ban. Max 1 fresh conn/peer/few-minutes; REUSE one persistent conn per peer; never
  tight-loop reconnects. p2p_capture.py sends correct 26-byte CAddress version;
  handshake parser reads subver at byte 80 (both fixed).
- **Scratch (worker-gpu0 profile):** `~/.hermes/profiles/worker-gpu0/cache/scratch/` —
  `test_p2pc.py` (self-test exit 0), `raw_probe.py`, `trace_pc.py`, `map_peers.py`,
  `peermap.log`.
- watch.json routes: explorer has NO address-tx-list endpoint; Blockchair doesn't
  support RTM. Use GitHub-API `contents` to find but-electrumx `raptoreum.cfg`, or
  block-window scan (MN payment interval in `src/chainparams.cpp`, reference
  `~/.cache/raptor-lite/raptoreum-src` @ develop@458a069).
- **Umbrella close:** when P0-07C lands, mark `t_67df8a9b` done (summary: completed via
  split A/B/C) → P0-07-R auto-promotes on gpu1 to review the whole corpus.

## Board snapshot (2026-10-26 ~09:22 EDT, 23 cards)

### Done (8)
- **P0-01** `t_0d2bcbe4` — bootstrap; on `main` as `8e4ae5e`; G1 green.
- **P0-02** `t_bf36ef16` — `8c8b0d7b` (07:00); 2,202 mainnet vectors.
- **P0-03** `t_2ac24def` — build-raptoreumd.sh; Core@458a069 cached.
- **P0-05** `t_88ccf901` — `8fa620b1`; acceptance 27.0s×2 (claim voided by review →
  fixed, see below).
- **P0-05-F** `t_bbaf5add` — **DONE 09:03**, `cceb9c42`; F1–F4 fixed + reviewer suite
  committed; branch rebased (base `5c0c2f98`).
- **P0-06** `t_b2bdff12` — `beece54c`→`c5a71c01` — pending P0-06-R2 sign-off.
- **P0-06-F** `t_2fb1109e` — **DONE 09:17**, `ec57107d`; F1–F3 fixed, 9/9
  spec01_network_values PASS, ERRATA + spec-01 updated, constants added.
- **P0-02-R** `t_24260ecd` — review CLEAN.

### Running (2)
- **P0-04** `t_5b5c30cc` (gpu0, run 40, since ~09:02) — BLS + ChainLock spike; staged
  artifacts + handoff comment 26 (verify-first, timeboxed network waits).
- **P0-01-R** `t_9720a9b7` (gpu1, run 42, since ~09:18) — review: workspace bootstrap
  (reassigned 09:08).

### Ready (5)
- **P0-07A** `t_ba4f801b` (gpu0, 70) — mainnet P2P sets; next after P0-04.
- **P0-05-R2** `t_f30dffc4` (gpu0, 57) — re-review of `cceb9c42`.
- **P0-06-R2** `t_f6ef02eb` (gpu0, 56) — re-review of `ec57107d`.
- **P0-03-R** `t_3f348580` (gpu0, 53) — review: build-raptoreumd.sh.

### Todo — parent-gated (6)
- **P0-07B** `t_18b1ea1a` (69) ← P0-07A. **P0-07C** `t_7e51c6ce` (68) ← P0-07B.
- **P0-04-R** `t_da946aaa` (52) ← P0-04.
- **P0-07-R** `t_cfb7737e` (49) ← umbrella `t_67df8a9b`.
- **P0-I** `t_cb59d804` (20) ← all -R reviews. **P0-G** `t_58d994e7` (10) ← P0-I.

### Blocked (3) — all expected, none stalled
- **P0-07 umbrella** `t_67df8a9b` — `needs-split`; splits A/B/C in flight.
- **P0-05-R** `t_486db781` / **P0-06-R** `t_4ee6e4f5` — first-round verdicts recorded;
  stay blocked while fix cycles run. **Manual close when the matching -R2 passes**
  (P0-05-R2 → close t_486db781; P0-06-R2 → close t_4ee6e4f5) — P0-I is parent-gated
  on both, so they MUST be closed before integration. Also add P0-I parent edges to
  the -R2 cards before P0-I promotes (kanban_link).

## Lane state & dispatcher warnings
- "dispatcher stuck: ready queue non-empty / 0 workers spawned" = **lane starvation,
  not a fault**: per-profile concurrency is 1. Diagnose: `hermes kanban list --status
  ready` — if all ready cards are one profile's, reassign a review (no lane affinity):
  ```
  export HERMES_KANBAN_BOARD=raptor-lite   # CLI has no --board flag
  hermes kanban reassign <task_id> worker-gpu1 --reason "lane rebalance"
  ```
  Applied 05:18 (P0-05-R/P0-06-R → gpu1) and 09:08 (P0-01-R → gpu1). Exception:
  -R2 re-reviews stay on the lane OPPOSITE their fix card (cross-review) — never
  rebalance them toward the fixer.

## Config change 2026-10-26 ~01:16 — iteration cap 64 → 128
Both worker profiles + main delegation at 128 (backups `config.yaml.bak.iter128`);
main `agent.max_turns` stays 256. Budget re-read per spawn; in-flight runs keep old
budget.

## Conventions (for swarm workers)
- Worktrees: `/home/superinodez/src/raptor-lite/.worktrees/<card-slug>`; branch
  `swarm/<card-slug>`. Dispatcher provisions before spawn — "already exists" is fine.
- **Origin is the local bare repo `/home/superinodez/git/raptor-lite.git`.
  NEVER push to GitHub.**
- xtask helpers self-contained (no external crypto/parsing crates); validate against
  independent oracles (hashlib, openssl CLI).
- A worker whose run dies mid-card leaves orphaned processes. Orchestrator:
  `ps aux | grep raptoreumd` before re-queueing.  (Happened on P0-05 run 30.) As of
  09:22: **zero** raptoreumd processes running.
- CLI kanban commands need `HERMES_KANBAN_BOARD=raptor-lite` (no `--board` flag);
  `reassign <task> <profile>` moves a ready card between lanes.
- Review verdicts: Clean → `kanban_complete` {approved:true}. Problems → failing tests
  + comment + `kanban_block` changes-requested → orchestrator spawns fix card + fresh
  re-review (max 2 fix rounds, then human). Re-reviews cross-assigned (fix on gpu1 →
  re-review on gpu0) for independent verification.

## Resume steps (fresh /new session)
1. **Sanity:** `ps -eo pid,etime,args | grep managed_worker` (expect 2: P0-04 gpu0,
   P0-01-R gpu1); `hermes kanban list` with `HERMES_KANBAN_BOARD=raptor-lite`.
2. **Let the wave cascade.** Expected order: gpu0 = P0-04 → P0-07A → B → C → P0-05-R2
   → P0-06-R2 → P0-03-R; gpu1 = P0-01-R → P0-04-R → P0-07-R.
3. **Manual closes:** P0-05-R2 clean → close `t_486db781`; P0-06-R2 clean → close
   `t_4ee6e4f5`; P0-07C done → close umbrella `t_67df8a9b`. Before P0-I promotes:
   `kanban_link` P0-I (child `t_cb59d804`) to `t_f30dffc4` + `t_f6ef02eb`.
4. **If a lane idles again:** lane rebalance above.
5. **If P0-04 gives up a 3rd time:** its long pole is live mainnet clsig capture —
   check `tools/vectors/clsig/` partials, extend the handoff, consider splitting
   capture from implementation.
6. Update this file as cards complete and **keep it pushed to the local bare origin**.

## Where to look
- Board card IDs: `~/.hermes/cache/scratch/p0_ids.txt`
- Worker scratch logs: `~/.hermes/profiles/worker-gpu{0,1}/cache/scratch/*.log`
- Gateway / dispatcher log: `~/.hermes/logs/gateway.log`
- Config backups: `.../config.yaml.bak.iter128`
