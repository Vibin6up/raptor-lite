# PROGRESS — raptor-lite (current state)

This file is kept short on purpose: the hourly check reads it in full, and at its old
size (2,092 lines, ~48k tokens) every check had to compact its context. On 2026-10-30
(Claude, with Michael's OK) the history moved verbatim to `docs/progress/HISTORY.md`:
Phase 0/1 logs, TL;DR entries older than 22:00 10-29, Phase 0 review findings, board
snapshots and the Phase 0 resume steps. Grep that file for an old detail; never read it
in full. Where the two disagree, this file wins.

**Keeping it short:** the TL;DR holds the newest 3 hourly entries. When you add an
entry, move the oldest one, verbatim, to the top of the "TL;DR archive" section of
`docs/progress/HISTORY.md`, and commit both files together.

## Roles — READ FIRST (Michael, 2026-10-28; restated 2026-10-29 07:40)

From Phase 2 on, card TEXT belongs to Claude and the BOARD belongs to Hermes. This
overrides every older "orchestrator spawns fix card" / "self-created pair" entry and every
"cross-review independence" / "re-review stays opposite its fix" lane rule further down this
file (those are Phase 0/1 history, not current procedure).

- **Claude** (Opus, Michael's Claude Desktop session) writes and changes ALL card text:
  phase cards, fix cards (`-F`), re-review cards (`-R2`), titles and bodies.
- **Hermes** (the live session AND the hourly cron) runs the board: dispatch, lane
  rebalancing, monitoring, merging a branch into main on a CLEAN verdict, local-bare
  pushes, PROGRESS.md, Discord reports.
  - **P3 (Michael, 2026-10-30):** a CLEAN review card merges its own branch into main and
    pushes it; the coordinator handles the merge conflicts such a review blocks on, and
    CHANGES REQUESTED as before.
- **On CHANGES REQUESTED, Hermes does NOT** create fix or re-review cards, does NOT run
  `kanban create` or `kanban edit --title/--body` for them, and does NOT merge that
  branch. It posts one Discord line for Michael — `P2-X-R: CHANGES REQUESTED, verdict =
  comment <id>; waiting on Claude's fix card` — and carries on with the rest of the board.
- **Never retype or paraphrase a finding.** Cite a verdict by card id + comment id. If
  text is needed, copy it from `kanban show`, never from memory.
  Why: at 06:00 on 2026-10-29 the cron cut P2-A1-F / P2-B1-F with "verbatim" findings
  that do not exist in the code (a `p2p.rs` file, an `rl-transport` crate, TLV padding
  frames in `backup`). The workers caught it and fixed the real findings, but both
  re-review cards checked the invented ones and had to be held and rewritten.
- **A card blocked with "HOLD by Claude"** stays blocked until Claude unblocks it. Do not
  unblock, edit, replace or archive it.
- **Lanes (Michael, 2026-10-29 08:30): keep both GPUs working.** Any card — build, fix,
  review or re-review — may run on whichever lane is free. When one lane is idle and ready
  cards wait on the other, move one over:
  `HERMES_KANBAN_BOARD=raptor-lite hermes kanban reassign <task> <profile> --reason "lane rebalance"`.
  Both GPUs run the same model, so the lane adds no review independence (that comes from a
  fresh session, plus Claude spot-checking high-stakes cards). This replaces the old
  "-R2 stays opposite its fix" rule, including the R2 EXCEPTION in step 4 of the hourly-check
  prompt. An idle lane with ready cards on the other lane IS starvation now, not "the chain's
  shape". Moving a card never changes its text: Hermes reassigns, it does not edit.
- **Capped cards — escalation (Michael, 2026-10-29).** When the dispatcher parks a card after
  repeated 128/128 caps, the coordinator may finish its *mechanical tail*, and only that:
  1. check that the worktree matches the card's last CAP HANDOFF;
  2. do the base step the card body gives (e.g. merge origin/main);
  3. run the card's gate exactly as the body gives it;
  4. if G0 passes, make the card's one commit of exactly the worker's changes (message and
     trailer per the card; note in the body that the coordinator committed the worker's
     tree), push the branch to the local bare origin, and complete the card noting the
     takeover. The card's review then runs as normal.

  The coordinator must NOT change a single line of code, tests, vectors, `.cards/*.owns`,
  Cargo files or docs to get the gate green. If the gate fails, the tree does not match the
  handoff, a file the card needs is missing, or the base merge conflicts: `kanban block <id>
  --kind needs_input` with the failing lines, post one Discord line for Michael, and stop.
  Claude takes it from there. This replaces the 2026-10-27 23:57 "park, Claude takes over"
  rule (`a7569e30`) for gate-and-commit tails.
  **Only a real tail counts (Claude, 2026-10-29 17:20):** take it only when the last CAP
  HANDOFF says the code and tests are written and just the gate, commit and push remain. If
  the handoff still lists files to write, tests to add or acceptance runs to do (e.g. P2-A5-1
  at 16:27: `sync_probe`, three test files, regtest acceptance), there is no mechanical tail:
  do not run the gate or commit; block `needs_input`, post one Discord line, and Claude
  takes over. A green G0 on unfinished work would complete a card that is not done.
- **Check cadence: hourly, on the hour (Michael, 2026-10-29)**, so a finished card never waits
  long for its merge.
- **Pushing worker branches (Claude, 2026-10-29 12:30).** Push a worker's branch to the
  local bare only once its card is done (e.g. a finished card the worker forgot to push, like
  A4 at 12:00). Never push the branch of a running, parked or blocked card: the worker may
  still squash or rewrite it, and a coordinator push turns its final push into a
  non-fast-forward. (12:00: B3's WIP tip `3bdc516b` was pushed mid-run, so B3 now needs a
  lease push after its squash, per comment 211.)
- Unsure whether something is card text or board work → ask Michael on Discord.

## TL;DR — resume in 60s
**19:00 10-30 — hourly cron: PHASE 3 GO — Claude landed P3 S0 `f23019cc` 19:03 (Michael signed off `docs/cards/P3.md`; module skeletons + `Store::db()` + ERRATA union-merge driver; AGENTS.md rule-10 exception + PROGRESS Roles: from P3 onward a CLEAN review card merges its own branch into main — coordinator handles merge conflicts and CHANGES REQUESTED). Dispatcher auto-dispatched P3-T1 `t_6e5786ee` to gpu1 19:06 (run 220); P3-B1-1 `t_8e13c309` ready on gpu1 (prio 99, behind T1); P2-BO-2 run 218 hit 128/128 at 19:05 AFTER all code was done (CAP HANDOFF: DoD `419b6a95` + main merge `4b064bae`, 125/125 rl-spv green, audit clean) → auto-requeued run 221 for the 4-step verify tail; both lanes busy, no rebalance; main = `06201f29` (this docs commit)**
- **P2-BO-2 `t_47b83c91` (gpu0): RUNNING (run 221, pid 1299429, since 19:05) — verification tail after first cap.** Run 218 (17:17–19:05) finished the whole card's code and capped mid-finalize; CAP HANDOFF 1/2+2/2 posted on the card: `wire_to_display` deleted entirely (chain/hashes.rs gone), 11 H_*/M_* consts reversed to wire order by script (WIRE_GENESIS anchor stable), `checkpoint_prefix_root` one-line delegate to `merkle_root(hashes)`, gencheck helpers replaced by `to_string()`/`from_display_hex()`; `cargo test -p rl-spv` 125/125 green; audit (d) empty — 10 remaining `.reverse()/.rev()` all non-hash. Left per handoff, in order: G0 rl-spv → `cargo test --workspace` → `cargo xtask suite mainnet-ro` (peers :10226, sync < 15 s, checkpoints 152/152) → push `swarm/p2-byte-order` + kanban_complete. Run 221 heartbeats fresh (~63 s); if it caps again this becomes a genuine-tail takeover case (code+tests done, gate+push remain).
- **P3-T1 `t_6e5786ee` (gpu1): RUNNING (run 220, since 19:06) — just started.** Regtest-harness card (spork toggle, mode mainnet|full, invalidate/reconsider, rpc passthrough; tools-only; WIP-commit cadence per P3 card convention). Child P3-T1-R `t_94a22a67` todo, parent-gated.
- **Cascade:** P2: BO-2 → P2-BO-R `t_fa1bceac` (todo; P2 review keeps the coordinator-merge rule per its body). P3 wave 1: T1 → T1-R; B1-1 (ready, gpu1) → B1-2 → B1-R. From P3 onward CLEAN reviews merge their own branch (Roles).
- **Lanes:** gpu0 = BO-2 (running); gpu1 = P3-T1 (running) — ready card P3-B1-1 is same-lane (gpu1) → no rebalance.
- **Git:** main = `06201f29` = local bare origin (verified pushed); `f23019cc` = P3 S0. Branch tips: `swarm/p2-byte-order` `4b064bae` (unpushed — card running), `swarm/p2-bo-vectors` `211d7e8e`.
- **Node:** pid 920 tip **1,462,332** (+26 since 18:00), IBD=false — healthy.
**18:00 10-30 — hourly cron: P2-BO lane moving — BO-1 DONE 17:17 (run 217 → `c7b5ee72`, G0 PASS, pushed) + BO-3 DONE 17:28 (run 219 → `211d7e8e` mainnet merkle vectors, G0 PASS, pushed); BO-2 RUNNING on gpu0 since 17:17 (run 218, pid 1234955) — active exploration phase: 55 API calls, worktree still clean at base (no WIP commit yet), ~103k→51k context compression completed 18:04 (known silent window); main advanced 51e080ea → 43a7737a (2 docs-only commits incl. AGENTS.md rule-7 reword = BO-1's deferred step, resolved by Claude on main); zero ready cards → no rebalance; node 1,462,306**
- **P2-BO-1 `t_835773c3` (gpu0): DONE 17:17 (run 217).** `c7b5ee72` on `swarm/p2-byte-order`, pushed to local origin. G0 PASS (120 tests incl. 1023-entry mainnet SML root + RFC 6979 re-sign byte-identical to Core); bite check red with the old reversed `of()`; workspace failure list posted as comment = BO-2's to-do (all 9 failures in rl-spv, expected). Deferred step resolved: AGENTS.md rule-7 reword (protected-file gate blocked the worker's headless write) landed on main as `43a7737a` (Claude, + PLAN appendix copy).
- **P2-BO-2 `t_47b83c91` (gpu0): RUNNING (run 218, pid 1234955, since 17:17) — healthy, pre-artifact.** Heartbeats ~63 s (last 18:00), process alive, GPU0 99%. Worktree clean at base `c7b5ee72`: no WIP commit, origin/main not merged yet (Claude's 17:42 DoD-order comment on card: squash WIPs → merge main → G0 → push). Log shows 55 API calls (92k-token context), context compression ~103k→51k done 18:04 — known silent window; recheck for artifact progress next tick. Card: remove ~30 display-order workarounds in rl-spv, workspace tests, G0 per crate, mainnet-ro live acceptance, audit.
- **P2-BO-3 `t_11fc6bfb` (gpu1): DONE 17:28 (run 219).** `211d7e8e` on `swarm/p2-bo-vectors`, pushed (base merge `9d1fd0c2` pulls in only BO-1's `c7b5ee72`). 8 real-mainnet blocks from p0-04 (heights 1461640–1462294; tx counts 2–44) + 6 gettxoutproof proofs, self-checked in Python; two new rl-primitives tests (header hash/merkle_root/txid per block + PMT extraction per proof); bite check red; G0 PASS; vectors lock now 80 files.
- **Cascade:** BO-2 (running) → P2-BO-R `t_fa1bceac` (todo, parent-gated on BO-2+BO-3). BO-R = review + integrate on `swarm/p2-bo-review`; per Claude's card comment: on CLEAN the coordinator ff-merges `swarm/p2-bo-review` into main and pushes local bare; Phase 3 stays parked until Michael's GO.
- **Lanes:** gpu0 = BO-2 (running); gpu1 = IDLE — zero ready cards board-wide (BO-R gated) → no rebalance.
- **Git:** main = `43a7737a` = local bare origin main (ls-remote verified); branch tips: `swarm/p2-byte-order` `c7b5ee72`, `swarm/p2-bo-vectors` `211d7e8e`.
- **Node:** pid 920 tip **1,462,306** (+25 since 17:00), IBD=false — healthy.
**17:00 10-30 — hourly cron: Claude dispatched the P2-BO byte-order lane ~16:35 (4 new cards, all created_by claude: P2-BO-1/2/3 + P2-BO-R; card body says Michael approved the contract change 2026-10-30) → P2-BO-1 RUNNING on gpu0 since ~16:35 (run 217, pid 1180121, heartbeats fresh ~17:00, steps 1–6 in progress — 6 rl-primitives files dirty, no WIP commit yet); gpu1 IDLE (BO-2/BO-3/BO-R all parent-gated on BO-1); zero ready cards → no rebalance; main = 51e080ea unchanged; node 1,462,281**
- **P2-BO-1 `t_835773c3` (gpu0): RUNNING (run 217, since ~16:35) — healthy.** First card of the new lane: `Hash256::of`/`Hash160::of` keep Core's internal byte order (approved exception to the frozen contract; signatures unchanged, stored = Core's wire bytes, only Display/FromStr/display-hex reverse). Branch `swarm/p2-byte-order` cut from main 51e080ea (tag phase-2). Heartbeats ~63 s cadence, last ~17:00; process alive (pid 1180121). Worktree: exactly the 6 owned source files dirty (hash/tx/sighash/block/special/lib — steps 1–6); branch still at base (no WIP commit yet); steps 7–9 (AGENTS.md rule 7, ERRATA entry, bite check) not yet visible. Worker must comment the workspace-wide `cargo test` failure list before committing — that is P2-BO-2's to-do list.
- **Cascade:** P2-BO-1 → (P2-BO-2 `t_47b83c91` gpu0: remove rl-spv's display-order workarounds; P2-BO-3 `t_11fc6bfb` gpu1: real-data proof on mainnet block merkle roots + merkleblock proofs; both todo, parent-gated) → P2-BO-R `t_fa1bceac` (gpu1: review + integrate the lane). Board total 111 cards; all others done.
- **Lanes:** gpu0 = BO-1 (running) → BO-2; gpu1 = IDLE — BO-3/BO-R parent-gated on BO-1, zero ready cards board-wide → no rebalance.
- **Git:** main = `51e080ea` = local bare origin main + `phase-2` tag (ls-remote verified); worktrees: main + `.worktrees/p2-byte-order`.
- **Node:** pid 920 tip **1,462,281** (+34 since 16:00), IBD=false — healthy.
## Standing facts (moved from the old TL;DR, verbatim)
- **NETWORK RULE (operator, 11:35): mainnet P2P peers are reachable ONLY on port
  10226** from this host — Core forces smartnodes to register on 10226, so that is
  where mainnet P2P peers live. Addr-flood entries on other ports = expected noise;
  any remote peer list must be 10226-only. (cmt 32 on `t_5b5c30cc`.)
  **Clarification 2026-10-28 (Claude P2 review):** this is a *peer-port* rule, NOT a
  firewall on this host — non-P2P endpoints remain reachable; specifically the
  official ElectrumX servers `x1/x2.raptoreum.com:50001` (TCP) are allowed for
  P2-A5-2's `gen_checkpoints` second checkpoint source.
- **Iteration cap is 128** on both worker profiles, xhigh; main session 256. Re-read per
  spawn — no gateway restart. (Observed 01:05: run 52's exhaustion message read
  "256/256" despite the 128 cap — report budget numbers verbatim, don't trust the
  mapping.)
- **Do NOT run `cargo xtask gate workspace`** while a Rust build is active. G1 already
  green from P0-01; cards use `cargo xtask gate card --card <id>`.


## Review findings
From Phase 2 on, a verdict lives in its review card's comments: cite it by card id +
comment id (see Roles). The Phase 0 findings sections are in `docs/progress/HISTORY.md`.

## Lane state & dispatcher warnings
- "dispatcher stuck: ready queue non-empty / 0 workers spawned" = **lane starvation,
  not a fault**: per-profile concurrency is 1. Diagnose: `hermes kanban list --status
  ready` — if all ready cards are one profile's, reassign a review (no lane affinity):
  ```
  export HERMES_KANBAN_BOARD=raptor-lite   # CLI has no --board flag
  hermes kanban reassign <task_id> worker-gpu1 --reason "lane rebalance"
  ```
  Applied 05:18 (P0-05-R/P0-06-R → gpu1) and 09:08 (P0-01-R → gpu1). Since
  2026-10-29 (Michael) there is NO exception: re-reviews (-R2/-R3) and fix cards move to
  the free lane too — see "Lanes" under Roles at the top. (The old "-R2 stays opposite
  its fix" rule and the P0 11:55 note that gpu1 "idles by design" are superseded.)

## Coordinator check-in (standing, added 2026-10-26 ~19:05)

**Card text (fix cards, re-reviews, bodies, titles) is Claude's, not the coordinator's — see "Roles — READ FIRST" at the top.**
- Hourly cron `raptor-lite hourly worker check` (job `c39f504a2cfb`) fires **on the
  hour**: reads this file first, checks what each worker is actually doing, gives
  direction via `kanban_comment` only when needed, posts a tight status to Discord
  #general (who's doing what + direction given or "no interruption needed").
- **15-min dedup:** EVERY check (cron or manual/live) writes `date -Iseconds` to
  `~/.hermes/cache/scratch/raptor-lite-check-epoch`; the cron skips a tick if the file
  is <15 min old, so checks never stack back-to-back. Manual live checks MUST write
  the file too, or the next tick will duplicate work.

## Conventions (for swarm workers)
- Worktrees: `/home/superinodez/src/raptor-lite/.worktrees/<card-slug>`; branch
  `swarm/<card-slug>`. Dispatcher provisions before spawn — "already exists" is fine.
- **Origin is the local bare repo `/home/superinodez/git/raptor-lite.git`.
  NEVER push to GitHub.**
- xtask helpers self-contained (no external crypto/parsing crates); validate against
  independent oracles (hashlib, openssl CLI).
- **Mainnet network rule: peers reachable ONLY on port 10226** (operator 11:35). Local
  nodes may listen on whatever scratch port; outbound-to-mainnet is 10226-only.
- A worker whose run dies mid-card leaves orphaned processes. Orchestrator:
  `ps aux | grep raptoreumd` before re-queueing. (Happened on P0-05 run 30.) As of
  11:55: **zero** raptoreumd processes running. When P0-04 runs next, ONE intentional
  local node appears (P2P 18775 / RPC 18776, datadir `~/.cache/raptor-lite/p0-04-node`)
  — do NOT kill it; it may outlive the run by design (P0-07A reuse). Current instance:
  **pid 12849** (coordinator-relaunched 10-27 17:20 after the ~17:02 WSL VM reboot
  killed 579805; tracked daemon session with persist_on_release — survives session
  resets). Its RPC is
  **cookie-auth**: `CRED=$(cat ~/.cache/raptor-lite/p0-04-node/.cookie); curl -s -u
  "$CRED" -X POST -H 'Content-Type: application/json' --data '<json>' http://127.0.0.1:18776`
  (401 = re-read the cookie; GET→404 remains normal).
- CLI kanban commands need `HERMES_KANBAN_BOARD=raptor-lite` (no `--board` flag);
  `reassign <task> <profile>` moves a ready card between lanes.
- Review verdicts: Clean → `kanban_complete` {approved:true}. Problems → failing tests
  + comment + `kanban_block` changes-requested → coordinator reports the verdict
  comment id to Michael; **Claude writes the fix card + fresh re-review** (Roles, top of
  file — the coordinator never writes card text). Max 2 fix rounds, then human. Reviews and re-reviews run on
  whichever lane is free (Roles → Lanes, top of file).

## Resume steps (fresh /new session)
1. Read "Roles — READ FIRST" and the newest TL;DR entry: that entry is the current
   state of the board.
2. `HERMES_KANBAN_BOARD=raptor-lite hermes kanban list`, and compare it with that entry.
3. `ps -eo pid,args | grep '[r]aptoreumd'`: the p0-04 mainnet node must be running.
   Never kill it. If it is dead, relaunch it with the same binary
   (`~/.cache/raptor-lite/raptoreumd/458a069/raptoreumd -daemon`), datadir
   (`~/.cache/raptor-lite/p0-04-node`), `-port=18775 -rpcport=18776 -rpcallowip=127.0.0.1`
   and these 12 peers as `-addnode=<ip>:10226`: 151.244.85.19, 185.72.199.76,
   62.171.166.173, 212.227.51.205, 209.54.107.141, 193.181.35.199, 178.255.148.209,
   192.210.140.11, 151.244.85.183, 139.99.201.216, 143.20.33.28, 193.181.35.196.
4. Card text is Claude's and the board is Hermes's (Roles). For an old detail, grep
   `docs/progress/HISTORY.md`; the Phase 0 resume steps there are superseded.

## Where to look
- Board card IDs: `~/.hermes/cache/scratch/p0_ids.txt`
- Worker scratch logs: `~/.hermes/profiles/worker-gpu{0,1}/cache/scratch/*.log`
- Gateway / dispatcher log: `~/.hermes/logs/gateway.log`
- Config backups: `.../config.yaml.bak.iter128`

- History (Phase 0/1 logs, older TL;DR entries, Phase 0 review findings, board snapshots): `docs/progress/HISTORY.md` — grep it, never read it in full.
