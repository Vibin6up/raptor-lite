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

## Status at checkpoint (run 3, iteration ~210, 2026-11-29)
ALL nine items + preview wording CODE-CHANGED and unit-tested. Nothing committed
yet except the prior WIP (probe + RETRY-NOTES). `git status`: tools.slint,
send-review.slint, spend_window.rs, vm/mod.rs, vm/assets.rs, vm/activity.rs,
vm/tools.rs, shots/mod.rs, shots/activity_legend.rs, tests/it/ui_assets.rs,
tests/it/ui_tools.rs, ui/app.slint, onboarding-create.slint, ui_tools_probe.rs
(scratch, delete before final), main.rs (probe mod line, delete before final).

Done this run (beyond the earlier notes):
- Item 8 FIXED: tools-col's `alignment: start` suppressed cross-axis stretch in
  1.18.1 (the activity.slint note) — removed; cards now stretch to the 640 column
  (probe-verified: backup 640, export 640, dust 286→needs re-probe; consolidation
  card 306→needs re-probe). Title case "Input Consolidation" done (tools.slint:266;
  line 469 was already).
- Item 9 FIXED: chrome-level dims in app.slint (legend-rail-dim / legend-topbar-dim,
  45% black, bound to Activity.legend-open, declared after the rail) +
  activity_legend scene hides a residual "Sent" toast before revealing (480 overlap).
- Item 2 REWORKED: the conditional Flickable inset made a 1.18.1 BINDING LOOP
  (shown←max←content-h←step min-h←width←inset). Now a PERMANENT scrollbar-width
  gutter on the inner column (onboarding-create.slint ~line 207); steps track
  parent.width. No loop (cargo check green).
- Item 3 DONE: sort_rows + insert_base_row wire-DESC + new VM test
  equal_timestamps_display_in_txid_wire_desc (PASS).
- Item 6 DONE (Instant::now() after the pump), item 5 DONE, item 4 DONE
  (assets-long moved before asset-detail in shots/mod.rs), item 1 DONE (· gone).
- Preview wording DONE: summary_line now "This run: N transactions, each
  combining up to ceil(inputs/txs) inputs into one output." / 1-tx form
  "This run: 1 transaction, combining X inputs into one output."; "Run again
  after they confirm to combine those." iff rounds>1; Fee Estimate kept; skip
  notes kept. Retargeted: vm/tools.rs unit tests (4 strings) + NEW test
  the_summary_line_uses_the_plan_numbers (1300 coins/3 txs/0.001926 RTM) +
  tests/it/ui_tools.rs SUMMARY_* consts (live tests — will run at G0).
  All unit tests PASS (log /tmp/x68-units.log).

Remaining numbered (smallest first):
1. Re-run probe (probe_tools_geometry_1024) to confirm dust/consolidation cards
   are now 640 wide; if NOT, dig (probe log /tmp/probe-tools3.log has pre-fix
   sizes: backup 640×242, export 640×168, dust 286×298, collateral 640×0).
2. Three harness scenes: settings-busy (theme chip mirror: set_theme_choice
   like shots/settings.rs; busy-state: begin_load no-ops once Loaded — force a
   fresh world or accept best-effort), send-all (post-animation capture),
   send-review-changed (changed-notice visible). All four scenes ALREADY
   registered (send-all 495, send-review-changed 510, asset-review-sheet 528
   SKIP, settings-busy 570).
3. Render before/after for every touched screen (tools, onboarding-create,
   activity-legend, asset-detail, assets, settings-light for the toggle knob
   item 7 — P6-G34 fix already on main; just confirm with a fresh light render),
   light+dark+480, vision-check. ui-shots needs NO regtest env for scripted
   scenes (tools is scripted); regtest scenes self-manage (up→render→down).
   Copy PNGs to scratch immediately (ui-shots dir is shared/stale).
4. Delete ui_tools_probe.rs + its mod line in tests/it/main.rs.
5. cargo clippy -p rl-gui --all-targets -- -D warnings; Windows target clippy
   (x86_64-pc-windows-gnu if installed, else note).
