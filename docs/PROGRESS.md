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

**13:00 10-31 — hourly cron: quiet hour, both review pairs closed out — A3-R CLEAN 12:34 → reviewer self-merged `swarm/p3-a3-sporks` @ `fb7f243d` into main as `93e277aa`; Q1-R CLEAN 12:49 (rebalanced gpu0→gpu1 at 12:38) → self-merged `swarm/p3-q1-commitment` @ `7d7b135f` as `c9e17363` (both pushed; ls-remote verified). B4-1 DONE 12:21 (run 278; commit `fd99d1c2` + docs merge `08589562`, G0 PASS rl-core) → child B4-2 `t_b88089bd` todo, parent-gated on A5-R `t_77a1582c`. A4-4C run 277 capped 12:35 → run 280 (12:35) resumed on Claude's 12:40 instructions (cs.rs compact-size root cause); fresh env run-1793465417 up since 12:50, acceptance in flight (tip 470). A5-1 run 282 (12:49) on gpu1 after the 12:38 rebalance. Node pid 1165 tip 1,462,866 (+29), IBD=false. main = c9e17363 = origin**
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (run 280, pid 96746, since 12:35).** Run 277 (11:15–12:35) capped 128/128 mid-debug of the `second_pass_finds_spend_missed_by_filter_timing` hang (WIP `1448ad76` + WIP2 `9fe806c9` on disk). Run 280 picked up Claude's 12:40 instructions verbatim: WIP-commit those edits first (no compile needed), skip the start-of-run merge (squash base `f5a23965`), fix the real root cause in `cs.rs` — compact-size mismatch (the 4B→5B boundary is off by one → misframed scan request → Core disconnects the peer ~20 ms in → the "hang") — then `regtest down` before a fresh `up` and acceptance. Env run-1793465417 up since 12:50 (tip 470, `rl_env _serve` keepalive active, framework log writing every 30 s as of 13:18). Heartbeats fresh as of ~13:02; acceptance in flight, not stuck.
- **P3-A5-1 `t_a7a61090` (gpu1): RUNNING (run 282, pid 144499, since 12:49).** Rebalanced worker-gpu0→worker-gpu1 at 12:38 (lane balance after B4-1/Q1-R). Resumes run 267's CAP HANDOFF (08:38: all 4 files written but UNCOMMITTED — rl-bls isdlock core, params.rs, mempool/islock.rs, tests/isdlock.rs; known test-compile bugs itemized 1/2–2/2); Claude edited the card body 12:40–12:42 after the cap. First steps of run 282; worktree `_serve` daemon present (nodes on demand). Heartbeats fresh as of ~12:54.
- **P3-B4-1 `t_64509f3d` (gpu1): DONE 12:21 (run 278, 11:42–12:21)** — rl-core query rows 526/531/536/541/574 + `TxStatus` contract change (Unverified/Conflicted/Dropped); commit `fd99d1c2` + docs-only origin/main merge `08589562`; G0 PASS rl-core; pushed to local origin (ls-remote verified). Its regtest env (run-1793463638, tip 172) is kept warm under `rl_env.py _serve` for B4-2's reuse — harness design, not a stray. Child **P3-B4-2 `t_b88089bd`: TODO**, parent-gated on A5-R `t_77a1582c` (todo, waits on A5-1).
- **Verdicts since 12:00:** P3-A3-R `t_00fc8325` **CLEAN** (12:21–12:34 on gpu1; verified `fb7f243d` + test fix `63cb694c`, all 26 changed files in owns, sporks 7/7 reproduced incl. 96 s live acceptance, G0 PASS rl-spv + rl-primitives, non-blocking notes N1–N4 recorded). Reviewer self-merged per the P3 rule: main **`93e277aa`**, pushed (ls-remote verified). P3-Q1-R `t_0715971c` **CLEAN** (12:38–12:49 on gpu1; llmqType 100/101 whitelist drop matches Core — CFinalCommitment has no such check, mainnet uses types 1–4; 3 commits all in owns; G0 PASS rl-spv + rl-bls @ `7d7b135f`). Self-merged as **`c9e17363`** (merges `93e277aa`, no conflicts), pushed (ls-remote verified). Nothing left for the coordinator to merge.
- **Lanes:** gpu0 = A4-4C (running, run 280) → child `t_2b501679` queued. gpu1 = A5-1 (running, run 282) → A5-R (todo, parent-gated) → B4-2 (todo, gated on A5-R). Ready queue empty; no rebalance.
- **Git:** main = `c9e17363` (Q1 merge atop `93e277aa` A3 merge) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `9fe806c9` (A4-4C running; origin still `f5a23965`), `swarm/p3-a5-islock` (A5-1 running, dirty worktree uncommitted), `swarm/p3-b4-core` @ `fd99d1c2` (B4-1 done; review later in the B4 chain).
- **Node:** pid **1165** tip **1,462,866** (+29 since 12:00), IBD=false — healthy. Warm regtest envs: p3-a4-scan run-1793465417 (A4-4C acceptance, live), p3-b4-core run-1793463638 (keepalive for B4-2); no strays.
**12:00 10-31 — hourly cron: A3 closed out after the power-off — run 276 (11:15–11:22) followed Claude's 11:15 note and also root-caused its own failing live acceptance (test polled a "chainlock" key the status verb never emits; it reports "tip_chainlock") → fixed the test (`63cb694c`), re-ran the full gate green (sporks 7/7 incl. 96 s live acceptance; G0 PASS rl-spv + rl-primitives), merged docs-only origin/main (`a41eaaf2`), pushed `swarm/p3-a3-sporks` @ `fb7f243d` to local origin (ls-remote verified); regtest down, 0 strays. A3-R `t_00fc8325` (p91) now READY on gpu1. B4-1 auto-started on gpu1 11:42 (run 278). A4-4C run 277 ~47 min in: WIP2 `9fe806c9` (done-reset fix + probes) landed, `scan_regtest.rs` now touched, actively debugging a >60 s hang in the new `second_pass` test (probe/hang runs 11:57–12:00; heartbeats fresh). No new verdicts, no CHANGES REQUESTED. Node pid 1165 tip 1,462,837 (+26), IBD=false. main = bd282f94 (code) / a41eaaf2 (docs) = origin**
- **P3-A3 `t_df7ef5e2` (gpu1): DONE 11:22.** Per Claude's 11:15 note plus the self-found test fix (`63cb694c`); gates green, branch tip `fb7f243d` pushed to local origin (verified). **P3-A3-R `t_00fc8325` (p91): READY on gpu1**, queued behind B4-1.
- **P3-B4-1 `t_64509f3d` (gpu1): RUNNING (run 278, pid 16074, since 11:42).** Picked up the moment A3 ended; rl-core query rows 526/531/536/541/574 + `TxStatus` contract change (Unverified/Conflicted/Dropped), first ~20 min. Heartbeats fresh.
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (run 277, pid 914, since ~11:15).** Tracking Claude's 11:15 instructions: WIP `1448ad76` + WIP2 `9fe806c9` (done-reset fix + debug probes) committed; `scanner.rs`/`scan_core.rs`/`scan_regtest.rs` dirty. New `second_pass_finds_spend_missed_by_filter_timing` test hangs >60 s (EXIT=143, marker run 12:00); iterating with probe runs. Active, not stuck.
- **Lanes:** gpu0 = A4-4C (running) → Q1-R (p92) → A5-1 (p88). gpu1 = B4-1 (running) → A3-R (p91). Both lanes busy, no rebalance.
- **Git:** main = `bd282f94` (code) / `a41eaaf2` (docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `9fe806c9` (WIP2, running; origin still `f5a23965`), `swarm/p3-a3-sporks` @ `fb7f243d` (done, on origin, awaiting A3-R), `swarm/p3-q1-commitment` @ `7d7b135f` (Q1 done, awaiting Q1-R), `swarm/p3-a5-islock` (A5-1 retry, dirty worktree uncommitted), `swarm/p3-b4-core` (B4-1 running, local only).
- **Node:** pid **1165** tip **1,462,837** (+26 since 11:00), IBD=false — healthy. 0 stray regtest nodes.
**11:00 10-31 — hourly cron: PC powered off at 10:42 killed runs 274/275 (reclaimed, not card failures — Claude posted resume instructions 11:13). Machine rebooted 11:14; node auto-relaunched (pid 1165, tip 1,462,811, IBD=false); both cards restarted on fresh runs tracking Claude's comments. A3 is code-complete pre-power-off (card commit `06cc761e` + merge `3f446791`) — run 276 only needs gates + push + complete. A4-4C run 277 resumed mid-fix (WIP `1448ad76` + dirty scanner/scan_core). No new verdicts. main = bd282f94 = origin**
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (run 277, pid 914, since ~11:15).** Run 275 (09:56) died in the power-off mid-fix — work on disk exactly as Claude described (verified): WIP `1448ad76` + dirty `scanner.rs`/`scan_core.rs` + `RETRY-NOTES-P3-A4-4C.md`. Claude 11:15: commit those edits as WIP first (no compile needed), skip the start-of-run merge (squash base `f5a23965`), `regtest down` before any `up` (old env died in the shutdown), then carry on the 09:50 plan (done-reset fix + probe removal, scan_core GREEN, `scan_regtest.rs` key rename + header fix, clippy, fresh-env acceptance expecting `self_spends_found == self_spends_sent` 11/11 + 2 filterloads/peer, G0 rl-spv, squash + merge + push). Child A4-4D `t_9ecc75e2` queued behind it. Heartbeats fresh.
- **P3-A3 `t_df7ef5e2` (gpu1): RUNNING (run 276, pid 915, since ~11:15).** Run 274 (09:53) died in the power-off but the card was code-complete before it: commit `06cc761e` [P3-A3] + origin/main merge `3f446791`, tree clean (verified). Claude 11:15: don't squash or merge again, skip the start-of-run merge; `regtest down` first if an env is recorded (its processes died in the shutdown); then G0 rl-spv + rl-primitives, push `swarm/p3-a3-sporks` to local origin, complete. B4-1 `t_64509f3d` (p95) queued behind it. Heartbeats fresh.
- **Lanes:** gpu0 = A4-4C (running) → Q1-R (p92) → A5-1 (p88). gpu1 = A3 (running) → B4-1 (p95). No idle lane, no rebalance.
- **Git:** main = `bd282f94` (B3 merge) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `1448ad76` (+dirty, running), `swarm/p3-a3-sporks` @ `3f446791` (code complete, gates pending; branch not yet on origin), `swarm/p3-a5-islock` (A5-1 retry, dirty worktree uncommitted), `swarm/p3-q1-commitment` @ `7d7b135f` (Q1 done, awaiting Q1-R).
- **Node:** pid **1165** (auto-relaunched 11:14 after the reboot; was pid 920 before the power-off) tip **1,462,811** (+36 since 10:00), IBD=false — healthy. 0 stray regtest nodes.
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
