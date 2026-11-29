# RETRY-NOTES P6-X81b (dust follow-up)

Status (updated at iteration checkpoint): ALL code changes DONE; quick checks
GREEN except rl-gui clippy re-run was IN FLIGHT at checkpoint (background
process, log /tmp/clippy-gui-P6-X81b.log). No implementation work remains.

## What is written (git status --short) — committed as WIP <WIP-SHA>
- crates/rl-core/src/api.rs          — `sweep_dust` API removed; dust section
  doc updated (no "Sweep alone")
- crates/rl-core/src/send.rs         — `sweep_one_dust` removed; `Txid` import
  removed (now unused)
- crates/rl-core/tests/it/dust.rs    — sweep test + `fund_unconfirmed` gone; M2
  test `an_include_dust_plan_takes_the_dust_but_confirm_refuses_the_locked_collateral`
  (+ `Capture` broadcaster); counter loop rewritten to `for tag in [21u32..25]`
  (clippy explicit_counter_loop)
- crates/rl-core/tests/send.rs       — C3 `first_scan_flag_refuses_the_dust_sweep`
  removed (disclosed in .cards/P6-X81b.owns, P6-X81 precedent)
- crates/rl-gui/src/vm/tools.rs      — sweep trait/door/ToolsResult::Sweep/
  issue_tools_sweep/open_sweep_draft/tools_dust_sweep + wiring gone;
  `dust_shown` + `issue_tools_dust(fresh)` + `apply_dust_list(fresh, res)` +
  `set_dust_shown` in sync
- crates/rl-gui/ui/screens/tools-dust.slint — `dust-shown` in-property, card in
  `if ToolsDust.dust-shown`, NEW intro verbatim, Sweep-alone button/callback gone
- crates/rl-gui/ui/screens/tools.slint — comment only
- crates/rl-gui/src/shots/tools.rs   — sweep door impl + Draft import gone
- crates/rl-gui/tests/it/ui_tools.rs — fake's swept/sweep_err gone; sweep_draft
  helper gone; ScriptView import gone (unused); old dust test split into THREE:
  the_dust_section_unfreezes_the_frozen_coins_and_stays_open /
  the_tools_page_has_no_dust_entry_while_there_is_no_frozen_dust /
  one_frozen_dust_coin_shows_the_dust_entry_and_opens_the_screen
- .cards/P6-X81b.owns                — owns incl. tests/send.rs disclosure

## Red-first proof (done)
- M2 core test GREEN on current code; RED under scratch mutations (reverted):
  (a) remove collateral first_locked recheck in consolidate/mod.rs → FAILED at
  CollateralLocked assert; (b) force include_dust=false in rl-wallet
  coinselect/consolidate.rs → FAILED at plan.coins 6!=7.
- GUI: tools-dust.slint reverted (git stash) + set_dust_shown line removed →
  test1 FAILED "the new intro", test2 FAILED "no section while there is no
  dust"; restored → all 3 ok (13.16s).

## Quick-check results (claude 11-29 02:22 gate rule; log /tmp/quickchecks-P6-X81b.log)
1. cargo fmt --check            — clean (after one cargo fmt pass)
2. clippy rl-core --all-targets — GREEN (after Txid import + counter-loop fixes)
3. clippy rl-gui --all-targets  — FIRST RUN RED (unknown error, see
   /tmp/clippy-gui-P6-X81b.log re-run in flight at checkpoint; the first run's
   tail was cut — re-read that log)
4. test rl-core --lib --test-threads=1 — PASS
5. test rl-gui --lib --test-threads=1  — PASS
6. test rl-core --test it -- dust:: send_golden::sweep_refusals — PASS (3, 1.86s)
7. test rl-gui --test it -- ui_tools:: — PASS (51, 229s, shard-runner)
8. doc rl-core / rl-gui --no-deps — PASS
9. windows clippy rl-gui (--target x86_64-pc-windows-gnu) — PASS
10. owned-check --card P6-X81b — PASS (11 files, all in globs)

## Remaining (numbered, smallest first)
1. Check /tmp/clippy-gui-P6-X81b.log (re-run of step 3). If red, read the error,
   fix minimally in rl-gui, re-run. (The first red run's error was not captured
   — its tail showed only slint build warnings from hosts.slint:81 KitToggle,
   which are PRE-EXISTING and not a rustc lint.)
2. After any rust edit: `~/.cargo/bin/cargo fmt --check` (and the crate's clippy
   again if code changed). Doc-comment-only edits need none.
3. `git fetch origin && git merge --no-edit origin/main` (conflict → block
   dependency). If main moved, re-run quick checks affected by the move.
4. rm RETRY-NOTES-p6-x81b-dustfix.md
5. Single commit: `git add -A && git commit -F /tmp/msg-P6-X81b.txt` (write it
   with write_file; NO trigger words). Subject:
   "[P6-X81b] rl-core + rl-gui: dust follow-up — remove Sweep alone, hide Dust when none"
   Body: M1 (remove end-to-end + golden note), M2 (visibility gate), M3 (one
   collateral test), red-first evidence, quick-check summary + log paths.
   Trailer: `Card: P6-X81b`. Squash the WIP into it (`git reset --soft <base>`
   BEFORE add -A is wrong order — do: git add -A; git reset --soft <base>;
   git commit -F … so WIP+new land in ONE commit). Base commit: d93dcc48
   (or the merge commit after step 3 — reset to the merge commit's parent?
   NO: reset --soft to the commit BEFORE the WIP, i.e. the tip where WIP was
   made, then commit everything as one. Simplest: the WIP commit IS the base;
   `git reset --soft <WIP-SHA-parent>` … check `git log --oneline -5` first.)
6. Push to LOCAL origin: `git push origin swarm/p6-x81b-dustfix` (never main,
   never GitHub).
7. kanban_complete t_1fd0e5fb: items done-or-not, quick-check last lines +
   /tmp/quickchecks-P6-X81b.log + /tmp/clippy-gui-P6-X81b.log, clippy lines,
   red-first evidence, NEW TEXT: intro = "Coins too small to move economically
   are frozen when they arrive. Unfreeze one to spend it with your other coins."
   Removed strings: "Sweep alone" button; old intro "...Unfreeze one, or sweep
   it alone — it goes through the normal send review, which shows the fee.";
   sweep_one_dust refusal messages (WIF-only wallet; Unknown coin; already
   spent; held by consolidation; asset/immature/future-locked/not confirmed).
   Do NOT merge to main (rc.2 — Claude reviews and lands).

## Processes
None of mine left running (no regtest harness started; the two background cargo
processes for this card are the quick-check chain [done] and the rl-gui clippy
re-run [in flight → /tmp/clippy-gui-P6-X81b.log]).
