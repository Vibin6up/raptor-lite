//! Assets screen UI tests (P5-A4-1, PLAN §7.2/§6.8): a fungible and a unique
//! asset render (the card's UI spec); the unverified state shows the short id,
//! raw base units and the badge AND disables the Send button (PLAN §6.8,
//! Fable 041); `[0, 100, 150, 151]` shows "#0–#99, #150"; a row tap opens the
//! asset detail; and a failed fetch lands one toast (the error path).
//!
//! Node-less: the screen never talks to a `Core` itself — the fetch arrives
//! through the pump's `VmResult`s, so the tests feed it straight into the
//! app VM via [`AppVm::apply_assets`] (exactly what the command thread
//! delivers). No network, no wallet.
//!
//! The asset send itself (→ the review sheet) is P5-A4-1b: the Send button's
//! enabled/disabled state is this card's deliverable; its callback is wired
//! to nothing until then.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::init_no_event_loop;
use rl_core::api::AssetBalance;
use rl_core::{AssetMeta, MetaSource};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;

// ── fixtures ────────────────────────────────────────────────────────────────

/// A display-hex asset id (the creating NewAsset txid) with a distinct
/// 8-char head, padded to 64 chars.
fn aid(prefix: &str) -> String {
    format!("{prefix:0<64}")
}

fn meta(name: &str, decimals: u8, unique: bool) -> AssetMeta {
    AssetMeta {
        name: name.to_owned(),
        decimals,
        unique,
    }
}

fn bal(id: &str, meta: Option<AssetMeta>, balance: i64, unique_ids: Vec<u64>) -> AssetBalance {
    AssetBalance {
        asset_id: id.to_owned(),
        meta,
        balance,
        unique_ids,
    }
}

/// The app on Assets with the VM wired (node-less: no `Core`).
fn app_on_assets() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Assets,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "the route mirror shows Assets"
    );
    (app, vm)
}

/// The rows as displayed: `(name, amount, ranges, unverified)`.
fn rows(app: &rl_gui::App) -> Vec<(String, String, String, bool)> {
    let g = app.global::<rl_gui::Assets>();
    let model = g.get_rows();
    let mut out = Vec::new();
    for i in 0..model.row_count() {
        let r = model.row_data(i).expect("the row exists");
        out.push((
            r.name.as_str().to_owned(),
            r.amount.as_str().to_owned(),
            r.ranges.as_str().to_owned(),
            r.unverified,
        ));
    }
    out
}

/// The first-sight note ("" = not showing).
fn note(app: &rl_gui::App) -> String {
    app.global::<rl_gui::Assets>()
        .get_note()
        .as_str()
        .to_owned()
}

/// The detail screen's global as displayed:
/// `(has_asset, name, status, send_enabled, amount, unit, decimals, ranges)`.
fn detail(app: &rl_gui::App) -> (bool, String, String, bool, String, String, String, String) {
    let g = app.global::<rl_gui::AssetDetail>();
    (
        g.get_has_asset(),
        g.get_name().as_str().to_owned(),
        g.get_status().as_str().to_owned(),
        g.get_send_enabled(),
        g.get_amount().as_str().to_owned(),
        g.get_unit().as_str().to_owned(),
        g.get_decimals().as_str().to_owned(),
        g.get_ranges().as_str().to_owned(),
    )
}

// ── 1. a fungible and a unique asset render (the card's UI spec) ───────────

#[test]
fn fungible_and_unique_assets_render() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").apply_assets(
        vec![
            bal(
                &aid("gam"),
                Some(meta("GAMMA", 2, false)),
                12_500_000,
                Vec::new(),
            ),
            bal(
                &aid("pfp"),
                Some(meta("PFP", 0, true)),
                10_100_000_000,
                vec![0, 100, 150, 151],
            ),
        ],
        HashMap::from([
            (aid("gam"), MetaSource::Verified),
            (aid("pfp"), MetaSource::Verified),
        ]),
    );

    let r = rows(&app);
    assert_eq!(r.len(), 2, "one row per held asset");
    // The fungible: the metadata name + the amount in its decimals.
    assert_eq!(r[0].0, "GAMMA");
    assert_eq!(r[0].1, "12.5", "the amount in the asset's decimals");
    assert_eq!(r[0].2, "", "no ranges for a fungible");
    assert!(!r[0].3);
    // The unique: the count (its "amount") + the ID ranges.
    assert_eq!(r[1].0, "PFP");
    assert_eq!(r[1].1, "101", "the unique count");
    assert!(!r[1].3);
    assert_eq!(
        r[1].2, "#0–#99, #150",
        "[0, 100, 150, 151] shows \"#0–#99, #150\""
    );
}

// ── 2. the first-sight note (PLAN §7.1) ────────────────────────────────────

