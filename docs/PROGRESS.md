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
**11:58 10-30 — P2-G `t_7877b8b0` (gpu1): DONE — phase-2 gate GREEN.** Pre-step: `swarm/p2-a2-merkle` was still unmerged (A2-F-R2 CLEAN verdict `f164c7a9` landed 11:40; no open coordinator task) → merged per Roles (Hermes merges on CLEAN): `--no-ff` merge `b62ed26d` (parents `e808c34d` + `f164c7a9`, 4 files, Card: trailer). Then `cargo xtask regtest down` (clean slate) → `cargo xtask gate phase --phase 2` **exit 0, single run**: G1 (fmt/clippy/doc, 521 tests / 63 binaries, deny, 13-vs-30 deps, unsafe, 78/78 vectors, fresh regtest E2E — CL `2e189ac8…`@170, env UP 27.0 s) · fuzz-smoke **4 × 60 s no crash** (header, pmt, p2p_frame, dumpwallet — new P2 target) · mainnet-ro all sections PASS (p2p 19/19 in 425 ms; sync tip **1,462,126** in **8.5 s < 15 s §2.3**; checkpoints **152/152** vs local Core getblockhash) · bench 7/7 budgets pass (cold_start 2 ms, first_address 263 ms, peak_rss_create 69.5 MiB). Report `reports/PHASE_2_REPORT.md` filled + this entry = ONE commit; tag `phase-2` re-pointed to it (P1-G precedent); **main + tag pushed to LOCAL bare origin only** — Michael's step: `git push github main phase-2`. Left running by design: p0-04 node pid 920 (tip 1,462,126) + gate's regtest env (runner 1025669, `run-1793375286`). Residuals in the report: nightly `cargo fuzz build` re-resolves `crates/rl-p2p/fuzz/Cargo.lock` (reverted here to keep the commit scoped — candidate tooling card) + the two unchanged P1 residuals (fuzz-subworkspace clippy out of main-gate scope; `cmd_e2e` stale-env reuse). Board tail: P2 done — next work waits on Claude's dispatch.
**11:00 10-30 — hourly cron: A2-F-R verdict 10:18 CHANGES REQUESTED (cmts 311–313; F1 = `header_window_root` is NOT the ElectrumX construction — per-level digest reversal vs plain sha256d over raw digests, counterexamples n=2..6; A5-2's recorded 5145 crate value b920e9c8… ≠ live M_5145 42e6d160…; all other focus items PASS) → Claude created P2-A2-F2 10:50, RUNNING on gpu0 (run 214); A5-R verdict 10:26 CLEAN (cmt 314, pair closed) → P2-I ran 10:26–10:52: all approved P2 branches merged into main (last = `swarm/p2-a5-sync` @ 0a1443c0 → merge 3d5e84de; a2-merkle left OUT — unmerged till A2-F-R2 CLEAN), G1 then surfaced cargo-deny + intra-doc-link failures → 2 fix commits; main = 8cfb519f, pushed to local bare (ls-remote verified); gpu1 idle (zero ready cards); node 1,462,101**
- **P2-A2-F-R `t_03132189` (gpu0): VERDICT 10:18 (cmts 311–313) — CHANGES REQUESTED.** One blocking finding (F1): `09a10f2e` put the right values in M_* but `header_window_root` builds the wrong tree — rl-primitives `merkle_root` reverses each digest at every level; ElectrumX hashes raw wire digests and reverses once at the end; the two differ for every tree with 2+ leaves (offline counterexamples n=2..6 on real vector headers; A5-2's recorded 5145 crate value b920e9c8… ≠ live M_5145 42e6d160…). All other focus items PASS (constants byte-identical to A5-2's table; pinning test red on old-constant regression; scope clean; 27/27 tests). Per Roles: coordinator posts the one Discord line, no fix card by Hermes — Claude's fix card followed.
- **P2-A2-F2 `t_9f346930` (gpu0): RUNNING (run 214, pid 994372, since 10:50) — healthy.** Claude's fix card (created 10:50, implementing cmt 313's proposal): one `pub fn checkpoint_prefix_root(hashes: &[Hash256])` in `store/checkpoints.rs` per A5-2's verified `gencheck::prefix_root` (raw-digest leaves, plain sha256d, duplicate last leaf on odd levels, single final byte-reversal); `header_window_root` deleted or delegated; gencheck and the store share ONE function; construction-biting tests (n=2,3,4 + 2101 leaves pinned vs independent Python hashlib; keep live anchors 5145/1352257; red-swap proof). Worktree ff-merged the new main (tip 10b4cc24 on `swarm/p2-a2-merkle`); heartbeats ~63 s, last 10:59. Child P2-A2-F-R2 `t_56eaf58a` (todo, parent-gated).
- **P2-A5-R `t_a3ae191c` (gpu1): VERDICT 10:26 CLEAN (cmt 314); card closed 10:26.** Whole-lane review (A5-1/A5-2/A5-1-F/A4-F/A5-3): all focus items pass; the only design note is the sync-driver audit race (accepted as design). Merge handled by P2-I.
- **P2-I `t_1759ecf4` (gpu1): DONE 10:52.** Integration merge: all approved P2 build branches into main — last real merge `swarm/p2-a5-sync` @ 0a1443c0 → `3d5e84de` (clean, Card: trailers preserved); `swarm/p2-a2-merkle` intentionally excluded (CHANGES REQUESTED). G1 workspace gate then surfaced cargo-deny + broken intra-doc links → fix commits `fccda272` (docs) + `8cfb519f` (deny). main = `8cfb519f`, pushed to the local bare origin (verified via ls-remote); p2-a5-sync worktree pruned post-merge.
- **Lanes:** gpu0 = A2-F2 (run 214, running) → A2-F-R2; gpu1 = IDLE — zero ready cards board-wide (A2-F-R2 and P2-G `t_7877b8b0` are both parent-gated on A2-F-R2) → no rebalance. Tail: A2-F2 → A2-F-R2 → P2-G (phase-2 gate; its P2-I parent is now done).
- **Node:** pid 920 tip **1,462,101** (+27 since 10:00) — healthy.
**10:00 10-30 — hourly cron: A2-F DONE 09:11 (run 207 → `09a10f2e` on `swarm/p2-a2-merkle`, G0 PASS) → A2-F-R (run 209) on gpu0 ~48 min (last heartbeat ~09:49, process alive); A5-1-F + A4-F DONE (09:07 / 09:43); A5-3 DONE ~09:49 (run 211 → `0a1443c0` ff-pushed — mainnet-ro suite all sections PASS, §2.3 <15 s now MET at ~8 s after A4-F's 4-thread gate) → A5-R running on gpu1 since 10:02; zero ready cards → no rebalance; node 1,462,074**
- **P2-A2-F `t_b7e80ca7` (gpu0): DONE 09:11 (run 207).** ElectrumX cp_height convention per cmt 300: `header_window_root` builds the full-prefix tree (wire-order leaves, odd-leaf duplicated, sha256d, stored display-order); M_* constants replaced from A5-2's committed table (5145→42e6d160…, 1352257→575f86af… per cmt 298); tests rewritten (`prefix_root_semantics` + `checkpoint_roots_match_electrumx`); orphaned WINDOW removed. One commit `09a10f2e` on `swarm/p2-a2-merkle` (base origin/main c5861ff4), G0 PASS, pushed to local origin; no vectors/ERRATA changed.
- **P2-A2-F-R `t_03132189` (gpu0): RUN 209 (pid 930093, since 09:15) — healthy.** Read-only review per card: independent 3/4-leaf fold (hashlib), one live ElectrumX query @5145, constants vs A5-2's table, red-test bite check, scope. Heartbeats ~63 s cadence, last 09:49 (~15-min quiet window mid-review; process alive — not stuck by the 90-min rule). On CLEAN → merge `swarm/p2-a2-merkle` into main (BENCH pattern).
- **P2-A5 lane (gpu1): A5-1-F `t_6a9a1986` DONE 09:07** (run 206 → `6a41daad`: F3 crash-safe `truncate_below` + driver drop-and-refetch + 3 tests; F2 ERRATA powLimit) **and A4-F `t_3df68968` DONE 09:43** (`37efab10`+`12cdd189`: parallel ≤4-thread tip-window PoW gate per ADR-0002 + cmt-307 audit_seq fix; disclosed 2-commit deviation; cold mainnet runs 7.8–8.0 s).
- **P2-A5-3 `t_173e0065` (gpu1): DONE ~09:49 (run 211 → `0a1443c0`, ff-pushed to `swarm/p2-a5-sync`).** New `tools/suites/mainnet-ro.sh` wraps p2p_probe + sync_probe + the 152-row checkpoint cross-check vs the local Core node (POST JSON-RPC; PASS/SKIP/FAIL + JSON summary line). Live acceptance, port 10226 only: p2p 19 handshakes in 429 ms on 16 /16 groups; sync synced=true tip 1,462,074 in **8.0 s < 15 s (§2.3 met — A5-2's structural miss resolved by A4-F, no threshold tuned)**; checkpoints 152/152 match getblockhash. G0 tools-only PASS.
- **P2-A5-R `t_a3ae191c` (gpu1): RUNNING since 10:02** — whole-lane review (A5-1/A5-2/A5-1-F/A4-F/A5-3 commits). Behind it: P2-I `t_1759ecf4` (integration merge, parent = all ten review cards) and P2-G `t_7877b8b0` (phase-2 gate) correctly todo/parent-gated.
- **Lanes:** gpu0 = A2-F-R → idle; gpu1 = A5-R → P2-I → P2-G — both busy, zero ready cards board-wide → no rebalance. No merge due: A2-F awaits A2-F-R; the A5 branch awaits A5-R.
- **Node:** pid 920 tip **1,462,074** (+30 since 09:00), IBD=false — healthy.
**09:00 10-30 — hourly cron: A5-2 DONE 08:42 (run 205 → commit `09959b8b` ff-pushed to `swarm/p2-a5-sync`; G0 PASS; acceptance (a) mainnet:10226 synced=true tip 1,462,026, wall 23.2–26.1 s — §2.3 <15 s structurally missed by the single-threaded TIP_WINDOW=720 PoW gate, flagged to orchestrator) → Claude already answered: P2-A2-F (created 06:36, was parent-gated on A5-2's committed table) and P2-A4-F (08:49: 4-thread tip-window PoW gate) are now BOTH RUNNING — gpu0 = A2-F run 207, gpu1 = A5-1-F run 206, heartbeats fresh; zero ready cards → no rebalance; node 1,462,044**
- **P2-A5-2 `t_0e4763f0` (gpu0): DONE 08:42 (run 205, since ~07:52).** Finished the cmt-285 handoff: decoder fix WIP `ce1ba517` (height optional) landed, table relaunch passed every cross-check (getblockhash 152/152; Electrum roots 5145/1352257/newest via x1), `crates/rl-spv/checkpoints_mainnet.json` (152 rows + 60 pre-headers + provenance) committed. sync_probe loads the table via cps_override, pre-seeds the 60 pre-headers; driver difficulty window walks back so cold-start DGW passes. Acceptance (a): synced=true, tip 1,462,026, 165,266 bytes, wall 23.8 s (runs 23.2–26.1) — over the §2.3 <15 s budget for structural reasons (TIP_WINDOW=720 full-PoW gate ≈21.8 s single-thread at measured ~33 H/s; ADR-0002 assumed 4 threads). G0 PASS; one commit `09959b8b` pushed ff (389a6649→09959b8b, A5-1 preserved). Review is still P2-A5-R (todo, gated behind A5-3) → no merge yet.
- **P2-A2-F `t_b7e80ca7` (gpu0): RUN 207 (pid 908554, since 08:43) — healthy, heartbeats ~63 s fresh (09:03).** New card by Claude (created 06:36 alongside the cmt-300 convention decision): A2's `header_window_root` uses a 10,000-header window with display-order leaves, so its `M_*` constants match neither ElectrumX nor A5-2's committed table (proof: cmts 298/299). Fix: build the ElectrumX construction over 0..=H, replace M_5145/35000/61900/394273/1352257 from A5-2's table (5145→`42e6d160…`, 1352257→`575f86af…` per cmt 298), rewrite `window_root_semantics` with tiny trees, no ERRATA (A5-2's entry covers it). Own worktree `.worktrees/p2-a2-merkle`, branch `swarm/p2-a2-merkle` cut from main. Child review P2-A2-F-R `t_03132189` (todo, gpu1, parent-gated).
- **P2-A5-1-F `t_6a9a1986` (gpu1): RUN 206 (pid 908468, since 08:43) — healthy, heartbeats ~62 s fresh (09:03).** Fixes A5-1-ER F2 (missing ERRATA entry; regtest powLimit is Core's `0x207fffff`) + F3 blocking (audit-failure headers never dropped: new crash-safe truncate primitive in `headers_dat.rs` + driver step 5 drop-and-refetch + 3 tests). Base check merged origin/main (merge commit `6b783ba6` on `swarm/p2-a5-sync`); dirty = exactly the owned surface (headers_dat.rs, store.rs, sync/driver.rs, .cards/P2-A5-1-F.owns). Behind it: **P2-A4-F `t_3df68968`** (Claude, created 08:49) — rl-spv pow tip-window gate on up to 4 threads per ADR-0002, the answer to A5-2's wall-budget flag; then A5-3 (3 parents) → A5-R.
- **Lanes:** gpu0 = A2-F run 207 → A2-F-R; gpu1 = A5-1-F run 206 → A4-F → A5-3 → A5-R — both lanes busy, zero ready cards board-wide → no rebalance. No merge due: A2-F and the A5 chain both await their reviews (A2-F-R, A5-R).
- **Node:** pid 920 tip **1,462,044** (+38 since 08:00), IBD=false — healthy.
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
