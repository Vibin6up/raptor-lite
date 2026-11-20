# RETRY-NOTES — P6-FSHOTS-F1 (attempt 1 of 2 done; blocked needs_input for Claude)

**Do NOT re-implement.** No source changes were made (product cause found — see card
comment "BLOCK: product cause"). Only new files: `.cards/P6-FSHOTS-F1.owns` + this note.
`git status --short` should show just those two (plus nothing else).

## Verified (do not re-derive)
- **Wallet side is FIXED by P6-F014b** (main 296f3f23): fresh env, full `cargo xtask ui-shots`
  (`/tmp/shots-f1-full.log`): header tip 833=target 833 (L939); filtered scan catches up
  172→833; the asset send-tx is BOOKED — scene wallet DB
  (`~/.hermes/profiles/worker-gpu0/cache/scratch/rl-ui-shots-regtest-1679194/regtest/wallets/shots.sqlite`):
  utxos row `asset_id=cc3ea418…00294 status=Confirmed height=833`, settings `scanned_height=833`.
  Issuance ~17:36 EST → booked by 17:49 (~13–15 min, matches FSHOTS run 4).
  The tx is v2 — `hidden_from_filtered_blocks` (crates/rl-primitives/src/tx.rs:298) = v3 type>5 —
  so it arrived inside FILTERED blocks; no full-block fetch needed.
- **The UI row never appears**: SCENE-FAIL `assets` "(rows now: [])" L1353 @17:59;
  `asset-detail` L1354; `asset-review-sheet` L1504 ("no asset row after issuance").
- **Missing step = rl-gui VM (NOT owned by this card)**: `AppVm::handle_flush`
  (crates/rl-gui/src/vm/mod.rs:1098–1177) marks home/activity/tx_detail/futures/settings dirty
  on every wallet flush but NEVER `sections.assets`, and never re-issues `issue_assets()`.
  `issue_assets()` (vm/mod.rs:4055) is called only by `enter_assets()` (vm/mod.rs:3824),
  which fires only on navigation (vm/mod.rs:997–1001). Scene entry (~17:34:45) fetches while
  the scan is still catching up → empty model; `sync_all` (vm/mod.rs:4362) re-writes the stale
  model every tick while cur==Assets. Headless runner drives `RunningApp::tick`
  (crates/rl-gui/src/bootstrap.rs:71) = the real app's 200 ms tick body (`tick_body` →
  `handle_flush`, bootstrap.rs:410) — same path as the live product; NOT a runner artifact.
- Run 4's "booked in 14–15 min" was the WALLET (DB probe); run 4's UI row never appeared either
  (`/tmp/shots-full-fixed4.log` L1400, `rows now: []`). P6-FSHOTS-R's "2 rows" = timing race
  (scan finished before screen entry → first fetch had rows).
- `selectable_utxos` counts `Confirmed` as selectable (rl-wallet ledger mod.rs:1023), so once
  booked, `Core::assets()` DOES return the balance — the fetch at entry just happened too early.

## Remaining steps (numbered, smallest first — after Claude's decision)
1. **Decision A (product fix lands on main):** `git fetch origin && git merge --no-edit origin/main`
   in this tree; re-run full `cargo xtask ui-shots`; if the row is booked within the wait, lower
   `ASSET_ROW_WAIT_SECS` (crates/rl-gui/src/shots/mod.rs:573) to twice the measured
   issuance→booking time (measured ~800–900 s → ≥1800 s, at least 240 s per the card).
2. **Decision B (scene workaround approved):** add a periodic Assets re-rail during the row wait
   in shots/mod.rs (rt_asset_issue / rt_asset_select pumps) to force the re-entry fetch; same
   wait tuning; note the masked UX gap in the commit body.
3. Verify ZERO SCENE-FAIL in the log; look at `assets`, `asset-detail`, `asset-review-sheet`
   PNGs in all four variants (light/dark × 1024x700/480x360) and `assets-long` with 5 rows
   (vision; PNGs under `$CARGO_TARGET_DIR/ui-shots/`).
4. G0: `cargo xtask gate card --crate rl-gui --card P6-FSHOTS-F1 > /tmp/g0-rl-gui-P6-FSHOTS-F1.log 2>&1`
   (rl-gui live suites are self-managing — env cycles during the gate are expected; env must be
   DOWN after). Also G0 rl-cli IF rl_env.py changed (it hasn't so far).
5. Squash to ONE commit `[P6-FSHOTS-F1] ui-shots: the asset scenes render` + trailer
   `Card: P6-FSHOTS-F1`; merge origin/main BEFORE the final gate (never `reset --soft` after the
   merge); push branch to LOCAL origin only; delete this file; env down, 0 stray nodes.

## Long-lived processes (mine)
- Full ui-shots run: bash 1678453 → xtask 1678468 → ui_shots 1679194, log `/tmp/shots-f1-full.log`
  (started 17:28:43; renders the remaining non-asset scenes after the asset SCENE-FAILs; its
  harness self-tears-down at exit). **If the retry starts an earlier run, kill 1678453 first**
  (one harness at a time per tree). Other trees' raptoreumd nodes: leave alone.

## Core references already found (do not re-grep)
- Raptoreum Core src/net.cpp ~3403: tx relay is bloom-filter-gated; a tx paying a watched hash
  IS relayed regardless of the filter.
- crates/rl-primitives/src/tx.rs:298: `hidden_from_filtered_blocks` = version==3 && type>5.
- crates/rl-wallet/src/ledger/mod.rs:1013–1025: selectable = Unverified no, Pending own-change
  only, Instant/Confirmed/Final yes.
- crates/rl-core/src/api.rs:1004 `Core::assets` → queries.rs:1170 → `selectable_utxos().is_asset()`.
