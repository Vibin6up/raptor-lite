# RETRY-NOTES P6-AS9a (run 2, 2026-11-29 ~iter 215)

## State
WIP commits on `swarm/p6-as9a-createform`. Tree COMPILES CLEAN:
`cargo check -p rl-gui --all-targets` exit 0 (verified this run).
Do NOT re-implement items 1-8 below — they are committed.

## Done (committed WIP)
1. `.cards/P6-AS9a.owns`, router route 25 (Screen::AssetCreate, ALL=26, title).
2. `vm/messages.rs`: all spec §4 strings + asset_fee_line(fee_rtm) +
   asset_draft_refusal(&CoreError) (Other(msg)->msg, else generic).
3. `vm/asset_create.rs` (~1190 ln): AssetCreateDoor trait + CoreAssetCreateDoor
   (CoreHandle::call, flatten_result), field check fns (name reserved+pattern,
   amount 1..=21e9, mints 1..=65535, decimals 0..=8, ref hash <=128),
   max_supply_line (let-else, no ?), pickers (OwnerSel/TargetSel),
   build_request -> AssetCreateRequest, apply_result (choices->default row;
   draft Ok->fee_rtm+last_draft TODO(P6-AS9b); Err->inline refusal),
   sync_to_global/wire_asset_create, impl AppVm block, 9 unit tests.
   Compile fixes this run: choice_row(c, params) — Address has NO Display,
   use address.display(params_for(network)) (tx_detail::params_for:300);
   #[derive(Debug)] AssetCreateResult; ComponentHandle import.
4. `ui/screens/asset-create.slint`: global AssetCreate (props match VM View
   exactly) + AssetCreateScreen (KitPageHeader "Create asset" w/ built-in
   Back->Nav.back(), name/decimals/amount/mints KitFields + InfoDot
   KitHoverTip + max-supply line, owner dest-box picker w/ New address
   KitButton + imported warning, Mint-to picker w/ outside-address row,
   updatable KitToggle+help, ref hash KitField, fee line, inline refusal,
   Cancel (Nav.back()) + Review (disabled until review-enabled),
   full-screen confirm overlay w/ verbatim popup strings, focus-first()
   counter). Nav import added; dead init block removed.
5. `vm/mod.rs`: module decl, VmResult::AssetCreate + Debug arm, AppVm field +
   constructor door, enter_screen route 25, escape, pump arm, set_network,
   sync_all, wire_asset_create in wire block (7671), AssetsGlobal
   on_create_requested. Removed unused AssetCreateGlobal import (line 83).
6. app.slint: import + strip-shown(25) + focus-current(25) + screen instance.
7. hosts.slint: AssetCreate re-export.
8. assets.slint: KitButton "Create asset" -> Assets.create-requested() callback.

## Remaining (numbered, smallest first)
1. Run the 9 unit tests: `cargo test -p rl-gui --lib vm::asset_create`
   (never ran green yet).
2. `tests/it/ui_asset_create.rs` + `mod ui_asset_create;` in tests/it/main.rs:
   REAL-CONTROL tests (card requires red first): each field check via
   set_accessible_value, max-supply line, both pickers incl. imported-only
   no-New-address, popup confirm/cancel, Review off w/ bad field, door called
   with exact request. Harness: `tests/it/ui_tools.rs:480-640` (AppVm::new,
   init_no_event_loop, fake door via set_asset_create_door, pump_results;
   window 1024x900 after show per P5-A2-3). WRITE THEM, RUN THEM RED (record
   the red output), then fix until green.
3. Shots: `src/shots/asset_create.rs` + register in `src/shots/mod.rs`
   (pattern `src/shots/assets_empty.rs`); run `cargo xtask ui-shots
   --screen asset_create`, view PNGs (light/dark/min-size).
4. `cargo fmt` + `cargo clippy -p rl-gui --all-targets -- -D warnings`.
5. G0: `cargo xtask gate card --crate rl-gui --card P6-AS9a > /tmp/g0-rl-gui-P6-AS9a.log 2>&1`
   (no regtest harness needed — live bins soft-skip; bootstrap.rs self-manages).
6. Windows clippy: `cargo clippy -q -p rl-gui --lib --target x86_64-pc-windows-gnu -- -D warnings`.
7. Finish: `git fetch origin && git merge --no-edit origin/main` FIRST, then
   squash WIPs (git reset --soft <start commit>; git add -A before commit)
   into one `[P6-AS9a] rl-gui: create asset form (fields, checks, pickers)`
   commit + trailer `Card: P6-AS9a`; delete this file before the final commit;
   push LOCAL origin only.
8. kanban_complete: per-item done/not + G0 last lines + red-then-green
   evidence (the red run from step 2's first execution).

## Facts (do not re-derive)
- Address: display(&Params), parse(&str,&Params) (rl-primitives/address.rs:73);
  Params::{MAINNET,REGTEST}; test vector R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu.
- KitField{label,placeholder,error,max-width,edited}; KitToggle{label,checked
  in-out,disabled,changed}; KitListRow{title,selected,clicked};
  KitPageHeader{title} (Back button built in); KitHoverTip{text,shown,
  anchor-x/y,anchor-width/height,area-width/height}. Nav.back() wired at
  mod.rs:7682. Route 25; strip-shown includes 25; no rail.
- No processes started; no harness up. Touch files (git ls-files -z |
  xargs -0 touch -c --) before building if another tree built meanwhile.
