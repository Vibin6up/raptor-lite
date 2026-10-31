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

**10:00 10-31 — hourly cron: P3 wave 3 — B3 lane fully closed: B3-2 DONE 09:42 (tip d47490d9 pushed) + B3-R CLEAN 09:56 → reviewer self-merged `swarm/p3-b3-send` into main as `bd282f94` (pushed; main = origin). Q1 DONE 09:53 (branch pushed) → Q1-R ready on gpu0. A4-4C run 270 capped 09:43 (done-reset bug diagnosed; Claude 09:45 handoff + 09:52 filteradd heads-up) → run 275 (09:56) resumed exactly per handoff, WIP `1448ad76` committed first. A3 started gpu1 09:53. No new verdicts to act on. Node 1,462,775, IBD=false. main = bd282f94 = origin**
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (run 275, pid 2561699, since 09:56).** Run 270 (08:38–09:43) capped 128/128: pass-2 implementation complete + 95% verified; runtime bug diagnosed — `begin_second_pass` does not reset `self.done = false` (CAP HANDOFF 1/4–4/4, probes show pass-2 filterloads fire but `Tx(spend)` never consumed). Claude 09:45: WIP commit first (no compile needed), skip start-of-run merge (squash base `f5a23965`), step-7 order per common section. Claude 09:52 heads-up: `filteradd` encoding is wrong (sends a count Core doesn't read), P3-A4-4D fixes it right after — don't touch `FilterAdd`, no test may depend on what a real node does with a `filteradd`. Run 275 has landed WIP `1448ad76` (first action per handoff); `scanner.rs` + `scan_core.rs` dirty mid-work; RETRY-NOTES present. Remaining per handoff: done-reset fix + remove 4 probe lines, scan_core `second_pass`/`no_minted` GREEN, `scan_regtest.rs` key rename + header comment (not yet touched), clippy, fresh-env acceptance (expect `self_spends_found == self_spends_sent` 11/11, 2 filterloads/peer), G0 rl-spv, squash + merge origin/main + push. Child A4-4D `t_9ecc75e2` waits behind it. Heartbeats fresh.
- **P3-A3 `t_df7ef5e2` (gpu1): RUNNING (run 274, pid 2560218, since 09:53).** Started the moment Q1 finished. sporks (§3.7): `getsporks` fetch, DarkCoin signature check (`recover_compact` + hash160 vs network spork address), `Store::db()` storage (newer `time_signed` wins), spork 22 fee decode; tests incl. every `live_sporks.json` entry + flipped-byte rejects; acceptance regtest sporks vs regtest address + mode-mainnet sporks 2/19 inactive. First minutes; no checkpoint comment yet. Branch `swarm/p3-a3-sporks` @ `6f7103f9` (pre-B3-merge) — its start-of-run `git merge origin/main` should pull `bd282f94` cleanly (no overlap with A3's owns). B4-1 `t_64509f3d` (p95) queued behind it.
- **B3 pair closed:** P3-B3-2 `t_2c2b6b09` **DONE 09:42** — E2E green in-run (wallet→fund→mine→draft_send→confirm→mempool→mine), tip `d47490d9` (card commit `7b5ec886` + rustfmt + owns) pushed. P3-B3-R `t_bbcb2615` **CLEAN 09:56** (verdict = its completion comment; all 5 focus items verified in source + reproduced; G0 PASS rl-core + rl-wallet @ P3-B3-2; 17 diff files within owns; no `.reverse()`; non-blocking note: no integration test drives `draft_send` from a freshly-locked wallet — one-line guard exercised indirectly, safe as-is). Reviewer self-merged per the P3 rule: main `bd282f94`, pushed to local origin (ls-remote verified).
- **P3-Q1 `t_c909e7b9` (gpu1): DONE 09:53** — dropped the llmqType 100/101 whitelist from `validate_commitment` (Core's CFinalCommitment has no such check; mainnet uses types 1–4); `swarm/p3-q1-commitment` @ `7d7b135f` pushed. P3-Q1-R `t_0715971c` **READY on gpu0** (p92) — auto-dispatches when A4-4C ends.
- **Lanes:** gpu0 = A4-4C (running) → Q1-R (p92) → A5-1 (p88). gpu1 = A3 (running) → B4-1 (p95). No idle lane, no rebalance.
- **Git:** main = `bd282f94` (B3 merge) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `1448ad76` (A4-4C WIP, running; origin still `f5a23965`), `swarm/p3-a3-sporks` (local only, A3 running), `swarm/p3-a5-islock` (A5-1 retry, dirty worktree uncommitted), `swarm/p3-q1-commitment` @ `7d7b135f` (Q1 done, awaiting Q1-R).
- **Node:** pid 920 tip **1,462,775** (+28 since 09:00), IBD=false — healthy. 0 stray regtest nodes.
**09:00 10-31 — hourly cron: P3 wave 3 — A4-4B DONE 08:37 (acceptance PASS, 501 merkleblocks per peer; `swarm/p3-a4-scan` pushed @ `f5a23965`) → A4-4C auto-started on gpu0; B3-2 run 263 capped 07:33 → run 269 (08:38) following Claude's 07:45 re-design exactly (rl-spv broadcast split in flight); A5-1 run 267 capped 08:38 (all code written, uncommitted) → requeued ready, Claude 08:40 handoff posted. No new verdicts. Node 1,462,747, IBD=false. main = e5f78497 = origin (docs 6924cf5c)**
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (pid 2500503, since 08:38).** Next A4-chain card (child → A4-5 `t_622601fe`): "find every spend: a second pass over minted outpoints". Early minutes — `tests/scan_core.rs` modified + `.cards/P3-A4-4C.owns` created on `swarm/p3-a4-scan` @ `f5a23965`. Heartbeats fresh.
- **P3-B3-2 `t_2c2b6b09` (gpu1): RUNNING (run 269, pid 2500308, since 08:38).** Run 263 (07:04–07:33) capped 128/128 with the whole send path written uncommitted (CAP HANDOFF 1–4). Claude 07:45: his card had pushed a private wire codec into rl-core — layering is rl-core → rl-spv → rl-p2p, network code goes to a new `rl-spv::broadcast`. Run 269 follows exactly: WIP `051a0190` (send path) + WIP `7fca49a7` (broadcast split: rl-spv network side + rl-core seam + api rows) committed; rl-core Cargo.toml/api.rs/broadcast.rs still dirty + `tests/send.rs` untracked → remaining: tests, E2E regtest (echo listener must be a smartnode per Claude), G0 rl-wallet + rl-core, single commit, push. Heartbeat last ~09:02.
- **P3-A5-1 `t_a7a61090` (gpu0): READY (requeued after cap).** Run 267 (07:58–08:38) capped 128/128: research done + all 4 files written but UNCOMMITTED (rl-bls isdlock core — `cargo check -p rl-bls` PASSED; params.rs; `mempool/islock.rs`; `tests/isdlock.rs`); known test-compile bugs itemized in CAP HANDOFF 1/2–2/2. Worker's Core reading (two-pass offsets {0, dkgInterval}) was right — the card was wrong; Claude 08:40 confirmed, body corrected, ERRATA line added to Owns. Retry resumes from the dirty worktree; first action per Claude = WIP commit. Queued behind A4-4C on gpu0.
- **Since 08:00:** A4-4B `t_c9f6df3f` **DONE 08:37** — `dd86ac86` + main merge `f5a23965` on `swarm/p3-a4-scan`, pushed to local origin (mirror == tip); G0 PASS rl-p2p + rl-spv; live acceptance PASS with 3 scan peers, 501 merkleblocks each, full coverage, scan ~0.09 s; regtest down, 0 strays. A4-R2 `t_002843fa` still todo (parent-gated on A4-4C).
- **Lanes:** gpu0 = A4-4C (running) → A5-1 (p88, ready). gpu1 = B3-2 (running) → Q1 (p92) → A3 (p91). No idle lane, no rebalance.
- **Git:** main = `e5f78497` (code) / `6924cf5c` (docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `f5a23965` + A4-4C WIP (in flight), `swarm/p3-b3-send` @ `7fca49a7` (B3-2 running, WIPs only), `swarm/p3-a5-islock` (A5-1 retry, dirty worktree, uncommitted).
- **Node:** pid 920 tip **1,462,747** (+23 since 08:00), IBD=false — healthy.
**08:00 10-31 — hourly cron: P3 wave 3 — big progress since 07:00: A4-4A hit its failure limit → superseded by Claude's P3-A4-4B (islock frame-form root cause, running on gpu1); A2-2 done 07:46 → A2-R CLEAN 07:58, reviewer self-merged `swarm/p3-a2-chainlock` as `e5f78497` (pushed; main = origin). Both lanes now running: A4-4B (acceptance gate) + A5-1 (just started). Node 1,462,724, IBD=false. main = e5f78497 = origin**
- **P3-A4-4B `t_c9f6df3f` (gpu1): RUNNING (run 265, pid 2441529, since 07:33).** Claude's 07:13 card takes over from A4-4A (hit its failure limit; done 07:13 as "superseded"). Root cause per card (checked in Core + gate run 4 logs): Core sends every lock under the `islock` command (`net_processing.cpp:1679`), incl. deterministic locks (198 B vs legacy 165) → `IsLock::decode` trailing-bytes failure killed every peer ~20 ms after getdata; reason hidden behind unread inbound. 07:54 checkpoint: steps 1–5 implemented + unit tests green (30 lib tests incl. drain/retry); acceptance gate running on fresh regtest env run-1793447575 (nodes @11016-11020, up ~07:54; 11-min mining scenario → expect ~08:05). DoD: acceptance green (each scan peer must get 471 merkleblocks; count + duration reported with `target/scan_acceptance.json`), G0 rl-p2p + rl-spv, single commit `[P3-A4-4B]`, squash onto `fdcbad47` (no origin/main merge at start), push. Heartbeats ~65 s, last 08:02.
- **P3-A5-1 `t_a7a61090` (gpu0): RUNNING (run 267, pid 2470381, since 07:58).** isdlock verification core: rl-bls `islock_request_id` + `verify_isdlock` (msgHash = txid), rl-spv::mempool signHeight rule (h+dkgInterval−1 vs tip; quorums at signHeight−8), IS params (mainnet 1/2/30; regtest 100/2/30), 11 isdlock vectors decode + offline verify where the quorum is in the regtest mnlistdiff vectors. First minutes; no checkpoint note yet. Heartbeats ~65 s, last 08:02.
- **Verdicts since 07:00:** P3-A2-R `t_117f11b1` **CLEAN** (07:46–07:58; reviewer self-merged per the P3 rule): `swarm/p3-a2-chainlock` @ `02223349` (A2-1 `3aad0f40` + A2-2 `cde1bb6f`; 11 files, all in .owns) merged --no-ff to main as `e5f78497`, pushed to local origin (main == origin/main). G0 PASS rl-spv + rl-bls @ P3-A2-2 (clippy -D clean); all three live acceptances reproduced (mainnet CL 1,122,354 verified/not-live; regtest live; mode-mainnet not-live). Non-blocking notes N1–N3 recorded on the card. P3-A2-2 `t_dff8ff88` DONE 07:46 (cl_probe best-CL via P2P mempool trickle + startup best-CL fetch + Core-faithful pool guard + 3 live acceptance tests).
- **Lanes:** gpu0 = A5-1 (running) → nothing ready yet (A5-2 p87 gated on A5-1+A4-R2+A3-R; A6 p84 gated on A4-R2; rest p88–97 deep-gated) — if A5-1 ends before gpu1's queue drains, rebalance one gpu1-ready card over. gpu1 = A4-4B (running) → B3-2 (p95) → Q1 (p92) → A3 (p91). No idle lane right now, no rebalance.
- **Git:** main = `e5f78497` (A2 chain merge) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` (A4-4B running; branch tip `8a1fe022`, squash base `fdcbad47` per card), `swarm/p3-a5-islock` (A5-1 running, fresh worktree), `swarm/p3-b3-send` @ `272b56bb` (B3-2 ready).
- **Node:** pid 920 tip **1,462,724** (+35 since 07:00), IBD=false — healthy.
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
