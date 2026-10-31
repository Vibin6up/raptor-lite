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

**06:00 10-31 — hourly cron: P3 wave 3 — A2-1 DONE 05:34 (after two capped runs + Claude's 05:25 CAP HANDOFF; card commit 3aad0f40 + fmt 86e594f8, G0 PASS rl-spv + rl-bls, pushed to local origin) → A2-2 auto-started on gpu0 (run 260). A4-4A run 256 capped → run 258 implementing Claude's 05:22 cancel-safe-read fix (last retry). Node 1,462,658, IBD=false. main = ed9ce526 = origin**
- **P3-A2-1 `t_a749b303` (gpu0): DONE 05:34 (run 259; after runs 255 and 257 capped 128/128 + Claude's 05:25 CAP HANDOFF).** Retry #3: fixed the last 2 compile errors, then 2 runtime test failures (null incremental diff re-applying the full MN/quorum delta; regtest-pool unit test asserting non-Core-faithful semantics). 9/9 chainlock integration + 24/24 rl-bls green; squashed to card commit `3aad0f40` + fmt `86e594f8`; origin/main merged; G0 PASS rl-spv + rl-bls @ tip 86e594f8; pushed to local origin (ls-remote verified).
- **P3-A2-2 `t_dff8ff88` (gpu0): RUNNING (run 260, pid 2369611, since 05:34)** — picked up immediately after A2-1. Best ChainLock fetch (new `chainlock/fetch.rs` in progress), `cl_probe` bin, live acceptance (mainnet 1,122,354 not-live / regtest live / mode-mainnet 30-block not-live). Heartbeats ~65 s, last 05:59.
- **P3-A4-4A `t_24ca4ac9` (gpu1): RUNNING (run 258, pid 2351460, since 05:19; run 256 capped ~05:19).** Per Claude's 05:22 root cause (last retry): `read_exact` in `tokio::select!` is not cancellation-safe → mid-burst frame read → worker exits. Now: WIP `6024155f` committed first (dead-peer retirement / unsolicited-tx drop / typed `TooFewPeersAfterDeath`), `transport.rs` rewrite to a cancellation-safe read_buf in flight, new `transport_cancel_safe.rs` duplex test + `failure_reason()`, regtest env run-1793437438 up since ~05:08. Heartbeats ~65 s, last 05:59.
- **Lanes:** gpu0 = A2-2 (running) → A2-R (95, parent-gated); gpu1 = A4-4A (running) → B3-2 (95) → Q1 (92) → A3 (91). No idle lane, no rebalance. No new verdicts (A2-R queued behind A2-2).
- **Git:** main = `ed9ce526` (docs) = local bare origin (ls-remote verified; code base `c35cdcd6`). Unmerged till review: `swarm/p3-a2-chainlock` @ `86e594f8` (A2-2 running on same tree; A2-R next), `swarm/p3-a4-scan` (A4-4A running; WIP `6024155f` + cancel-safe transport work on merge `fdcbad47`), `swarm/p3-b3-send` @ `272b56bb` (B3-2 ready).
- **Node:** pid 920 tip **1,462,658** (+27 since 05:00), IBD=false — healthy.
**05:00 10-31 — hourly cron: P3 wave 3 — both lanes running healthy, no intervention. A2-1 run 255 capped 128/128 at 04:34 (first cap on this card; all code written per CAP HANDOFF) → auto-requeued as run 257, resuming from the handoff. A4-4A run 256 (since 03:24): Claude's 03:35 decisions implemented (04:58 checkpoint); acceptance failed once on a send-to-dead-peer race → `PeerError::Dead` fix in flight, full card gate next. Node 1,462,631, IBD=false. main = a2bb09f1 = origin**
- **P3-A4-4A `t_24ca4ac9` (gpu1): RUNNING (run 256, pid 2296091, since 03:24).** 04:58 checkpoint (iter ~103): operator decisions implemented — unsolicited tx → drop+count (`unsolicited_txs()`), no ban; dead peer → `retire_dead()` re-partitions across ≥2 survivors (`reassign`) or typed `ScanError::TooFewPeersAfterDeath{peer,have,min}` with progress intact; EOF reports "peer closed connection (clean EOF)" via `last_error`. scan_core 9/9 (incl. 3 new tests), clippy -D + fmt clean, `tests/mb_probe.rs` deleted, fresh regtest env up (runner 2330977, 5 nodes @170, run-1793436122). Acceptance (3 peers, ~11 min) FAILED once with a race: a send to node0's dead worker BEFORE the scanner polled its death → TrySendError → scan aborted instead of retiring. Fix in flight: `PeerError::Dead` variant (peer self-marks dead; scanner skips that peer at all request sites → `retire_dead()` re-partitions) — 5 small patches, then full card gate (acceptance inside, ~15 min), single commit, push local origin. Heartbeats ~65 s, last 05:00.
- **P3-A2-1 `t_a749b303` (gpu0): RUNNING (run 257, pid 2320983, since 04:35).** Run 255 (03:16) capped 128/128 at 04:34 — first cap on this card; CAP HANDOFF 1/3–3/3: all code written (WIP `afeda09f` + 6 uncommitted compile-fix patches; ChainLock verify core: params {2,4}/{100,2}, `verify_chainlock_with`, 9 tests in tests/chainlock.rs, dash-pkc dev-dep allowlisted) but compile not re-validated. Run 257 resumed from the handoff: cargo-check fix → clippy/tests → squash to `[P3-A2-1]` commit → merge main → gates (rl-spv, rl-bls) → push local origin. Heartbeats ~65 s, last 04:59.
- **Verdicts since 04:00:** none (A1 pair remains fully closed — A1-R2 FINAL CLEAN cmt 378 merged as `c35cdcd6` at 04:00; no new CLEAN verdicts pending).
- **Ready:** gpu1: B3-2 `t_2c2b6b09` (p95), Q1 `t_c909e7b9` (p92), A3 `t_df7ef5e2` (p91). gpu0: none (A2-2 p93 parent-gated on A2-1). No idle lanes.
- **Lanes:** gpu0 = A2-1 (running) → A2-2 (93) → A2-R (95) / B3-R (97 once B3-2 done); gpu1 = A4-4A (running) → B3-2 (95) → Q1 (92) → A3 (91).
- **Git:** main = `a2bb09f1` (docs) = local bare origin (code base `c35cdcd6`). Unmerged till review: `swarm/p3-a4-scan` (A4-4A running; WIP `1edea323` + uncommitted scan fixes on merge `fdcbad47`), `swarm/p3-a2-chainlock` @ `afeda09f` (A2-1 running, base `c35cdcd6`), `swarm/p3-b3-send` @ `272b56bb` (B3-2 ready).
- **Node:** pid 920 tip **1,462,631** (+34 since 04:00), IBD=false — healthy.
**04:00 10-31 — hourly cron: P3 wave 3 — A1-R2 FINAL CLEAN (cmt 378) → self-merged `swarm/p3-a1-sml` as `c35cdcd6` (main = origin; A1 pair fully closed — A1-R done 02:08). A2-1 (ChainLocks core) running on gpu0 since 03:16. A4-4A capped 03:23 (stall fix `1edea323` verified; root cause: dead peers left in `active_peers`, unsolicited-tx ban) → run 256 resumed with CAP HANDOFF; Claude 03:35 decided the two design conflicts (no single-survivor peer; drop unsolicited tx). Node 1,462,597, IBD=false. main = c35cdcd6 = origin**
- **P3-A4-4A `t_24ca4ac9` (gpu1): RUNNING (run 256, pid 2296091, since 03:24).** Retry after 128/128 cap (run 252): CAP HANDOFF 1/2+2/2 + RETRY-NOTES posted; `1edea323` stall fix verified (run 2 processed the full MB stream, 60 addresses / 300 blocks). Now implementing dead-peer re-partition + unsolicited-tx handling (scan/{peer,scanner,tcp}.rs dirty; mb_probe.rs to delete before commit). Claude 03:35 decisions override the handoff: keep `MIN_SCAN_PEERS` floor (≥2 survivors → re-partition + re-request its unconfirmed range; else typed too-few-peers error); drop unsolicited tx without BAN; acceptance runs with 3 scan peers. Coordinator pointed the run at the newer decisions (cmt 383) — run 256 started before they landed. Heartbeats ~65 s, last 04:03.
- **P3-A2-1 `t_a749b303` (gpu0): RUNNING (run 255, pid 2293403, since 03:16).** ChainLock verify core / pin / live state (mainnet type 2 pool 4; regtest type 100 pool 2; live only ≤24 blocks from tip; v1 `chainlocks` table). Base = fresh main `c35cdcd6`; tree clean at check (first WIP not yet landed). Claude 02:15 quorum-order caveat on the card (score every entry, never take from the front; `wire_commitment_to_special` until Q1 lands). Heartbeats ~65 s, last 04:03.
- **Verdicts since 03:00:** P3-A1-R2 `t_61dd657e` **CLEAN** (round 2/2 FINAL, cmt 378 — F1's order claim verified against Core's `BuildQuorumsDiff` std::set walk; self-merged `swarm/p3-a1-sml` → main as `c35cdcd6`, pushed to local bare). No other CLEAN verdicts pending (B2-R2/T2-R merges landed in the 03:00 window); A1 pair fully closed (A1-R done 02:08, superseded).
- **Ready:** gpu1: B3-2 `t_2c2b6b09` (p95), Q1 `t_c909e7b9` (p92), A3 `t_df7ef5e2` (p91). gpu0: none (A2-2 p93 parent-gated on A2-1). No idle lanes.
- **Lanes:** gpu0 = A2-1 (running) → A2-2 (93) → A2-R (95) / B3-R (97 once B3-2 done); gpu1 = A4-4A (running) → B3-2 (95) → Q1 (92) → A3 (91).
- **Git:** main = `c35cdcd6` = local bare origin (ls-remote verified). Unmerged till review: `swarm/p3-a4-scan` (A4-4A running; WIP `1edea323` + uncommitted scan changes on merge `fdcbad47`), `swarm/p3-a2-chainlock` (A2-1 running, base `c35cdcd6`), `swarm/p3-b3-send` @ `272b56bb` (B3-2 ready).
- **Node:** pid 920 tip **1,462,597** (+32 since 03:00), IBD=false — healthy.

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