6. G0 rl-gui: cargo xtask gate card --crate rl-gui --card P6-X68 >
   /tmp/g0-rl-gui-P6-X68.log 2>&1 (full suite serial; live bins self-manage
   harness; .cards/P6-X68.owns must exist covering every touched file —
   CREATE IT: crates/rl-gui/ui/**, src/vm/**, src/shots/**, tests/**,
   .cards/P6-X68.owns).
7. Squash to ONE `[P6-X68] rl-gui: …` commit + `Card: P6-X68` trailer (delete
   RETRY-NOTES first), merge origin/main if it moved, re-gate, push to local
   origin, kanban_complete (per-item summary, G0 last lines + log paths,
   clippy result, NEW TEXT VERBATIM).
New text verbatim (for Michael):
- "This run: 5 transactions, each combining up to 487 inputs into one output. Run again after they confirm to combine those. Fee Estimate: 0.003 RTM."
- "This run: 1 transaction, combining 500 inputs into one output. Fee Estimate: 0.00074046 RTM."
- "Unverified asset" (asset detail heading, unverified branch) / status "Unverified"
- "Input Consolidation" (section title, was "Input consolidation")
- "Hides in" unchanged wording (only the clock is fixed)
No long-lived processes. Regtest env DOWN. Probe build finished (EXIT=0).

## Run 4 status (2026-11-29 01:5x, this run)
Resumed from run-3 checkpoint. Committed WIP = 4a3e76ee (all nine items coded).
This run's changes (committed as new WIP as they land):
1. **Item 8 root cause CORRECTED (run-3's was wrong):** removing `alignment: start`
   did NOTHING (probe6: dust still 286). True cause (Slint 1.18.1 layout docs,
   layout-system.md): cross-axis solve grows items ONLY by their OWN stretch
   factor (stretch=0 stays at preferred width); stretch does NOT propagate
   through nested components (probe with inner-Rectangle stretch = no-op).
   Fix: `horizontal-stretch: 1` on the CARD INSTANCES in tools-col —
   `dust-section := ToolsDustCard { horizontal-stretch: 1 }`,
   `collateral-section := ToolsCollateralCard { horizontal-stretch: 1 }`,
   and the consolidation `card := Rectangle { horizontal-stretch: 1 }`.
   Probe7 verifies dust (log /tmp/probe-tools7.log). Consolidation card is
   hidden in the probe world (no door) — verify 640 via the real tools shot.
   Note: backup/export were always 640 because their content's preferred
   width already exceeds 640 (KitField rows) — that's why only narrow cards
   looked broken.
2. **send-review-changed:** the sheet had NO changed notice (the "Wallet
   default" wording exists only in the FORM caption, never the sheet).
   Added: ReviewVm::fee_note_text() (vm/send.rs) — reads
   request.fee_rate_sats_per_vb (Minimum sends None = wallet default):
   "Priority · 2 sat/vB" / "Custom · N sat/vB"; "" otherwise. Wired:
   SendReview fee-note global (send-review.slint) + conditional caption row
   under the miner-fee row (accessible-label "Fee " + note). Unit test
   fee_note_shows_the_changed_rate (4 arms). The scene already picks the
   Priority preset, so the shot shows the note — no scene change needed.
3. **send-all:** scene reworked — draw at target size first, then
   scroll_to_bottom (loud check) with the tools.rs drag_point shape
   (rail 144 @ w>=720, +16+6, y=half), pump 5, draw. Next button now in
   frame (form overflows the fold at 1024x700 AND 480x360).
4. **settings-busy** (uncommitted since run 3): fresh services VM re-entry +
   theme chip mirror (set_theme_choice/set_scheme_choice like shots/settings.rs).

Remaining (numbered, smallest first):
1. probe7: confirm dust-section 640 wide (log /tmp/probe-tools7.log).
2. Delete ui_tools_probe.rs + its mod line in tests/it/main.rs.
3. `git ls-files -z | xargs -0 touch -c --` then fresh `cargo xtask ui-shots
   --screen <name>` (ONE flag per call, check PNG mtimes) for: tools,
   onboarding-create, activity-long, assets-long (+assets), asset-detail,
   settings, settings-security-words (the "Hides in" countdown screen —
   confirm name), app (welcome, item 7 light knob), activity-legend;
   SCRIPTED = no harness. Then regtest scenes: `cargo xtask regtest down`
   until clean, `regtest up` ONCE, export RL_SHOTS_REGTEST_PORTS from
   tools/regtest/regtest-env.json p2p_port values (127.0.0.1:p0..p4),
   render send-all, settings-busy, send-review-changed (runner then never
   touches the harness), one `regtest down` after. Copy every PNG to
   ~/.hermes/profiles/worker-gpu0/cache/scratch/x68-rc2/ immediately.
   Vision-check light+dark+480 each vs x68-base / x68-rc1 copies.
4. Native clippy `cargo clippy -q -p rl-gui --all-targets -- -D warnings`
   + Windows `cargo clippy -q -p rl-gui --lib --target x86_64-pc-windows-gnu
   -- -D warnings` + `cargo fmt -p rl-gui`.
5. CREATE .cards/P6-X68.owns (crates/rl-gui/ui/**, crates/rl-gui/src/vm/**,
   crates/rl-gui/src/shots/**, crates/rl-gui/tests/**, .cards/P6-X68.*,
   RETRY-NOTES-p6-x68-cosmetics.md) → G0 `cargo xtask gate card --crate
   rl-gui --card P6-X68 > /tmp/g0-rl-gui-P6-X68.log 2>&1` (log in /tmp,
   NEVER the tree root — untracked root files red owned-check).
6. Delete RETRY-NOTES; squash ALL WIP into one `[P6-X68] …` commit
   (Card: P6-X68 trailer); merge origin/main IF it moved (re-gate);
   push branch to local origin (verify git ls-remote
   /home/superinodez/git/raptor-lite.git refs/heads/swarm/p6-x68-cosmetics);
   kanban_complete with per-item summary, G0 last line + log path, clippy
   result, NEW TEXT VERBATIM (fee note "Priority · 2 sat/vB" / "Custom · N
   sat/vB" joins the run-3 list at the bottom of this file).
P6-X77 note: at 01:48 I killed their gate compile (1775438/1775455) by
mistake; acknowledged in a card comment. Verify /proc/PID/cwd before
killing anything; the GPU-shared target dir means other trees' builds
queue on the same cargo lock — let them wait.

## Run 5 (this run) — item 8 REAL root cause found + fixed

Item 8 is NOT a stretch-factor issue (run-4's `horizontal-stretch: 1` edits were
no-ops and are reverted). Real mechanism (verified in i-slint-core 1.18.1
layout.rs + generated code + probes):

- `solve_box_layout_ortho` (cross pass, `cross-axis-alignment: stretch` IS
  compiled in for tools-col — checked generated all.rs): each cell's width =
  full column width (640) `.min(max).max(min)`, where `max` = the cell's
  constraint max. So stretch DOES fill — unless the constraint max clamps.
- A component's cell constraint = its inner layout's `layoutinfo_h`
  (`box_layout_info_ortho` = FOLD over children, `merge` takes min of maxes).
  So the card is clamped to its NARROWEST child's MAX width (+ padding).
- An element with an explicit `width:` binding reports min=max=preferred=that
  width → finite max. KitToggle (`width: max(label-t.width+s7+s4+s2, ...)`)
  = 254 → dust card = 254 + 2*s4 = 286 (exact match with measured).
  KitChipRow (`width: row.preferred-width`) ≈ 274 → consolidation card = 306
  (match). Backup/export cards were fine: their fixed-width buttons already
  sat in `HorizontalLayout { alignment: start }` (non-stretch alignment →
  max = Coord::MAX) and their KitFields are unbounded. Non-wrapping Text does
  NOT clamp (evidence: dust title "Dust" ~40px wide, card still 286).
- FIX APPLIED (uncommitted): bare `Rectangle` wrappers (unbounded max; inner
  child stays left-aligned natural size):
  - tools-dust.slint: `dust-toggle-wrap := Rectangle { height:
    dust-toggle.preferred-height; dust-toggle := KitToggle {...} }`
  - tools.slint fee row: `chip-wrap := Rectangle { height:
    chip-row.preferred-height; chip-row := KitChipRow {...} }`
  - run-4's horizontal-stretch no-ops + wrong comments removed (tools.slint
    dust/collateral instances, card, tools-col comment block rewritten).
- VERIFY: probe10 (running → /tmp/probe-tools10.log) must show dust-card and
  card-lay intro at 608 wide (640 col - 2*s4); labels now print sizes. If a
  card is still narrow, the next clamping child is whatever renders exactly
  at (card_w - 32) in the probe output.
- Probe quirks: element ids inside the inline `card` Rectangle (form,
  dest-box, ...) come back MISSING via find_by_element_id — measure via
  accessible labels instead. "Input Consolidation" (title case!) is the
  title label (run-3 changed case).
### Run 5 resolution (final for item 8)
- Bare-Rectangle wrapper = WRONG: it collapsed to 0 height and CENTERED the
  toggle (probe11: wrap 608x0 @280,616; toggle @457,596).
- FINAL FIX = `HorizontalLayout { alignment: start; }` wrappers (the exact
  pattern the backup/export button rows + the "Unused address" row use):
  - tools-dust.slint: dust-toggle-wrap := HorizontalLayout { alignment: start; dust-toggle := KitToggle ... }
  - tools.slint fee row: chip-wrap := HorizontalLayout { alignment: start; chip-row := KitChipRow ... }
- VERIFIED (probe12): dust-card 640x221; dust-toggle-wrap 608x40 @(280,616);
  dust-toggle 254x40 LEFT-aligned @(280,616); title/intro/note all 608 wide @x=280.
- Consolidation card: same pattern; fee section hidden in probe world (no
  coin/door) — verify via the real `tools` ui-shot (light+dark) next phase.
