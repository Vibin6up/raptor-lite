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

**18:00 10-31 — hourly cron: T3-R2 CLEAN 17:27 (run 293, gpu0) → reviewer self-merged `swarm/p3-t3-agent-cli` @ `3c92ac6e` into main as `da5be2cf` and pushed to local origin (ls-remote verified) — P3-T3 lane closed, nothing left for the coordinator. A4-5 run 288 capped 17:23 (CAP HANDOFF: scanner.rs full per §5.8 + scan_core green; scan_hardening.rs ~26 KB/4 tests written, one syntax error at line 328) → Claude 17:27 retry note (WIP-commit first, skip base check, paren fix) → run 294 (since 17:27): single card commit `41f48847` over the main tip + main merge `5508a276` (order safe, no crossing), G0 gate running in background (full rl-spv incl. live regtest run-1793482577), heartbeats fresh every minute through 18:02. W2 runs 290/292 capped (16:16 / 17:00, 128/128) → run 295 (since 17:36) is the LAST retry before the dispatcher parks: `5e1437c6` wire_effect.rs (97 files — every outbound command proven by effect), corpus gap filled (isdlock/clsig/tx frames, LOCK re-locked), finding 5 corrected (Core DOES serve lock frames on GETDATA); Claude's add-on RL_WIRE_CAPTURE opt-in (proofs always run, only file writes gated) landed `68458de8`, smoke green 93 s corpus untouched, env restarted run-1793482776, main merged `79c428bc`, owns + A4-4D Reject-consumer fixes `f31bd392` committed and pushed (worker's own mid-run push); gates rl-p2p→rl-spv running in background. No CHANGES REQUESTED, no blocked cards, no starvation. Node pid 1165 tip 1,463,007 (+32), IBD=false. main = da5be2cf = origin**
- **P3-T3-R2 `t_7ea9247e` (gpu0): DONE 17:27 (run 293, 16:19–17:27).** VERDICT **CLEAN** (cmt 17:27): fix `3c92ac6e` verified (api keeps `[u8; 32]` array types, core grep file-glob finds `src/net_processing.cpp`, no-match still exits 1, N1 count unchanged), acceptance 26/26 re-run, G0 tools-only PASS, diff == P3-T3.owns. Self-merged per the P3 rule: `--no-ff` → main **`da5be2cf`** (base `9962be99`, moved docs-only — no overlap), pushed to local origin (ls-remote confirmed), tree clean. P3-T3 lane closed.
- **P3-A4-5 `t_622601fe` (gpu0): RUNNING (run 294, pid 495964, since 17:27).** Run 288 (15:27–17:23) capped 128/128 with a full CAP HANDOFF (cmt 471/472): `scanner.rs` complete per §5.8 (pass chain, missing-tx defence with third-peer re-scan, growth accounting, reload cadence), `scan_core` all green; `scan_hardening.rs` (~26 KB, 4 tests) written with one syntax error at line 328. Claude 17:27: WIP-commit first, skip the base check (a merge now would cross the squash to `6a767677`), fix `items: &[Vec<u8>>)` → `&[Vec<u8>])`. Run 294: single card commit `41f48847` sits on main tip `da5be2cf`, then main merge `5508a276` — squash before merge, so no crossing despite the skipped-check wording; tree clean; G0 gate running in background (full rl-spv incl. live regtest env run-1793482577, up ~17:36). Heartbeats fresh every minute through 18:02.
- **P3-W2 `t_29e12110` (gpu1): RUNNING (run 295, pid 477927, since 17:36) — LAST retry before the dispatcher parks the card.** Runs 290/292 (16:16 / 17:00) both capped 128/128. Handoff 17:36: `5e1437c6` (97 files) — `wire_effect.rs` proves every outbound command by effect on the live smartnode (getdata round-trips incl. ISDLOCK→isdlock + CLSIG→clsig frames, getsporks vs `spork show`, getaddr trickle-gated); corpus gap filled (isdlock/clsig/tx frames captured, LOCK.sha256 re-locked); WIRE-AUDIT.md finding 5 corrected (Core DOES serve lock frames on GETDATA — protocol.cpp:282-286); `.cards/P3-W2.owns` created. Claude's add-on: RL_WIRE_CAPTURE opt-in — proofs run on every test, only `test-vectors/` writes gated; do not re-capture. Run 295: flag commit `68458de8` (clippy/fmt clean), smoke green (wire_effect 93 s, corpus untouched), env restarted (run-1793482776), main merged `79c428bc`, owns + A4-4D Reject-consumer fixes `f31bd392` committed and pushed to local origin (worker's own mid-run push — final push will supersede); gates rl-p2p → rl-spv running in background (>10 min). Heartbeats fresh every minute through 18:02.
- **Lanes:** gpu0 = A4-5 (running, run 294; G0 gate in background) → A4-6 `t_233ea67b` (todo; parent A4-5) → A4-R2 `t_002843fa` (todo; parent A4-6). gpu1 = W2 (running, run 295; gates in background) → W-R `t_5a58f600` (todo; parents A4-R2 + W2). P3-I `t_083fa0fc` stays parent-gated (19 parents incl. every review card). Both lanes busy; no rebalance.
- **Git:** main = `da5be2cf` (T3 merge; code + docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `6a767677` on origin (local worktree tip `5508a276`, running — push due at completion), `swarm/p3-wire-audit` @ `f31bd392` (W2 running), `swarm/p3-a5-islock` @ `e76be273`, `swarm/p3-b4-core` @ `08589562`.
- **Node:** pid **1165** tip **1,463,007** (+32 since 17:00), IBD=false — healthy. Regtest envs: p3-a4-scan run-1793482577 (A4-5 gate, up ~17:36), p3-wire-audit run-1793482776 (W2 gates, up ~17:40); p3-b4-core keepalive retained for B4-2.

**17:00 10-31 — hourly cron: T3-R verdict CHANGES REQUESTED 16:16 (F1 blocking: agent-cli `api` truncates signatures at the `;` inside `[u8; N]` types — cmt 464) → Claude fixed it at `3c92ac6e` (+ a separate `core grep` glob false negative), pushed `swarm/p3-t3-agent-cli`, and replaced the card with re-review T3-R2 `t_7ea9247e` (READY on gpu0, queued behind A4-5); T3-R closed as superseded — no coordinator action. W2 run 290 capped 128/128 at 17:00 with a clean CAP HANDOFF (finding 5 rewritten: Core DOES have getdata handlers for lock-typed invs — net_processing.cpp:1859/:1867, so the wallet must getdata + BLS-verify; `wire_effect.rs` proves every outbound command by effect; fork's MurmurHash3 bloom math ported and validated vs Core vectors; WIP `b9ba2494`) → run 292 resumed at 17:00 exactly per the handoff. A4-5 run 288 (gpu0, since 15:27) implementing the scanner hardening, build active, heartbeats fresh every minute. No new CLEAN merges; no blocked cards; no starvation. Node pid 1165 tip 1,462,975 (+22), IBD=false. main = c9e17363 (code) / d68e3b9e (docs) = origin**
- **P3-T3-R `t_19aa208d` (gpu1): VERDICT CHANGES REQUESTED 16:16 (run 289, 16:05–16:16).** F1 (blocking): `agent-cli api` cuts the signature at the first `;` → `pub fn sha256(data: &[u8]) -> [u8` (real: `[u8; 32]`) — hits Hash256/Hash160/pow_hash and friends. N1 (recorded, non-blocking): `check`'s error count includes cargo summary lines. Everything else verified (all 11 subcommands on real targets, acceptance 24/24, G0 tools-only PASS, diff == owns, no `.reverse()`). Worker blocked `needs_input` per the card contract. Claude 16:30: F1 fixed at `3c92ac6e` + the `core grep` file-glob false negative, pushed to local origin (ls-remote), wrote the re-review T3-R2, closed T3-R ("superseded by P3-T3-R2"). Coordinator created no cards (Roles).
- **P3-T3-R2 `t_7ea9247e` (gpu0): READY since 16:19.** Re-review checks only `3c92ac6e` (api shows `[u8; 32]`; `core grep` glob finds `src/net_processing.cpp`; no-match still exits 1); self-merges `swarm/p3-t3-agent-cli` on CLEAN. Queued behind A4-5 on gpu0.
- **P3-W2 `t_29e12110` (gpu1): RUNNING (run 292, pid 455624, since 17:00).** Run 290 (16:16–17:00) capped 128/128 at the last step with a full CAP HANDOFF (resume checklist = cmt 468): finding 5 + islock row rewritten — Core DOES have GETDATA handlers for CLSIG/ISLOCK/ISDLOCK (`net_processing.cpp:1859/:1867`, dispatch `protocol.cpp:282-286`); an inv is an unverified hash, the wallet must getdata + verify the BLS signature (same correction in `wire_capture.rs` doc; ERRATA checked clean); `wire_effect.rs` written + clippy clean (proves every outbound command by effect on the regtest smartnode: version/ping/getheaders incl. inclusive stop-hash/filterload+filterclear nFlags 0-1 via a PMT ExtractMatches port/mempool announce/getdata round trips incl. the lock frames/getmnlistd/getsporks/getaddr); the fork's bloom indexing ported exactly (`MurmurHash3(i·0xFBA4C795+nTweak,key) % (bytes·8)`, bloom.cpp:49 — NOT upstream double-SHA256) and validated against the pinned Core's `hash_tests.cpp` vectors. WIP `b9ba2494` (+ `5f2970b3` A4 merge). Remaining per handoff: live `wire_effect` run (captures isdlock/clsig frames), LOCK.sha256 update, `.cards/P3-W2.owns`, full gate, final commit. Regtest env run-1793480382 up ~16:59; heartbeats fresh through 17:03.
- **P3-A4-5 `t_622601fe` (gpu0): RUNNING (run 288, pid 404931, since 15:27).** Implementing the scan hardening: `scan/mod.rs` + `scanner.rs` modified, `.cards/P3-A4-5.owns` created; rl-spv build active (fingerprints updating since 16:20, sccache running). Heartbeats fresh every minute through 17:04:52. Not stuck.
- **Lanes:** gpu0 = A4-5 (running, run 288) → T3-R2 (READY) → A4-6 `t_233ea67b` (todo; gated on A4-R2). gpu1 = W2 (running, run 292) → W-R `t_5a58f600` (todo; gated on A4-R2 + W2). Both lanes busy; no rebalance.
- **Git:** main = `c9e17363` (code) / `d68e3b9e` (docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `6a767677` (A4 lane held till A4-R2), `swarm/p3-wire-audit` @ `9d76f8a6` (W1 done; W2 local WIP `b9ba2494`, running), `swarm/p3-t3-agent-cli` @ `3c92ac6e` (Claude's F1 fix; T3-R2 pending), `swarm/p3-a5-islock` @ `e76be273`, `swarm/p3-b4-core` @ `08589562`.
- **Node:** pid **1165** tip **1,462,975** (+22 since 16:00), IBD=false — healthy. Regtest envs: p3-wire-audit run-1793480382 (W2, up ~16:59); p3-b4-core keepalive retained for B4-2.

**16:00 10-31 — hourly cron: W1 DONE 16:04 (run 287, the last retry — Claude's 15:00 playbook worked: funded-tx inv→getdata→`tx` flow finally elicited (`tx_elicited=true`, `tx_frame_received=true`); double-spend race fired — quorum finality arrived as 5 ISDLOCK inv items (type 31), not dedicated frames; G0 PASS rl-p2p; single card commit `7fcc2407` + main sync merge `9d76f8a6` pushed to `swarm/p3-wire-audit`; regtest down, 0 strays). A4-4D DONE 15:26 (run 286, post-cap retry: rl-spv gate re-run green, card commit `723cbb13`, tip `6a767677` pushed ff `bda8314a`) → A4-5 `t_622601fe` picked up gpu0 at 15:27 (run 288). W2 `t_29e12110` auto-promoted READY (both parents done); Claude's new review card T3-R `t_19aa208d` (created 15:34, review agent-cli P3-T3) took gpu1 at 16:05 (run 289) — W2 queued behind it. No verdicts, nothing for the coordinator to merge (A4 lane held till A4-R2). Node pid 1165 tip 1,462,953 (+26), IBD=false. main = c9e17363 (code) / a6840a96 (docs) = origin**
- **P3-W1 `t_c487fd9e` (gpu1): DONE 16:04 (run 287, 14:49–16:04 — last retry).** relay=true handshake + harness clock verbs (fund/mine bump mocktime) released the `PushInventory` trickle gate → the funded-tx inv→getdata→`tx` flow elicited; the dedicated `clsig`/`islock` frames and `addr` weren't delivered under the mocked clock — recorded in WIRE-AUDIT.md with reasons (soft by design per the operator rule). G0 PASS rl-p2p (vectors LOCK 136 files, 83/83 owned files); single squashed card commit `7fcc2407` on `9c11560f` + docs-only main sync merge `9d76f8a6` pushed to `swarm/p3-wire-audit` (ls-remote verified); `WIRE-AUDIT.md` (all 61 Core commands + 5 findings incl. "locks ride on inv items — no GETDATA handler") + ERRATA appended (fRelayTxes handshake flag, varint 0x80 trap); `.cards/P3-W1.owns` folds A4-4B scope per the 14:55 note; corpus locked in `test-vectors/LOCK.sha256`; regtest torn down after the final capture, 0 strays. Worker self-completed 16:04:55 (run ended on the 128 cap immediately after; handoff confirms every artifact landed — no coordinator tail).
- **P3-A4-4D `t_9ecc75e2` (gpu0): DONE 15:26 (run 286, 14:48–15:26 — post-cap retry).** Finished run 284's tail: rl-spv gate re-run green (full suite + scan_regtest + filteradd_live, ~11 min); WIP `f7128b70` squashed into the single card commit `723cbb13`; merged docs-only origin/main (`6cbf72f3`, `a6840a96`) → tip `6a767677` pushed fast-forward to `swarm/p3-a4-scan` (origin `bda8314a..6a767677`, ls-remote verified); G0 PASS rl-spv @ P3-A4-4D + rl-p2p @ `723cbb13`; `.cards/P3-A4-4D.owns` folded A4-4C's lines per Claude 14:55; regtest down, 0 strays.
- **P3-A4-5 `t_622601fe` (gpu0): RUNNING (run 288, pid 404931, since 15:27).** Scan hardening: missing-tx defence, gap growth, filter reloads. Early stage; worktree clean on the A4-4D tip `6a767677` (no new test files yet); heartbeats fresh through 16:06. Not stuck.
- **P3-T3-R `t_19aa208d` (gpu1): RUNNING (run 289, pid 428594, since 16:05).** New review card created by Claude at 15:34 (review: agent-cli, P3-T3); picked up on gpu1 the moment W1 closed. First steps.
- **Lanes:** gpu0 = A4-5 (running, run 288) → A4-6 `t_233ea67b` (todo; gated on A4-R2). gpu1 = T3-R (running, run 289) → W2 `t_29e12110` (READY — both parents A4-4D + W1 now done; queued behind T3-R). Both lanes busy; no rebalance.
- **Git:** main = `c9e17363` (code) / `a6840a96` (docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `6a767677` (A4-4C + A4-4D done; lane held till A4-R2), `swarm/p3-wire-audit` @ `9d76f8a6` (W1 done), `swarm/p3-a5-islock` @ `e76be273` (A5-1 done; review A5-R later in the chain), `swarm/p3-b4-core` @ `08589562` (B4-1 done; B4-2 parent-gated on A5-R).
- **Node:** pid **1165** tip **1,462,953** (+26 since 15:00), IBD=false — healthy. Regtest envs: p3-b4-core keepalive retained for B4-2; the W1 and A4-4D envs are down — no strays.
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
