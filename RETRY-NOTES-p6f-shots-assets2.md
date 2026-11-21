# RETRY-NOTES — P6-FSHOTS-F1 (attempt 2 of 2 done; blocked needs_input again — new wall)

**Do NOT re-implement.** Claude's F1a (9f359483) fixed the row-display bug and it WORKS now.
Attempt 2 hit a NEW product wall one layer deeper: asset sends need Electrum-verified metadata,
which a regtest env can never provide. WIP commit holds my scene-side fixes. `git status --short`
after the WIP commit: clean.

## Branch state
- Base: origin/main 81a95972 merged (a6a1e535) — includes P6-WALK0 (b6cf3731 + d5044427 =
  RL_SHOTS_ASSET_WAIT_SECS override). Do NOT set RL_SHOTS_ASSET_WAIT_SECS in your runs (Claude 23:0x).
- Claude's 9f359483 [P6-FSHOTS-F1a] + my WIP commit on top. Final squash: my commits → ONE
  `[P6-FSHOTS-F1] ui-shots: the asset scenes render` ON TOP of 9f359483 (keep it its own commit),
  trailer `Card: P6-FSHOTS-F1`.

## What the attempt-2 run proved (log /tmp/shots-f1-attempt2.log — PERSISTENT APPEND; today's run
starts at the first line containing 2026-11-21; clean copy in worker-gpu0 scratch `f1-run2.log`)
- Full `cargo xtask ui-shots`, fresh env, EXIT=0, env down at exit, 0 stray nodes of this tree
  (mainnet node 1143 + p6-badge-2 harness 2611893–2611943 are OTHER cards — leave alone).
- F1a works: the wallet tracked the ~660-block DKG burst in REAL TIME (tip == peers' tip from the
  start; no catch-up backlog anymore — the old 800–900 s number was the pre-F014b/pre-F1a world).
  SHOTS: block 833 mined 10:55:16Z, utxo booked 10:55:17Z, row rendered seconds later.
- `assets` (4 variants), `asset-detail` (4), `assets-long` (5 rows, 4 variants) all rendered.
- Exactly 1 SCENE-FAIL: `asset-review-sheet @ lightx1024 700: asset send ready: state not reached
  within 60s`. See wall below.
- asset-review-sheet-unique degraded gracefully (variant 1 "NFT row never appeared" — the booking
  flush arrived while route≠Assets; variants 2–4: row appeared, "the product did not resolve the
  NFT as unique" → list rendered, reasons printed).
- assets-long's 5 rows are ALL "Unverified asset" + short hex id (vision-verified on the PNG) —
  the long-name clipping layout is NOT actually exercised until metadata resolves.

## THE WALL (evidence; do not re-derive)
- `can_send` (crates/rl-gui/src/vm/assets.rs:732) requires `selected_verified()`; the UI test
  `unverified_asset_disables_send` (crates/rl-gui/tests/it/ui_assets.rs:258) pins unverified →
  Send disabled (PLAN §6.8). The row existed, was selected, faucet+amount were filled — send_ready
  still never fired.
- Verification ladder (crates/rl-core/src/asset_meta.rs header + code): 1) local `asset_meta`
  cache → 2) Electrum `blockchain.transaction.get(asset_id)` + merkle proof = the ONLY writer of
  `MetaSource::Verified` (~line 575) → 3) explorer (if a base URL is configured — none by default)
  yields only `unverified` (send stays disabled) → 4) raw (no metadata).
- Scene wallet DB (`~/.hermes/profiles/worker-gpu0/cache/scratch/rl-ui-shots-regtest-2535273/
  regtest/wallets/shots.sqlite`): `asset_meta` table EMPTY (both assets raw); both send utxos
  booked Confirmed (heights 833, 836).
- The shots world hard-disables Electrum: crates/rl-gui/src/bootstrap.rs:108–109
  (`electrum_enabled=false`, servers cleared; PLAN §5.11 default off, config.rs:199).
- No Electrum server exists to add to the regtest env: rl_env.py runs raptoreumd nodes only;
  `raptoreumd --help` (v2.0.04.01-unk, pinned 458a069) has NO electrum server mode; Core's only
  electrum touch is the wallet RPC `importelectrumwallet`.
- Visual proof: `$CARGO_TARGET_DIR/ui-shots/asset-detail-light-1024x700.png` shows "136a142f…",
  badge "No metadata", "Metadata unverified — sending disabled", faded/disabled Send button, and a
  "Verify this asset" button whose action runs the same ladder (fails without Electrum).
⇒ In ANY regtest ui-shots run an asset can never become verified ⇒ the send sheet can never open ⇒
asset-review-sheet can't pass and the unique sheet can't draft. Not fixable from `shots/**`
(view-model seeding is banned) nor from `rl_env.py` (no server binary to run).

## Scene-side fixes already in the WIP commit (keep them)
1. `rt_asset_nft`: `self.rail(Screen::Assets)?` before the "nft row" pump (mirrors rt_asset_issue).
   Without it the NFT booking flush arrives on route=Home → F1a doesn't refetch → 240 s stall
   before degrading (observed: 1500 s stall in this run under the old constant).
2. `ASSET_ROW_WAIT_SECS` 1500 → 240 (card item 2: twice the measured ~1–5 s, floored at 240 s).
   `cargo check -p rl-gui --all-targets` exit 0; `cargo fmt -p rl-gui --check` clean.

## Remaining steps (smallest first — need Claude's decision FIRST; the block carries it)
1. DECISION (options in the block comment): (A) env card — a regtest Electrum server serving the
   regtest chain + enabling it for the shots wallet (needs bootstrap.rs — outside F1's owns);
   (B) spec change — the fungible asset-review-sheet degrades like the unique flow (print reason,
   render the list; the sheet layout stays unexercised — say so plainly); (C) other.
2. After A: fresh-env full `cargo xtask ui-shots`; expect ZERO SCENE-FAIL incl. both sheets;
   re-measure issuance→row (split mining vs catch-up per the card); keep the wait at max(2×, 240).
3. After B: the scene renders the list with the reason on stdout; verify the log has zero
   SCENE-FAIL; note the unreviewed sheet layout in the completion summary.
4. G0: `cargo xtask gate card --crate rl-gui --card P6-FSHOTS-F1 > /tmp/g0-rl-gui-P6-FSHOTS-F1.log 2>&1`
   (rl-gui live suites self-bring-up the env — cycles during the gate expected; env DOWN after).
   G0 rl-cli only IF rl_env.py changed (it hasn't in my diff).
5. Squash my commits to ONE `[P6-FSHOTS-F1]` on top of 9f359483; merge origin/main if it moved;
   push branch to LOCAL origin (never main, never GitHub); delete this file before the final
   commit; env down, 0 stray nodes.

## Long-lived processes (mine)
None. The run exited (pid 2535273 gone), env down. Do not start a second harness in this tree
while another is up.

## Core references already found (do not re-grep)
- crates/rl-core/src/asset_meta.rs: ladder + MetaSource ranks (Verified=2 > Unverified=1 > Raw=0;
  monotone upsert, verified is rung-2-only).
- crates/rl-gui/src/vm/assets.rs:732 can_send; vm/assets.rs unverified rows show short id + badge.
- crates/rl-gui/src/vm/mod.rs:1183–1191 (F1a hunk): flush with txs/balances + route
  Assets|AssetDetail → issue_assets(); one fetch in flight + stale mark.
- raptoreumd (pinned 458a069): no electrum server mode (only wallet RPC importelectrumwallet).
