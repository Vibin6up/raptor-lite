# RETRY-NOTES — P6-X68 (cosmetics, harness scenes, consolidation preview)

Base: origin/main 9eef2bd1 (X76b 3135d3e7 + X63b both ancestors — verified). Branch
`p6-x68-cosmetics`. rc1 reference shots: `/mnt/d/Qwen3.8-27B/raptor-lite/rc1/shots/` (177 PNGs;
28 copies in `~/.hermes/profiles/worker-gpu0/cache/scratch/x68-rc1/`; base-render tools PNGs in
`.../scratch/x68-base/`). `execute_code` is BLOCKED — use `python3 - <<'EOF'` via terminal.

## Root causes FOUND (do NOT re-derive; each is verified in code or pixels)

1. **Stray "·"** — `crates/rl-gui/ui/screens/tools.slint:753` and `send-review.slint:754`: a
   `Text { text: "·" }` floats in the gap between the left-aligned countdown and the
   right-aligned "Lock now" (both rc1 + base shots confirmed). Fix: delete the dot element.
2. **Inputs under scrollbar, create-480** — `onboarding-create.slint`: `col-w =
   min(width - s8(48), 560)` = 432 at 480; steps-box centered at x24..456; `steps-bar`
   (KitScrollbar, 8px = Theme.scrollbar-width) at the box's right edge x448..456; step content
   fills col-w → fields end at x456, running UNDER the thumb (PIL-verified: ink to x455 in
   base onboarding-create-dark-480x360; restore/import pages are inset, NOT affected — vision
   confirmed no overlap there). Fix: shrink the Flickable viewport by
   `Theme.scrollbar-width` while `steps-bar.shown`, and make the step content follow it
   (step Rectangles use `width: root.col-w` — switch to `parent.width`).
3. **activity-long equal-timestamp order** — Core SQL (`crates/rl-core/src/queries.rs`) is
   `ORDER BY time DESC, txid DESC` (wire bytes). VM is internally inconsistent:
   `base_takes_new` (vm/activity.rs ~line 615) uses wire-DESC (correct); `sort_rows` (~line 200)
   and `insert_base_row` use wire-ASC (wrong). Fix: flip both to wire-DESC. The property test
   (lines ~1790-2075) is direction-invariant (compares vs own rebuild) — won't break.
   Test oracle at line ~2178 already asserts Core's order.
4. **Assets intro line** — `ASSET_NOTE` (vm/assets.rs:67, "An asset is a token on Raptoreum…")
   is shown on the assets screen; report says missing on **assets-long**. NOT YET DIAGNOSED —
   check `src/shots/assets_long.rs` + `ui/screens/assets.slint` subtitle binding next.
5. **Asset-detail heading** — `detail_view` (vm/assets.rs:388) unverified branch sets
   `name: short_id(...)` (a cut raw id). Fix: `"Unverified asset"` (list rows use that title).
   Also `status_of` (vm/assets.rs:879): `Raw | None => "No metadata"` vs the list badge
   `"Unverified"` — unify to `"Unverified"`. Retarget tests: assets.rs:1909, 1911, 2061 and
   `tests/it/ui_assets.rs:296` (card allows updating asserted labels in the same commit).
6. **"Hides in 5:01"** — `vm/mod.rs` tick body (~line 3900): `now` is captured BEFORE
   `pump_results()` applies the words reveal → first countdown sees 300+ε s → "5:01".
   Fix: capture `now` after the pump (check exact lines first; countdown code ~4790-4870,
   `take_countdown_change`, `words_hide_due`).
7. **Light-mode on-toggle knob blends in** — NOT YET DIAGNOSED: check `ui/components/toggle.slint`
   knob colors + theme tokens for the light scheme; render a settings shot in light.
8. **Tools card widths** — BASE render (fresh binary, 3m42s compile verified) shows ONE 307px
   card (x264..570) with a big empty right band, and the backup/export/collateral/dust cards
   are ABSENT from the render although `tools.slint` declares them (lines 233-243) with no
   visibility bindings. Scratch probe `tests/it/ui_tools_probe.rs` (+ `mod ui_tools_probe;` in
   tests/it/main.rs) prints positions of those elements at 1024x700 — run:
   `cargo test -p rl-gui --test it probe_tools_geometry_1024 -- --nocapture` (log in
   /tmp/probe-tools.log when done). DELETE probe + main.rs line before the final commit.
   Title case (still needed regardless): tools.slint:259 "Input consolidation" →
   "Input Consolidation"; review-sheet title ~line 612 "Review input consolidation" →
   "Review Input Consolidation". ("Fee Estimate" is already title case in vm/tools.rs:1437.)
