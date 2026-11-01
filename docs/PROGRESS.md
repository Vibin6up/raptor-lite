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

**00:00 11-01 — hourly cron: A4-R3 `t_1341995b` (gpu0) DONE 23:40 — verdict CLEAN (run 310, cmt 23:39): A4-6+A4-7 (`ffb4347b..0c729728`) verified read-only — oracle fails closed on every error path, 10226-only, single-SHA256 scripthash, zero `.reverse()`, silent-peer test red-on-base (~15 s)/green-on-HEAD (2.01 s), G0 PASS; N1–N3 non-blocking, incl. `rl_env.py` kill_stray_nodes unanchored-substring bug (p3-a4-review's regtest up/down SIGKILLs p3-a4-review2's nodes; suggested fix anchor `RUN_ROOT.rstrip('/') + '/'`). No merge per card body — A4-R2 merges the whole branch. A4-8 `t_2efd20c9` (gpu1) DONE 23:23 (run 309) — decoy-pad-to-design-fill landed as `eec745b2` (regression tests + ERRATA; gate green). A4-9 `t_69bff034` (gpu1) DONE 23:47 (run 311) — cherry-picked A4-8, mainnet acceptance scan_probe 208900–215000: electrum_match true, 23/23 payments + 5/5 spends, fp_observed 2137 (≥258 floor, <6101), 86.49 blk/s, G0 PASS incl. live scan_regtest_acceptance 689 s; `b6e05ac2` + `db63965b` pushed to local origin (ls-remote verified). A4-9's 147 defence warnings (none touch a watched script) = known bug `scanner.rs:1271-1287` → Claude cut A4-10 `t_5e946f02` (gpu0, RUNNING run 313 since 23:57 — warn only on real withholding, branch `swarm/p3-a4-fix` @ `db63965b`) + review A4-R4 `t_a7a53c70` (todo; merges after A4-R2); Claude 00:00 told A4-R2 not to hold its verdict for it. A4-R2 `t_002843fa` (gpu1, run 312 since ~23:47): mid-G0 (r2-gate 23:56; scan_regtest_acceptance running), then bounded mainnet re-run (fp floor ≥0.5% + <blocks_scanned) and on CLEAN merges whole `swarm/p3-a4-scan` into main + push. Lanes: gpu0 = A4-10 (running). gpu1 = A4-R2 (running) → W-M (todo, parent A4-R2) → A4-R4. Ready queue empty, nothing blocked, no rebalance. Node pid 1165 tip 1,463,196 (+38), IBD=false. Docs c4a18992 → local origin**
- **P3-A4-R3 `t_1341995b` (gpu0): DONE 23:40 (run 310, 22:42–23:40) — verdict CLEAN (cmt 23:39).** A4-6+A4-7 verified read-only from frozen tree `p3-a4-review2` @ `0c729728`: oracle fails closed (malformed id → Malformed, error object → Rpc, timeout/IO → typed; `electrum_match` never emits from a bad reply), 10226-only seeds + `--electrum` override only, single SHA256 scripthash (zero `.reverse()` in diff), spends in `expected` / `pre_range_spends` excluded from `extra`, both new deps genuinely used + allowlisted, silent-peer test proven red-on-base/green-on-HEAD, 34/34 tests, G0 PASS (rl-spv @ P3-A4-7). Non-blocking N1–N3: no unit test for the electrumx pure helpers; **`rl_env.py` kill_stray_nodes matches RUN_ROOT unanchored — sibling `p3-a4-review`'s regtest up/down SIGKILLs `p3-a4-review2`'s nodes (killed R3's nodes twice; fix: anchor `RUN_ROOT.rstrip('/') + '/'`)**; cross-binary env locking a latent flake source. No merge per card body — A4-R2 merges the whole branch.
- **P3-A4-8 `t_2efd20c9` (gpu1): DONE 23:23 (run 309, 22:27–23:23; run 307 capped 22:26 at 128/128).** Decoy padding per Claude 22:35 landed: each filter held at design fill at load (A4-9's JSON: 3 elements + 77 decoys), regression tests + ERRATA; single commit `eec745b2` [P3-A4-8] (not pushed — A4-9's lane live; gate green: fmt/clippy/tests/vectors 86/owned-files).
- **P3-A4-9 `t_69bff034` (gpu1): DONE 23:47 (run 311, 23:23–23:47).** Cherry-picked A4-8 (`eec745b2`, no conflicts); mainnet acceptance: electrum_match true, 23/23 payments + 5/5 second-pass spends delivered (missing/unmatched/extra empty), fp_observed 2137 in the 258..<6101 band, 86.49 blk/s (6101 blocks / 70.5 s, 4 peers @10226 + x1 ElectrumX); G0 PASS incl. live scan_regtest_acceptance (689 s); `b6e05ac2` + origin/main merge `db63965b` pushed to local origin (ls-remote verified); JSON = cmt 513. 147 defence warnings (defence peers' own-partition FPs, none touch a watched script) → became A4-10.
- **Lanes:** gpu0 = A4-10 (running, run 313) → A4-R4 `t_a7a53c70` (todo, parent A4-10) → B4-R1/B4-R2/A5-R/A5-2/A6/B5-2 (todo). gpu1 = A4-R2 (running, run 312) → W-M `t_81daa00f` (todo, parent A4-R2) → A4-R4 → B4-2/B4-3/B4-4/B4-5/B5-1/B5-R2/A6-R/P3-I/P3-G (todo). Both lanes busy; ready queue empty — no rebalance.
- **Git:** main = `c4a18992` (docs) = local bare origin; main tree clean. Unmerged till review: `swarm/p3-a4-scan` @ `db63965b` (A4-R2 merges on CLEAN — A4-5..A4-9, of which A4-6+A4-7 already CLEAN via A4-R3), `swarm/p3-a4-fix` @ `db63965b` (A4-10 running), `swarm/p3-a4-review` @ `a852208e` (stale WIP line — superseded by `eec745b2` on p3-a4-scan), `swarm/p3-wire-audit` @ `ae7f36b1` (W-R2 CLEAN cmt 502 — W-M merges after A4 clears), `swarm/p3-a5-islock` @ `e76be273`, `swarm/p3-b4-core` @ `08589562`.
- **Node:** pid 1165 tip 1,463,196 (+38 since 23:00), IBD=false — healthy. Regtest envs: p3-a4-scan run-1793505115 up (~23:52; A4-R2's gate/acceptance); p3-b4-core keepalive retained for B4-2.

**23:00 10-31 — hourly cron: A4-7 t_99fee55d (gpu0) DONE 22:24 — run 308 finished the CAP HANDOFF tail: A4-6 landed as 58ab68d1 on base ffb4347b + A4-7 commit 925014de [P3-A4-7] rl-spv: silent peers are dropped + origin/main merged (0c729728), G0 PASS (rl-spv), pushed to local origin 5508a276..0c729728 (ls-remote verified), regtest env down, tree clean. Claude created P3-A4-R3 t_1341995b (gpu0) 22:29 to review A4-6+A4-7 now from a separate frozen tree (p3-a4-review2 @ 0c729728; A4-R2 then covers only A4-8+A4-9) — run 310 (pid 1862232, since 22:43) healthy, regtest env run-1793501760 up. A4-8 t_2efd20c9 (gpu1): run 307 capped 22:26 (128/128) with the measured per-tx fp-budget fix landed (fp_observed 4625→2); Claude 22:35 course-corrected (0.04% is ~50× under the 2% privacy-cover target — pad each share with decoys to design fill; new acceptance fp_observed ≥23 (0.5%) <501, ~90 ideal, electrum_match true) — run 309 (pid 1855083, since 22:27) is mid-implementation (dirty: policy.rs/scanner.rs/bloom_policy tests), regtest env run-1793501361 up. Both lanes busy, ready queue empty, nothing blocked, no rebalance. Node pid 1165 tip 1,463,158 (+29), IBD=false. Docs a1ac3f65 → local origin**
- **P3-A4-7 t_99fee55d (gpu0): DONE 22:24 (run 308).** Completed the 22:05 CAP HANDOFF: renamed WIP fa4179a7 → `925014de [P3-A4-7] rl-spv: silent peers are dropped`; A4-6 already landed as `58ab68d1` on base `ffb4347b` (verified intact); origin/main merged (`0c729728`, docs-only, clean); G0 PASS (tests/deps/unsafe/todo-drift/vectors-lock 86/owned-files 43); branch pushed to local origin `5508a276..0c729728` (ls-remote verified); regtest env down (0 strays); tree clean.
- **P3-A4-R3 t_1341995b (gpu0): RUNNING (run 310, pid 1862232, since 22:43 — created by Claude 22:29).** Reviews A4-6+A4-7 (range `git diff ffb4347b..HEAD`) from the separate frozen tree `.worktrees/p3-a4-review2` (branch `swarm/p3-a4-review2` @ `0c729728`); read-only until verdict, no merge/push; A4-R2 `t_002843fa` then has only A4-8+A4-9 left. Focus per card: oracle fails closed, 10226-only, single-SHA256 scripthash, spends in `expected`, dep audit, silent-peer test revert-check, G0 @ P3-A4-7. Regtest env run-1793501760 up (~22:58). Heartbeats fresh (last ~23:01).
- **P3-A4-8 t_2efd20c9 (gpu1): RUNNING (run 309, pid 1855083, since 22:27 — run 307 capped 22:26 at 128/128 with full CAP HANDOFF).** Root cause measured + per-tx fp-budget fix landed as WIPs `47e782b7`/`f56cf0be` (fp_observed 4625 → 2; filters 42–50 B / 13 hashes). Claude 22:35: fix went too far — 0.04% is ~50× under the 2% privacy-cover target; keep each filter at design fill via decoy padding (filteradds_since_load was 0); new acceptance fp_observed ≥23 (0.5%) <501 (~90 ideal) + electrum_match true + design-fill-at-load test; re-run scan_regtest_acceptance once on final code. Worker mid-implementation (dirty: policy.rs, scanner.rs, tests/bloom_policy.rs); regtest env run-1793501361 up (~22:49). Heartbeats fresh (last ~22:59).
- **Lanes:** gpu0 = A4-R3 (running) → A4-9 `t_69bff034` (todo; parent A4-8 — A4-7 now done). gpu1 = A4-8 (running) → A4-9 (todo) → W-M `t_81daa00f` (todo; parent A4-R2 `t_002843fa` now gated on A4-R3 + A4-9 + A4-R0). Ready queue empty — no rebalance.
- **Git:** main = `a1ac3f65` (docs) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `0c729728` (pushed; A4-R3 reviewing A4-6+A4-7, A4-R2 follows), `swarm/p3-a4-review` @ `f56cf0be` (A4-8 running — no mid-run push), `swarm/p3-wire-audit` @ `ae7f36b1` (W-R2 CLEAN cmt 502 — W-M merges after A4 clears), `swarm/p3-a5-islock` @ `e76be273`, `swarm/p3-b4-core` @ `08589562`.
- **Node:** pid 1165 tip 1,463,158 (+29 since 22:00), IBD=false — healthy. Regtest envs: p3-a4-review run-1793501361 (A4-8); p3-a4-review2 run-1793501760 (A4-R3); p3-b4-core keepalive retained for B4-2.**

**22:00 10-31 — hourly cron: A4-6 t_233ea67b (gpu0) PARKED at the failure limit — run 299 (19:33–21:09) gave_up 128/128 (3rd consecutive cap); parking run 305 (21:16) closed the card: “Parked at the failure limit; work continues in P3-A4-7, P3-A4-8 and P3-A4-9.” Claude’s split: A4-7 t_99fee55d (gpu0, RUNNING — A4-6 landed as single commit 58ab68d1; silent-peer fix now committed 925014de + origin/main merged 0c729728; gate + push pending; run 306 capped 22:05 → run 308 resumed 22:06, heartbeats fresh), A4-8 t_2efd20c9 (gpu1, RUNNING run 307 since 21:36 — found the filter bug: per-tx fp-budget sizing rate inversion, WIP f56cf0be with regression tests + ERRATA, new branch swarm/p3-a4-review), A4-9 t_69bff034 (todo — mainnet scan acceptance; parents A4-7+A4-8). W-R2 t_048b4136 (gpu1) DONE 21:35 — verdict CLEAN (cmt 502; docs-only delta since W-R, all checks re-run by the reviewer) — per contract complete-only, no merge; W-M merges after the A4 work clears; nothing merged yet. Lanes: gpu0 = A4-7 (run 308) → A4-9 (todo). gpu1 = A4-8 (run 307) → W-M t_81daa00f (todo). Ready queue empty, nothing blocked, no rebalance. Node pid 1165 tip 1,463,129 (+30), IBD=false. Docs 95fe998d → local origin**

- **P3-A4-6 t_233ea67b (gpu0): DONE 21:16 (parked at the failure limit).** Runs 296/297/299 all gave_up at 128/128; run 299 ended 21:09 (final probe: 3 addresses, range 208,900–215,000 → ProbeError “operational error”, FINAL_RC=1). All code was in WIP commits ab1da7ae/92c6d120/0f866026; the card’s landing commit `58ab68d1` [P3-A4-6] rl-spv: Electrum oracle + scan_probe is in via A4-7. Offline arithmetic already proved electrum_match=true on the completed live-run data (50,511 delivered = 28 expected + 50,483 FP); the live re-run is deferred to A4-9.
- **P3-A4-7 t_99fee55d (gpu0): RUNNING (run 308, pid 1841609, since 22:06 — run 306 capped 128/128 at 22:05; resumed per the card’s own WIP-commit rule).** Done so far: A4-6 squashed onto the branch as `58ab68d1` (on `ffb4347b`, the origin/main merge — base check done); silent-peer fix as `925014de` “rl-spv: silent peers are dropped” (22:08; WIP `fa4179a7` = absolute read-timeout in the scan session loop + silent-peer test underneath); origin/main re-merged (`0c729728`); tree clean. Remaining per the card: G0 gate (full rl-spv; live regtest env run-1793496870 up, 5 nodes), push, complete. Origin still `5508a276` — no mid-run push (12:30 rule).
- **P3-A4-8 t_2efd20c9 (gpu1): RUNNING (run 307, since 21:36; heartbeats fresh).** “The scan filter must actually filter”: new branch `swarm/p3-a4-review` cut from the A4-6 WIP tip `0f866026`. Diagnosis landed — WIP `47e782b7` (21:51: measure filter sizes, items-per-tx census, load traces) → `f56cf0be` (22:04): **per-tx fp-budget sizing has a rate inversion** (~1.67 items/bloom byte lets ≈1% of the chain pass); fix + regression tests + ERRATA entry written; tree clean, continuing.
- **P3-W-R2 t_048b4136 (gpu1): DONE 21:35 — verdict CLEAN (cmt 502).** Re-review of P3-W1/W2/F1/F2: all checks re-run by the reviewer, not taken on trust; `swarm/p3-wire-audit` clean, diff `f31bd392..HEAD` = 7 files docs/cards/lock/manifest only (zero code/test/vector); W-R’s four corrections confirmed landed in `2fe96a76`. Per the card contract: complete only — P3-W-M merges after the A4 work clears.
- **Lanes:** gpu0 = A4-7 (run 308) → A4-9 `t_69bff034` (todo; parents A4-7+A4-8). gpu1 = A4-8 (run 307) → W-M `t_81daa00f` (todo; parent A4-R2 `t_002843fa` is parent-gated on A4-9). Ready queue empty — no rebalance.
- **Git:** main = `95fe998d` (docs; code still `da5be2cf`) = local bare origin. Unmerged till review: `swarm/p3-a4-scan` @ `0c729728` (origin `5508a276` — A4-7 pushes at completion), `swarm/p3-a4-review` @ `f56cf0be` (A4-8 running), `swarm/p3-wire-audit` @ `ae7f36b1` (pushed; W-R2 CLEAN — W-M merges), `swarm/p3-a5-islock` @ `e76be273`, `swarm/p3-b4-core` @ `08589562`.
- **Node:** pid 1165 tip 1,463,129 (+30 since 21:00), IBD=false — healthy. Regtest envs: p3-a4-scan run-1793496870 up (A4-7); p3-b4-core keepalive held for B4-2.**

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
