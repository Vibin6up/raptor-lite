# RETRY-NOTES P6-AS9a (run 3, 2026-11-29 ~late)

## State
WIP commits on `swarm/p6-as9a-createform` (tip: WIP 5 = 1103f4f0, then uncommitted
fmt + assets.slint button-row fix + shots/asset_create.rs clippy fix). Everything
below items 1-4 is DONE and verified. Do NOT re-implement.

## Done (verified this run)
1. Unit tests: 9 asset_create lib tests green (part of `cargo test -p rl-gui --lib`,
   LIB_EXIT=0).
2. `tests/it/ui_asset_create.rs` (15 real-control tests) + mod in main.rs.
   RED run recorded: /tmp/run1.log (7 passed / 8 failed, exit 101) — missing
   accessible labels, Review below fold, collapsed-list row shadowing.
   GREEN: /tmp/run2.log (15/15, exit 0) and /tmp/run8.log (16/16 incl.
   activity_title_top). Full `it` suite single-threaded (/tmp/run5.log):
   848/849 — the one red was THIS card's regression (assets.slint title top
   59 vs 56), now fixed and verified green (run8).
3. asset-create.slint fixes (committed WIP 5): accessible-name on amount/mints
   KitFields (P6-G33 prop); both picker lists if-gated (collapsed rows left
   the a11y tree).
4. assets.slint (UNCOMMITTED, run 8 verified green): `Create asset` KitButton
   moved to its own right-aligned row below the title. A button in the title's
   row pushed the centred title 3px down (ui_activity::activity_title_top asserts
   all four tab titles share one top ±2px); binding button height to
   title-t.height is a Slint layout BINDING LOOP (layout cross-axis cache ->
   child heights). Title restored to the plain Text shape from origin/main.
5. Shots: src/shots/asset_create.rs scene (ShotDoor, offline mainnet, never
   submits) + registry + set_asset_create_door. Rendered:
   `cargo xtask ui-shots --screen asset-create` (hyphen!) — 4 PNGs in
   ~/.cache/rl-target/gpu2/ui-shots/ (light/dark × 1024x700/480x360), all viewed:
   clean; red ring on Name = accent focus ring (accent #B64225), not an error.
   Harness self-managed (up+down); my run root left no strays.
6. shots/asset_create.rs clippy fix (UNCOMMITTED): expect() is banned in bin
   code (clippy expect_used, -D warnings) — parse via .ok()? + done(Err(...)),
   the shots/tools.rs pattern.
7. `cargo fmt` applied; native clippy `-D warnings` exit 0 (/tmp/clippy2.log).

## Remaining (numbered, smallest first)
1. Windows clippy: `cargo clippy -q -p rl-gui --lib --target x86_64-pc-windows-gnu -- -D warnings`
   (was running in background proc_41cd1846a829, log /tmp/clippyw.log).
2. Commit the uncommitted fixes as WIP 6 (git add -A && commit).
3. G0: `cargo xtask gate card --crate rl-gui --card P6-AS9a > /tmp/g0-rl-gui-P6-AS9a.log 2>&1`
   (no harness needed; G0 runs the FULL single-threaded it suite itself — that
   re-verifies the assets.slint fix in-suite). Takes ~30-45 min (849 UI tests
   single-threaded ≈ 47 min measured + fmt/clippy/doc/deps steps).
4. Finish: `git fetch origin && git merge --no-edit origin/main` FIRST, then
   squash WIPs (git reset --soft 9eef2bd14 — the merge-base with origin/main;
   git add -A BEFORE the commit) into one `[P6-AS9a] rl-gui: create asset form
   (fields, live checks, pickers, tests, shots)` commit + trailer `Card: P6-AS9a`;
   delete this file before the final commit; push LOCAL origin only
   (branch swarm/p6-as9a-createform; local origin = /home/superinodez/git/raptor-lite.git).
5. kanban_complete: per-item done/not + G0 last line + red-then-green evidence
   (run1.log red 7/8 → run2.log green 15/15; single-threaded full suite 848/849 →
   fix → 16/16 green).

## Facts (do not re-derive)
- Test window for these tests: 1024x1400 (the form's button row sits ~1100px;
  900 folds it off).
- cargo test takes ONE positional filter; multiple filters go after `--`.
- Sibling regtest envs on this host (p6-as7-restore, land-p6-as6-assetcli,
  land-p6-x93-fastwatch, p0-04-node) are NOT mine — never kill them; my run root
  is regtest-run/p6-as9a-createform (basename disjoint, safe to coexist).
- Default-parallel `cargo test -p rl-gui --test it` is RED on this binary by
  design (process-wide Core slot: journeys/ui_backup/... "core is already
  started") — only the single-threaded run (what G0 does) is the verdict.
- Terminal wraps cargo in an rtk shim: call ~/.cargo/bin/cargo directly.