9. **Activity legend backdrop + toast at 480** — legend dialog scrim (activity.slint:349,
   rgba(0,0,0,0.45)) covers only the screen; rail/topbar (chrome) are declared AFTER screens
   in app.slint so a screen-local overlay can't dim them. Fix: chrome-level dim bound to
   legend-open (add properties to app.slint rail/topbar, or a chrome overlay). At 480 the
   toast overlaps the dialog — check toast placement in app.slint; shots have
   `hide_toast_before_press` if the overlap is scene-only (decide: product fix vs shot fix).

## Harness scenes (card items)
Check registry in `src/shots/mod.rs` for `send-all`, `settings-busy`, `send-review-changed`.
Shot files `shots/send_all.rs`, `shots/settings_busy.rs`, `shots/send_review_changed.rs`
EXIST (tracked on main) — verify they are REGISTERED (Shot { name: ... } entries) and render
(`cargo xtask ui-shots --screen <name>` one per call — it honours only the first flag).
asset-review-sheet: SKIP (waits P6-X85).

## Consolidation preview wording (vm/tools.rs `summary_line`, ~line 1428)
New sentence (brief, verbatim intent): "This run: {txs} transactions, each combining up to N
inputs into one output. Run again after they confirm to combine those." with EXACT plan
numbers. Plan: `ConsolidationRound { txs, inputs, fee_sats }`; N = ceil(inputs/txs) (max per
tx). txs==1 → "This run: 1 transaction, combining {inputs} inputs into one output." Keep
"Fee Estimate: {}." and the trailing skipped-inputs notes. "Run again…" sentence only when
plan.rounds.len() > 1 (same condition as ONE_RUN_NOTE). Retarget the 4 existing test strings
(vm/tools.rs:2457/2469/2480/2514) — they assert the old wording. New text must be quoted
verbatim in the completion summary (for Michael).

## Commands / gotchas this session
- `cargo xtask ui-shots --screen X` self-manages the regtest harness (up→render→down; log ends
  "ui-shots: regtest harness down"). PNGs → `$CARGO_TARGET_DIR/ui-shots/` =
  `/home/superinodez/.cache/rl-target/gui0|gpu0/ui-shots/` (here: gpu0). OTHER PNGs in that
  dir are STALE from earlier cards — copy fresh ones by mtime immediately.
- Base tools render PNGs saved: ~/.hermes/.../scratch/x68-base/tools-{dark,light}-{1024,480}.png
- `git reset --hard` is blocked here; `execute_code` blocked; terminal is rtk-wrapped (long
  output compressed — redirect to a log + grep).
- G0 for rl-gui: `cargo xtask gate card --crate rl-gui --card P6-X68 > /tmp/g0-rl-gui-P6-X68.log 2>&1`
  — the card gate runs the full crate test suite serially; live GUI test bins self-manage the
  harness. `.cards/P6-X68.owns` must cover every touched file (create it: rl-gui ui/**, src/vm/**,
  src/shots/**, tests/** + xtask shot-scene files if touched).

## Remaining steps (numbered, smallest first)
1. Read /tmp/probe-tools.log → diagnose item 8 (missing sub-cards / 307px column).
2. Fix items 1, 2 (slint only).
3. Fix item 5 (assets.rs detail_view + status_of + 4 test retargets).
4. Fix item 3 (activity.rs sort_rows + insert_base_row → wire-DESC) + NEW unit test
   (equal timestamps, distinct txids: assert Core's wire-DESC order).
5. Fix item 6 (vm/mod.rs tick `now` ordering) — re-read lines 3880-3960 first.
6. Item 4 (assets-long intro) — diagnose, then fix.
7. Item 7 (toggle knob light) — diagnose, then fix.
8. Item 9 (legend chrome dim + 480 toast).
9. Consolidation preview wording + test retargets/add.
10. Register/verify 3 harness scenes; render each.
11. Render before/after shots for every touched screen (light+dark+480), vision-check each.
12. Delete probe (ui_tools_probe.rs + main.rs mod line).
13. `cargo clippy -p rl-gui --all-targets -- -D warnings` + Windows target clippy
   (`--target x86_64-pc-windows-gnu`, if installed; else note it).
14. G0 rl-gui (log /tmp/g0-rl-gui-P6-X68.log), squash to one `[P6-X68] …` commit
   (`Card: P6-X68` trailer), push to local origin, kanban_complete with per-item summary,
   G0 last line, clippy result, NEW TEXT VERBATIM.

## Status at checkpoint (iteration 205)
- No product files modified yet. Only: scratch probe file + main.rs mod line (uncommitted
  until the WIP commit), base tools PNGs rendered, rc1 shots copied to scratch.
- No long-lived processes left running except the background probe build
  (session proc_b6de471134f4, writes /tmp/probe-tools.log). Regtest env DOWN.
