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

**15:00 10-31 — hourly cron: A4-4C DONE 14:11 (run 280; pass-2 acceptance 12/12 self-spends == sent, verdict PASS, cs.rs varint fix; G0 PASS rl-spv; card commit `bda8314a` pushed ff `f5a23965`→`bda8314a`, regtest down, 0 strays) → child A4-4D picked up gpu0 at 14:11. A4-4D run 284 capped 14:47 at the finish line (live acceptance GREEN 39 s; rl-p2p gate red only on the inherited A4-4F vectors LOCK) → worker asked to move main; Claude 14:55 refused (would land the A4 lane without A4-R2) and fixed the bookkeeping instead (WIP commit + fold A4-4C's .owns lines) → run 286 (since ~14:48): WIP `f7128b70` committed, rl-p2p gate PASS, rl-spv gate in background (scan_regtest + filteradd_live, since ~14:55). W1: runs 283/285 both capped (14:02 / 14:49 gave_up #2) — Reject codec fixed per Claude 14:20 (u8 code + tx/block hash, verified vs 3 live rejects), mainnet capture PASSED (2 real peers, spork×6 byte-exact), inv→getdata relay discovery; run 285's blocker = funded-tx inv never reached node1 (zombie peer slots). Run 287 (since ~14:49) is the last retry per Claude 15:00: mocktime frozen → PushInventory trickle never fires; fund via `regtest fund` / advance with `mine` instead of sleeping; record any unprovokable command and move on. Worker: fresh env run-1793472742 up 14:52, WIP `74ecbdb8` (owns folded per 14:55), regtest corpus re-captured. No verdicts, nothing for the coordinator to merge (A4 lane held till A4-R2). Node pid 1165 tip 1,462,927 (+42), IBD=false. main = c9e17363 (code) / 6cbf72f3 (docs) = origin**
- **P3-A4-4C `t_20f0ab92` (gpu0): DONE 14:11 (run 280, 12:35–14:11).** Pass-2 finds every self-spend (12/12 == sent, verdict PASS; both filterloads accepted on all scan peers, zero Core exceptions) + non-canonical varint fix (cs.rs helpers used by FilterLoad + bloom); G0 PASS rl-spv; single card commit `bda8314a` pushed fast-forward to `swarm/p3-a4-scan` (origin `f5a23965`→`bda8314a`, ls-remote verified); regtest down, 0 strays; p0-04 untouched.
- **P3-A4-4D `t_9ecc75e2` (gpu0): RUNNING (run 286, pid 354854, since ~14:48).** FilterAdd single-element codec + `add_elements` one frame per element + 0xFD-boundary cs.rs helpers for session/spork; byte-exact tests + live test (39.11 s: empty filter → no match → filteradd hash160 → tx ff71a731… delivered). Run 284 (14:11–14:47) capped after live GREEN; gate red only on the inherited A4-4F vectors LOCK (unmerged lane work; `git diff HEAD -- test-vectors/` empty) — worker asked the coordinator to ff main to `bda8314a`; Claude 14:55 refused and fixed the bookkeeping instead (WIP commit + fold A4-4C's `.owns` lines, approved wider scope). Run 286: WIP `f7128b70` committed, owns updated, rl-p2p gate PASS; rl-spv gate in background (scan_regtest ~700 s + filteradd_live, since ~14:55). Heartbeats fresh through ~15:01. Not stuck.
- **P3-W1 `t_c487fd9e` (gpu1): RUNNING (run 287, pid 366145, since ~14:49) — last retry.** Runs 283/285 (capped 14:02 / 14:49, gave_up #2) made the real progress: Reject codec fixed per Claude 14:20 (u8 code + `Option<Hash256>` hash for tx/block; verified against 3 live rejects), mainnet capture PASSED (2 real peers → `test-vectors/wire/mainnet/`: version, mnauth 128B, spork×6 86B byte-exact vs CSporkMessage, getheaders 1061B, headers, addr, inv), Raptoreum relays new txs as inv→getdata not raw tx, regtest corpus grown; run 285's blocker = funded-tx inv never reached node1 (zombie peer slots in the 1.5 h env). Claude 15:00 (last-retry playbook): env root cause = frozen mocktime → `PushInventory` trickle never fires; fund via `cargo xtask regtest fund` (bumps mocktime 3 s/poll), advance with `mine`/mocktime instead of sleeping, stay on a smartnode, record any unprovokable command in WIRE-AUDIT.md and move on; fold A4-4B's owns per 14:55. Worker so far: fresh env run-1793472742 up 14:52, WIP `74ecbdb8` committed (owns folded), regtest vectors re-captured (inv-1.hex added). Heartbeats fresh through ~15:00.
- **Lanes:** gpu0 = A4-4D (running, run 286) → W2 `t_29e12110` (gated on A4-4D + W1). gpu1 = W1 (running, run 287) → W2. Ready queue empty; no rebalance.
- **Git:** main = `c9e17363` (code) / `6cbf72f3` (docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `bda8314a` (on origin; local WIP `f7128b70`, running), `swarm/p3-a5-islock` @ `e76be273` (A5-1 done; review A5-R later in the chain), `swarm/p3-wire-audit` (local WIP `74ecbdb8`, running; not on origin), `swarm/p3-b4-core` @ `fd99d1c2` (B4-1 done; B4-2 parent-gated on A5-R).
- **Node:** pid **1165** tip **1,462,927** (+42 since 14:00), IBD=false — healthy. Regtest envs: p3-a4-scan run-1793471712 (A4-4D gates, up ~14:35), p3-wire-audit run-1793472742 (W1 captures, up ~14:52); p3-b4-core keepalive retained for B4-2.
**14:00 10-31 — hourly cron: A5-1 DONE 13:21 (run 282, gpu1; `swarm/p3-a5-islock` @ `e76be273` on origin, G0 PASS rl-bls+rl-mempool, all 11 vectors verified incl. islock_txid byte-match) → its lane picked up W1 (wire audit) at 13:29 (run 283); Claude relinked W1's parent A4-4D→A4-4B so it runs parallel to A4-4C. A4-4C run 280 (gpu0, since 12:35) in acceptance phase after the cs.rs compact-size fix (fresh env run-1793469051 up ~13:50). No verdicts, no CHANGES REQUESTED, nothing for the coordinator to merge (A5-R/B4-2 still gated via A4-R2←A4-6). Node pid 1165 tip 1,462,885 (+19), IBD=false. main = c9e17363 = origin**
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (run 280, pid 96746, since 12:35).** cs.rs root-cause fix landed per Claude's 12:40 instructions (compact-size 4B→5B boundary off-by-one + FilterLoad encode/decode call sites); now in acceptance: fresh regtest env run-1793469051 up ~13:50 (node start 13:51, framework log writing through ~14:02), `scan_acceptance.json` written 13:40. Worktree @ `4633d866` (2 ahead of origin `f5a23965`, unmerged till review; only `.cards/P3-A4-4C.owns` dirty). Heartbeats fresh (~14:02). Not stuck.
- **P3-A5-1 `t_a7a61090` (gpu1): DONE 13:21 (run 282, 12:49–13:21).** Finished the 08:38 CAP HANDOFF: `swarm/p3-a5-islock` @ `e76be273` pushed to local origin (ls-remote verified); G0 PASS rl-bls + rl-mempool at commit, all 11 vectors verified incl. islock_txid byte-match vs Core's CHashWriter and both sign paths; ERRATA entry added; regtest stopped clean, no stray processes. Review A5-R `t_77a1582c` stays parent-gated on A5-2 `t_e6437829` (waits on A4-R2 `t_002843fa`).
- **P3-W1 `t_c487fd9e` (gpu1): RUNNING (run 283, pid 210482, since 13:29).** New card (wire audit: every command's actual inbound bytes vs Core send sites). First WIP commit `63784ce0`: rejects the 3-field codec (Core send sites are 3-arg), pubs version_payload/decode_version/mn_auth_challenge. Merged origin/p3-a4-scan into its tree (`9c11560f`); regtest env run-1793469295 up 13:54 (log 13:55), target dir active 13:56. Heartbeats fresh (~14:02). Child W2 `t_29e12110` gated on W1 + A4-4D.
- **Lanes:** gpu0 = A4-4C (running) → A4-4D (todo). gpu1 = W1 (running) → W2 (todo). Everything else parent-gated (A5-2 ← A4-R2 ← A4-6; A5-R ← A5-2; B4-2 ← A5-R). Ready queue empty; no rebalance.
- **Git:** main = `c9e17363` = local bare origin. Unmerged till review: `swarm/p3-a4-scan` (local `4633d866`; origin still `f5a23965`), `swarm/p3-a5-islock` @ `e76be273` (done, its review A5-R later in the chain), `swarm/p3-wire-audit` @ `63784ce0` (W1 running, WIP), `swarm/p3-b4-core` @ `fd99d1c2`.
- **Node:** pid **1165** tip **1,462,885** (+19 since 13:00), IBD=false — healthy. Warm regtest envs: p3-a4-scan run-1793469051 (A4-4C acceptance, live), p3-wire-audit run-1793469295 (W1 captures); p3-b4-core keepalive retained for B4-2.
**13:00 10-31 — hourly cron: quiet hour, both review pairs closed out — A3-R CLEAN 12:34 → reviewer self-merged `swarm/p3-a3-sporks` @ `fb7f243d` into main as `93e277aa`; Q1-R CLEAN 12:49 (rebalanced gpu0→gpu1 at 12:38) → self-merged `swarm/p3-q1-commitment` @ `7d7b135f` as `c9e17363` (both pushed; ls-remote verified). B4-1 DONE 12:21 (run 278; commit `fd99d1c2` + docs merge `08589562`, G0 PASS rl-core) → child B4-2 `t_b88089bd` todo, parent-gated on A5-R `t_77a1582c`. A4-4C run 277 capped 12:35 → run 280 (12:35) resumed on Claude's 12:40 instructions (cs.rs compact-size root cause); fresh env run-1793465417 up since 12:50, acceptance in flight (tip 470). A5-1 run 282 (12:49) on gpu1 after the 12:38 rebalance. Node pid 1165 tip 1,462,866 (+29), IBD=false. main = c9e17363 = origin**
- **P3-A4-4C `t_20f0ab92` (gpu0): RUNNING (run 280, pid 96746, since 12:35).** Run 277 (11:15–12:35) capped 128/128 mid-debug of the `second_pass_finds_spend_missed_by_filter_timing` hang (WIP `1448ad76` + WIP2 `9fe806c9` on disk). Run 280 picked up Claude's 12:40 instructions verbatim: WIP-commit those edits first (no compile needed), skip the start-of-run merge (squash base `f5a23965`), fix the real root cause in `cs.rs` — compact-size mismatch (the 4B→5B boundary is off by one → misframed scan request → Core disconnects the peer ~20 ms in → the "hang") — then `regtest down` before a fresh `up` and acceptance. Env run-1793465417 up since 12:50 (tip 470, `rl_env _serve` keepalive active, framework log writing every 30 s as of 13:18). Heartbeats fresh as of ~13:02; acceptance in flight, not stuck.
- **P3-A5-1 `t_a7a61090` (gpu1): RUNNING (run 282, pid 144499, since 12:49).** Rebalanced worker-gpu0→worker-gpu1 at 12:38 (lane balance after B4-1/Q1-R). Resumes run 267's CAP HANDOFF (08:38: all 4 files written but UNCOMMITTED — rl-bls isdlock core, params.rs, mempool/islock.rs, tests/isdlock.rs; known test-compile bugs itemized 1/2–2/2); Claude edited the card body 12:40–12:42 after the cap. First steps of run 282; worktree `_serve` daemon present (nodes on demand). Heartbeats fresh as of ~12:54.
- **P3-B4-1 `t_64509f3d` (gpu1): DONE 12:21 (run 278, 11:42–12:21)** — rl-core query rows 526/531/536/541/574 + `TxStatus` contract change (Unverified/Conflicted/Dropped); commit `fd99d1c2` + docs-only origin/main merge `08589562`; G0 PASS rl-core; pushed to local origin (ls-remote verified). Its regtest env (run-1793463638, tip 172) is kept warm under `rl_env.py _serve` for B4-2's reuse — harness design, not a stray. Child **P3-B4-2 `t_b88089bd`: TODO**, parent-gated on A5-R `t_77a1582c` (todo, waits on A5-1).
- **Verdicts since 12:00:** P3-A3-R `t_00fc8325` **CLEAN** (12:21–12:34 on gpu1; verified `fb7f243d` + test fix `63cb694c`, all 26 changed files in owns, sporks 7/7 reproduced incl. 96 s live acceptance, G0 PASS rl-spv + rl-primitives, non-blocking notes N1–N4 recorded). Reviewer self-merged per the P3 rule: main **`93e277aa`**, pushed (ls-remote verified). P3-Q1-R `t_0715971c` **CLEAN** (12:38–12:49 on gpu1; llmqType 100/101 whitelist drop matches Core — CFinalCommitment has no such check, mainnet uses types 1–4; 3 commits all in owns; G0 PASS rl-spv + rl-bls @ `7d7b135f`). Self-merged as **`c9e17363`** (merges `93e277aa`, no conflicts), pushed (ls-remote verified). Nothing left for the coordinator to merge.
- **Lanes:** gpu0 = A4-4C (running, run 280) → child `t_2b501679` queued. gpu1 = A5-1 (running, run 282) → A5-R (todo, parent-gated) → B4-2 (todo, gated on A5-R). Ready queue empty; no rebalance.
- **Git:** main = `c9e17363` (Q1 merge atop `93e277aa` A3 merge) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `9fe806c9` (A4-4C running; origin still `f5a23965`), `swarm/p3-a5-islock` (A5-1 running, dirty worktree uncommitted), `swarm/p3-b4-core` @ `fd99d1c2` (B4-1 done; review later in the B4 chain).
- **Node:** pid **1165** tip **1,462,866** (+29 since 12:00), IBD=false — healthy. Warm regtest envs: p3-a4-scan run-1793465417 (A4-4C acceptance, live), p3-b4-core run-1793463638 (keepalive for B4-2); no strays.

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