#[test]
fn first_visit_note_explains_and_is_sticky() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &aid("gam"),
            Some(meta("GAMMA", 2, false)),
            1_000_000,
            Vec::new(),
        )],
        HashMap::from([(aid("gam"), MetaSource::Verified)]),
    );
    let n = note(&app);
    assert!(
        n.contains("token on Raptoreum"),
        "the note explains assets: {n}"
    );

    // A data refresh does not flash the note away (sticky until the user
    // acts).
    vm.lock().expect("vm lock").apply_assets(
        vec![
            bal(
                &aid("gam"),
                Some(meta("GAMMA", 2, false)),
                1_000_000,
                Vec::new(),
            ),
            bal(
                &aid("bet"),
                Some(meta("BETA", 0, false)),
                1_000_000_000,
                Vec::new(),
            ),
        ],
        HashMap::from([
            (aid("gam"), MetaSource::Verified),
            (aid("bet"), MetaSource::Verified),
        ]),
    );
    assert!(
        note(&app).contains("token on Raptoreum"),
        "sticky across a data refresh"
    );

    // Once the user acts (a row tap) and returns to the list, it is gone.
    vm.lock().expect("vm lock").open_asset_detail(aid("gam"));
    vm.lock().expect("vm lock").navigate(Screen::Assets);
    assert_eq!(note(&app), "", "retired after the tap");
}

// ── 3. the unverified state: short id, raw units, badge, Send disabled ─────

#[test]
fn unverified_asset_disables_send() {
    let (app, vm) = app_on_assets();
    let id = aid("a1b2");
    vm.lock()
        .expect("vm lock")
        .apply_assets(vec![bal(&id, None, 12_000_000, Vec::new())], HashMap::new());

    let r = rows(&app);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, "a1b20000…", "the short id, not a name");
    assert_eq!(r[0].1, "12,000,000", "raw base units, not decimals");
    assert!(r[0].3, "the badge marks it unverified");

    // The detail: the Send button is disabled (PLAN §6.8, Fable 041).
    vm.lock().expect("vm lock").open_asset_detail(id);
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "the row tap opened the detail screen"
    );
    let d = detail(&app);
    assert!(d.0, "the asset is selected");
    assert_eq!(d.1, "a1b20000…");
    assert_eq!(d.2, "No metadata");
    assert!(!d.3, "PLAN §6.8: sending stays disabled until verified");
    assert_eq!(d.4, "12,000,000", "raw base units on the detail");
}

/// Metadata from an UNVERIFIED source is equally unusable (PLAN §6.8).
#[test]
fn unverified_source_also_disables_send() {
    let (app, vm) = app_on_assets();
    let id = aid("unv");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &id,
            Some(meta("EXPLORER-NOT-PROVEN", 4, false)),
            12_000_000,
            Vec::new(),
        )],
        HashMap::from([(id.clone(), MetaSource::Unverified)]),
    );

    let r = rows(&app);
    assert!(r[0].3, "an unverified source still badges the row");
    assert_eq!(r[0].0, "unv00000…", "the short id — the name is not shown");

    vm.lock().expect("vm lock").open_asset_detail(id);
    let d = detail(&app);
    assert!(!d.3, "sending stays disabled for an unverified source");
    assert_eq!(d.2, "Unverified");
}

// ── 4. a verified asset enables the Send button ────────────────────────────

#[test]
fn verified_asset_enables_send() {
    let (app, vm) = app_on_assets();
    let id = aid("pfp");
    vm.lock().expect("vm lock").apply_assets(
        vec![bal(
            &id,
            Some(meta("PFP", 0, true)),
            10_100_000_000,
            vec![0, 100, 150, 151],
        )],
        HashMap::from([(id.clone(), MetaSource::Verified)]),
    );

    vm.lock().expect("vm lock").open_asset_detail(id);
    let d = detail(&app);
    assert!(d.0);
    assert_eq!(d.1, "PFP");
    assert_eq!(d.2, "Verified");
    assert!(d.3, "a verified source enables the Send button");
    assert_eq!(d.4, "101", "the count as the amount");
    assert_eq!(d.5, "PFP · 101 NFT", "the unit line names the NFT count");
    assert_eq!(d.6, "0");
    assert_eq!(d.7, "#0–#99, #150");
}

// ── 5. the detail empty state (no selection / unknown id) ──────────────────

#[test]
fn detail_without_selection_shows_empty_state() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").navigate(Screen::AssetDetail);
    let d = detail(&app);
    assert!(!d.0, "nothing selected → the empty state");

    vm.lock().expect("vm lock").open_asset_detail(aid("ghost"));
    let d = detail(&app);
    assert!(!d.0, "an id the held list does not know → the empty state");
}

// ── 6. the error path: a failed fetch lands one toast ──────────────────────

#[test]
fn assets_error_lands_a_toast() {
    let (app, vm) = app_on_assets();
    vm.lock().expect("vm lock").apply_assets_error();
    assert!(app.get_toast_visible(), "the error toast is on screen");
    assert_eq!(app.get_toast_message().as_str(), "Failed to load assets");
}
