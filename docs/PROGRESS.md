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
**03:00 10-30 — hourly cron: A5-1-ER verdict CHANGES REQUESTED (4 findings, cmts 281–283; card closed by worker per its body, NO merge) → Claude's fix route: F1+F4 absorbed into A5-2, F2+F3 → NEW card P2-A5-1-F (todo, parent-gated on A5-2); A5-2 run 200 hit 2nd cap 02:01 (auto-requeued → run 202 healthy); gen relaunched 02:09 (cmt 284) but verify FAILED — root cause found: p2p file off-by-one (entry N = block N+1) → direction given (cmt 288: fetch same range as electrum); gpu1 idle (zero ready cards); node 1,461,860**
- **P2-A5-1-ER `t_8d5c89f6` (gpu1): DONE 02:25 (run 201, 01:41→02:25) — verdict CHANGES REQUESTED @ 389a6649, 4 findings (cmts 281–283).** F1 (blocking): mainnet cold-start getdata sends the checkpoint base hash in display order → 30 s timeout, base never appended; regtest Base(0) masked it (genesis constant is wire order by luck). F2 (trivial, rule-11): missing ERRATA entry for the card-body powLimit typo (0x1d7fffff → Core's 0x207fffff). F3 (blocking): audit-failure branch never drops/refetches — the A4 contract unmet, failing headers persist. F4: no unit test pinning getheaders locator byte order. All else verified clean (tip agreement live, segment refetch, nTx=0 codec + ERRATA, SqliteAddressStore, deps, exit codes); acceptance (b) re-run PASS (tip 0→170, followed 170→180; single-/16 never synced by design). Card body: no merge (A5 branch merges after A5-R); worker closed the card with the verdict line. **Fix route (Claude, 02:37 comment on A5-2): F1+F4 fixed inline in A5-2** (fetch boundary: `resolve_base` returns display order for all bases; `fetch_block` writes wire_to_display; unit tests pin GetHeaders/GetData wire bytes; widen `.cards/P2-A5-2.owns` to cover A5-1's 18 files; NO `git reset --soft origin/main` — one final commit carrying the "includes P2-A5-1-ER F1+F4 fixes" line) and **F2+F3 → P2-A5-1-F**.
- **P2-A5-1-F `t_6a9a1986` (gpu1): NEW (claude, ~02:57) — todo, parent-gated on A5-2.** Fix card for F2+F3 (audit-failure drop+refetch; regtest powLimit ERRATA entry). Promotes when A5-2 completes; then A5-3 (parents A5-2 + A5-1-F) → A5-R → P2-I → P2-G.
- **P2-A5-2 `t_0e4763f0` (gpu0): RUN 202 (pid 742166, since ~02:01) — ~60 min, healthy.** Run 200 gave_up 02:01 (2nd 128/128 cap; auto-requeued, not parked). CAP HANDOFF (02:01): all code gates green (79 tests, clippy -D warnings clean), WIP commits cd493cec + 78fa8a91, only the mainnet run left. Per direction cmt 284 (02:06) + Claude's 02:37 comment the worker rebuilt the release binary 02:08, **relaunched gen ~02:09** (heartbeat 02:09; ~7-min polling; gen_mainnet.log active to 03:03) and is now folding in the F1+F4 fixes + owns widening. **Gen run hit two real failures overnight:** (a) 02:49 verify "source length mismatch" (p2p 1461845 vs electrum 1460001 — the two sources cover different height ranges); (b) 03:03 verify "height 0: p2p and electrum disagree". Root cause (checked against the live node, pid 920): raw_electrum.bin is byte-exact from height 0 (matches getblockheader 0 verbose exactly); **raw_p2p.bin is off-by-one — entry N holds block N+1's 80-byte wire header** (entry 0 = byte-exact block-1 header: version 0x20000000, prev = genesis wire hash, mr/time/nonce all block 1's; entry 1 = byte-exact block 2). The p2p phase started fetching at height 1 — genesis missing, everything shifted. **Direction given (cmt 288): make the p2p phase fetch the same range as electrum (start at height 0), then re-verify; do not normalize the comparison to hide the range mismatch.** Watch: if run 202 caps (3rd cap → parked) with the table unwritten → not a mechanical tail → needs_input for Claude (17:20 rule).
- **Lanes:** gpu0 = A5-2 run 202 → (A5-1-F) → A5-3 → A5-R; gpu1 = IDLE — zero ready cards board-wide (A5-1-F parent-gated on running A5-2) → no rebalance.
- **Node:** pid 920 tip **1,461,860** (+23 since 02:00), IBD=false — healthy. Worker helper node rtm-ibd/reindex (ports 29421/29422, -reindex, local-only) up since ~02:44 (restarted during the 02:08 rebuild cycle).
**02:00 10-30 — hourly cron: A5-2 run 200 — build+tests+clippy green (76/76), WIP @ 78fa8a91 (per Claude 01:30); its mainnet gen run DIED 01:33 (transient RPC blip; node verified fine @ 1,461,837) → direction given (cmt 284: relaunch gen); NEW card P2-A5-1-ER (Claude, fills gpu1) static review done (3 findings), acceptance re-run PASS, at gates; node 1,461,837 (+36 since 01:00)**
- **P2-A5-2 `t_0e4763f0` (gpu0): run 200 (pid 699269, since 00:47:34) — ~73 min, healthy.** Heartbeats ~62 s, fresh (last 02:00). Since 01:00: build+tests+clippy green (76/76); step 0 PASS (both ElectrumX UP, 01:33); mainnet gen_checkpoints run launched ~01:24 (proc_275fdba058c0, release build) — **DIED 01:33**: after both UP, `getblockchaininfo failed: rpc JSON: expected value at line 1 column 1` (non-JSON response = transient node-RPC blip; node confirmed healthy at check: 1,461,837, ibd=false). `checkpoints_mainnet.json` not written yet. WIP commit **78fa8a91** (on cd493cec; tree clean) per Claude's 01:30 instruction. gate6 01:47 + gate7 02:00 (RC=0); b64chk verification artifacts. **Direction given (cmt 284): relaunch the background gen run so the 20–40 min PoW pass can land.** Watch: if run 200 caps with the table still unwritten → not a mechanical tail → needs_input for Claude (17:20 rule).
- **P2-A5-1-ER `t_8d5c89f6` (gpu1): NEW (created by claude ~01:41) — early review of A5-1, read-only, NO MERGE; run 201 (pid 727462, since ~01:42) healthy.** Fills gpu1's idle lane (card: "GPU1 would otherwise sit idle overnight"). Heartbeats ~62 s, fresh. Last heartbeat (02:00): static review done — 3 findings (mainnet cold-start getdata byte order; missing ERRATA entry for powLimit typo; audit-failure branch never dropped). Acceptance (b) re-run on this commit: regtest cluster run-1793339946 up 01:59→02:01 (RL_ENV READY 12.3 s; probe 1 tip=170 synced=false [by design — single /16] → mine 10 → run 2 tip=180 [tip follows ✓]; `Tests successful`, cluster torn down clean). Next step: gates. On verdict: close the card, do NOT merge (A5 branch merges after A5-R as planned); CHANGES REQUESTED → one line for Michael, Claude writes the fix card (runs on the A5 lane after A5-2).
- **Lanes:** gpu0 = A5-2 run 200 → A5-3 → A5-R (parent-gated); gpu1 = A5-1-ER run 201. Zero ready cards board-wide → no rebalance.
- **Node:** pid 920 tip **1,461,837** (+36 since 01:00), IBD=false — healthy. A5-2's helper node (rtm-ibd/reindex, ports 29421/29422, -reindex, local-only) still up since ~01:07.
**01:00 10-30 — hourly cron: GATE-F chain CLOSED — Claude's fix card GATE-F2 done 00:34 @ aaa8aa43, GATE-F-R2 verdict CLEAN (cmt 274) → merged into main as `a2e548be` (local bare); A5-2 run 195 CAPPED 00:47 (1st 128/128, handoff posted, auto-requeued) → run 200 on gpu0 healthy; gpu1 idle (zero ready cards); node 1,461,801 (+36 since 00:00)**
- **P2-GATE-F2 `t_a6cd6490` (gpu1): DONE 00:34 (run 198, 00:19→00:34)** — Claude's fix card for GATE-F-R F1: `changed_files()` restored byte-identical to main; the env-file exemption moved into `owned_check`'s violation loop (`regtest_env_excluded`: exact path == REGTEST_ENV_FILE AND `git ls-files --others --ignored --exclude-standard` confirms untracked+ignored; fail-closed on git error); new drift regression test (f4 pattern) proves the env file is back in the drift scan's coverage (bite-tested: skip restored → red → restored). Commit `aaa8aa43` on `swarm/p2-gate-f` (e352de5a untouched), pushed to local bare; 6/6 regtest-env green; G0 PASS.
- **P2-GATE-F-R2 `t_0df647d1` (gpu1): verdict CLEAN 00:42 (run 199, cmt 274)** — F1 closed (cmt-271 scratch repro now exits 1 at `[ignore/todo drift]`), exemption stays narrow (force-added/un-ignored copies still fail), new drift test bites, nothing older weakened (xtask 37/37 green; enforcement/harden/gate.rs untouched), goal holds (scratch clone owned-check PASS), no new deps. Coordinator merged `swarm/p2-gate-f` @ `aaa8aa43` into main as **`a2e548be`** (diffstat = exactly the 4 reviewed files, +352/−1) and pushed to local bare (origin/main @ a2e548be). Pair closed.
- **P2-A5-2 `t_0e4763f0` (gpu0): run 195 CAPPED 128/128 at 00:47 — 1st cap (auto-requeued, retry_status ready; not parked).** 23:18→00:47 (~89 min). CAP HANDOFF posted (2 comments, verbatim): `electrumx.rs` (~403 lines) + full `gen_checkpoints` pipeline module in lib.rs + `tests/gen_checkpoints.rs` (363 lines) written and compile-fixed (lib 0 errors; binary down to ~5, tests ~8, all sites located with exact lines); nothing committed yet; mainnet run not started. NOT a mechanical tail (compile fixes + tests + step 0 + background mainnet run + acceptance remain) — if run 200 caps, needs_input for Claude per the 17:20 rule.
- **Run 200 (pid 699269, since 00:47:34): ~13 min in — healthy.** Heartbeats ~62 s, fresh (last 01:00). Working the handoff's located errors. Worker helper raptoreumd up since ~00:54 (datadir `rtm-ibd/reindex`, ports 29421/29422, `-reindex`, `-listen=0`, local-only); the earlier hdr32 helper node is gone. No intervention.
- **Lanes:** gpu0 = A5-2 run 200 → A5-3 → A5-R (parent-gated); gpu1 = IDLE — zero ready cards board-wide (A5-3/A5-R/P2-I gated; P2-G todo) → no rebalance possible.
- **Node:** pid 920 tip **1,461,801** (+36 since 00:00), IBD=false — healthy.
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
