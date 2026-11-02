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

**13:45 11-02 — P3-G6 `t_9c66cee7` (gpu1): DONE — phase-3 gate GREEN, tag `phase-3`.** Single run on main `429a3d0d` (P3-G-R4 merge), exit 0 @ 13:42. Pre-gate quick steps green (fmt/clippy/doc/deny @ `429a3d0d`). G1 PASS: fmt/clippy/doc/deny, deps 13-vs-30 allowlist, unsafe 12 crates (FFI confined), 227 vector files vs LOCK, regtest E2E + rl-cli live-harness e2e (529.05 s fresh harness). fuzz-smoke 4×60 s no crash (header, pmt, p2p_frame, dumpwallet); it rewrote the two fuzz `Cargo.lock` files — included per card. mainnet-ro all sections PASS @ tip 1,464,289: p2p 18/18 (530 ms), sync 9.8 s, checkpoints 152/152, sml 56 quorums @ 1,464,281, chainlock h1,122,354 verified not-live (steady state), watch full-history 1,464,296 blocks Electrum-matched (37.7 min wall, budget nightly-only), bloom; birthday restore ran in-gate for the first time — 1,987 ms < 60 s enforced budget (P3-G-F3). mainnet-spend PASS — first real-spend cycle inside a gate: faucet floor wallet-wide 49,849,995,331 sats ≥ 10 RTM (P3-G-F3), receive b73727c5 pending 60 s / confirmed 316 s / Final 974 s, node gettransaction cross-check at 6 confs; send 4fd355de 0.5 RTM fee 452 sats Final 1,995 s, node confirms receipt 50,000,000 sats; 1,995 s within the 90-min (5,400 s) budget (P3-G-F4). bench 7/7 budgets pass. Earlier gate failures (all fixed + merged): P3-G — `rl-cli` not on PATH at mainnet-spend (no funds moved; the throwaway-wallet check then found P3-G-F1's fresh-wallet startup bug → merged 70fa6d22); P3-G2 — G1 doc step: a rustdoc link P3-G-F1 added pointed at private `pinned_height` (doc-only fix on main); P3-G3 — `rl-cli send` exit 3, no broadcaster wired without `--connect` → P3-G-F2 (3300b11e); P3-G4 — cargo-deny RUSTSEC-2026-0433, pulldown-cmark 0.13.5→0.13.6 (Cargo.lock-only); P3-G5 — faucet floor counted only the `rl-test-faucet` label while change sat unlabeled, and the birthday restore was skipped (env had no birthday; `date_to_height` called an RPC Core lacks) → P3-G-F3 (57034edf); P3-G-S — standalone spend proved the send (broadcast + confirmed) but the 40-min budget ran out before Final → P3-G-F4 90-min (429a3d0d). The suite waits for Final at 6 confirmations within 90 minutes; Michael's 11-02 2-confirmation rule was posted 25 s after P3-G-F4 finished and is NOT in this gate — still to come. Report `reports/PHASE_3_REPORT.md` filled + `docs/cards/P3.md` copied from staging + this entry + both fuzz locks = ONE commit; main + tag pushed to LOCAL bare origin only (Michael's GitHub step remains).
**20:00 11-01 — hourly cron: B4-R2 `t_fad41578` closed 19:34 (run 369) — verdict CHANGES REQUESTED, cmt 630 (posted 19:32): F1 (BLOCKING) cross-process `Locked` replay on a persisted `Unverified` row → `InvalidTransition` → `cmd_sync` retries `spv_startup` forever (repro test in scratch `repro-p3-b4-r2`); N1 bloom false-positive → warning only (non-blocking); N2 `wip` suffix on B4-5's subject; N3 main advanced one docs commit (fix worker merges origin/main). Everything else green: G0 ×4, full E2E 527.32 s @ `094db4b0`, ownership/.reverse()/deps checks clean. Claude closed the pair: fix stays in `spv.rs` (`on_instant_lock` guard pinned by ledger_props.rs), wrote P3-B4-F1 + P3-B4-R3. P3-B4-F1 `t_8e2e416b` (gpu1, run 370) CLOSED 20:01 (exit 0) — fix per Claude's decisions (cache miss → read raw tx from the ledger's `transactions.raw` + `SeenUnconfirmed{peers:2}` + `InstantLocked`; missing raw tx warns and skips; `on_instant_lock` untouched; regression test red→green + doc comment corrected); `cargo test -p rl-core` fully green; fresh-harness G0: rl-core PASS + rl-cli PASS (full E2E 523.73 s); single commit `65826007 [P3-B4-F1]` (trailer `Card: P3-B4-F1`), origin/main merged (no-op), pushed to local origin (`094db4b0..65826007`), `regtest down` 0 strays. P3-B4-R3 `t_a00b0437` (gpu1, since ~20:02, pid 3653851) RUNNING — scoped re-review of `094db4b0..HEAD` (fix stays in spv.rs, raw-tx read, warn-not-error; G0 rl-core+rl-cli); on CLEAN it merges `swarm/p3-b4-cli` itself (P3 rule) — coordinator hands-off until a verdict posts. P3-I `t_083fa0fc` parent-gated behind R3. Lanes: gpu0 IDLE — ready queue empty ⇒ no starvation, no rebalance. Node pid 1165 tip 1,463,807 (+26). Git: main = `7fcc6a47` (docs) = local bare origin; `swarm/p3-b4-cli` = `65826007` (bare + worktree, unmerged till R3 CLEAN); tree clean. Docs → local origin**
**19:00 11-01 — hourly cron: B4-12 `t_b76e346d` (gpu1) closed 18:44 (run 367, pid 3458356) — E2E twice on fresh harnesses, all four scenarios green (524.89 s / 527.35 s, outputs in comments 627/629); G0 PASS x4 (rl-spv/rl-core/rl-cli/xtask @ P3-B4-12), `scan_regtest_acceptance` ran live (674.51 s, no waiver); one code fix: nested `format!` in `live_regtest.rs:806` (clippy format_in_format_args, no behaviour change, posted why in cmt 628); squashed to single commit `3981f642`, merged origin/main clean (docs-only), pushed `swarm/p3-b4-cli` to local origin (`094db4b0`), regtest down 0 strays, exit 0. B4-R2 `t_fad41578` (gpu0, run 368, pid 3510734, since ~18:44): group review (B4-4..B4-12) in flight — fresh harness run-1793577457 up ~18:58 for the acceptance re-run (four E2E scenarios incl. reorg + Claude's 13:00 `SpvRuntime::on_event` replay items per cmt); heartbeats fresh (~19:01). On CLEAN the reviewer merges `swarm/p3-b4-cli` into main itself (P3 rule) — coordinator stays hands-off until a verdict posts. Lanes: gpu1 IDLE — ready queue empty (P3-I `t_083fa0fc` / P3-G `t_28867ab0` parent-gated behind B4-R2) ⇒ no starvation, no rebalance. No verdict yet, no CHANGES REQUESTED, no blocked cards. Node pid 1165 tip 1,463,781 (+35), IBD=false. Git: main = `6154dc34` (docs) = local bare origin; `swarm/p3-b4-cli` = `094db4b0` on bare (matches worker push); worktree clean. Docs → local origin**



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
