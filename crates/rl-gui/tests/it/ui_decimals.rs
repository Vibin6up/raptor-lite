//! P6-X37 (Michael 11-26): Settings > "Decimal places" — the browsed RTM
//! amounts (Home's balances and recent rows, Activity's rows) follow the
//! chip at once, gui.toml keeps it across a restart, and the send review
//! sheet stays exact whatever the pick. All driven by real chip clicks.
//!
//! The pick is process-wide (`format::rtm_decimals`, read by every browsed
//! amount). These tests write it, so they rely on the gate's serial run of
//! this binary (rl-gui is a `SERIAL_CRATES` member), and each puts the
//! default back when it ends (`ResetDisplay`).
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; this
//! allow covers the helpers (the other `it` modules' pattern).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{Balances, Draft, DraftId, ScriptView, TxStatus, TxSummary};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::config::GuiConfig;
use rl_gui::events::UiFlush;
use rl_gui::vm::format;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, ReviewVm, SendVm};
use rl_gui::vm::{self, AppVm};
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, Model};

const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
/// 1,234.56789012 RTM — the settings example's own amount.
const BIG: u64 = 123_456_789_012;
/// 0.009 RTM: "< 0.01 RTM" at 2 places, "0.0090 RTM" at 4.
const DUST: u64 = 900_000;
/// 456,400.00623425 RTM (Michael's round-down edge).
const LOCKED: u64 = 45_640_000_623_425;
/// 10,032.99999999 RTM maturing (P6-X36's line): "10,032.99 RTM" at 2 places,
/// never rounded up to 10,033.
const MATURING: u64 = 1_003_299_999_999;

// ── fixtures ────────────────────────────────────────────────────────────────

/// Puts the process-wide display settings back to the defaults when a test
/// ends (pass or fail).
struct ResetDisplay;

impl Drop for ResetDisplay {
    fn drop(&mut self) {
        format::reset_rtm_decimals();
        format::reset_time_settings();
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-decimals-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// The app on `initial`, node-less, with `cfg` seeded and the VM wired; tall
/// enough for the whole Settings form (the test backend skips clipped
/// elements).
fn app_on(initial: Screen, cfg: GuiConfig) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    another_app_on(initial, cfg)
}

/// [`app_on`] on a thread whose test platform is already up (the restart).
fn another_app_on(initial: Screen, cfg: GuiConfig) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1600.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        initial,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.apply_gui_config(cfg);
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), initial.discriminant());
    (app, vm)
}

fn tx(id: u8, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[id]),
        height: Some(100 + u32::from(id)),
        timestamp,
        status,
        net_sats: net,
        label: None,
        instant_locked: false,
        consolidation: false,
    }
}

/// A received 1,234.56789012 RTM and a sent 0.009 RTM.
fn txs() -> Vec<TxSummary> {
    let now = rl_gui::vm::home::unix_now();
    vec![
        tx(1, now - 600, TxStatus::Confirmed, 123_456_789_012),
        tx(2, now - 60, TxStatus::Unconfirmed, -900_000),
    ]
}

/// The wallet: balances and recent rows on Home, the same rows on Activity.
fn feed(vm: &Rc<Mutex<AppVm>>) {
    let mut v = vm.lock().expect("vm lock");
    v.handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: BIG,
            unconfirmed_sats: DUST,
            future_locked_sats: LOCKED,
            maturing_sats: MATURING,
        }),
        txs: txs(),
        ..Default::default()
    });
    v.apply_activity_page(None, &txs());
}

/// One event-loop pass, so queued `changed` handlers run (1.18.1).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

fn find(app: &impl ComponentHandle, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).find(|e| e.accessible_role() == Some(role))
}

fn click(app: &impl ComponentHandle, label: &str, role: AccessibleRole) {
    find(app, label, role)
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
        .mock_single_click(PointerEventButton::Left);
    pump();
}

/// A nav-rail row.
fn rail(app: &rl_gui::App, label: &str, want: Screen) {
    click(app, label, AccessibleRole::ListItem);
    assert_eq!(app.get_route_mirror(), want.discriminant());
}

/// A decimals chip ("4 decimal places").
fn pick(app: &rl_gui::App, places: u8) {
    click(
        app,
        &format!("{places} decimal places"),
        AccessibleRole::Button,
    );
}

/// Home's four balance lines, as the Home global holds them: Available,
/// Pending, Locked and (P6-X36) Maturing.
fn balances(app: &rl_gui::App) -> [String; 4] {
    let h = app.global::<rl_gui::Home>();
    [
        h.get_available_text().to_string(),
        h.get_pending_text().to_string(),
        h.get_locked_text().to_string(),
        h.get_maturing_text().to_string(),
    ]
}

/// Home's recent rows' amounts, newest first.
fn home_amounts(app: &rl_gui::App) -> Vec<String> {
    let rows = app.global::<rl_gui::Home>().get_rows();
    (0..rows.row_count())
        .map(|i| rows.row_data(i).expect("row").trailing.to_string())
        .collect()
}

/// Home's newest recent row.
fn home_row(app: &rl_gui::App) -> rl_gui::ActivityRow {
    app.global::<rl_gui::Home>()
        .get_rows()
        .row_data(0)
        .expect("row")
}

/// Activity's rows' amounts, newest first.
fn activity_amounts(app: &rl_gui::App) -> Vec<String> {
    let rows = app.global::<rl_gui::Activity>().get_rows();
    (0..rows.row_count())
        .map(|i| rows.row_data(i).expect("row").trailing.to_string())
        .collect()
}

/// An element labelled exactly `label` renders (the test backend yields
/// only visible elements).
fn shows(app: &rl_gui::App, label: &str) {
    assert!(
        ElementHandle::find_by_accessible_label(app, label)
            .next()
            .is_some(),
        "the screen shows \"{label}\""
    );
}

fn example(app: &rl_gui::App) -> String {
    let text = app
        .global::<rl_gui::Settings>()
        .get_rtm_decimals_example()
        .to_string();
    shows(app, &text);
    text
}

// ── the setting ─────────────────────────────────────────────────────────────

/// Two places by default; a chip click changes Home's balances and recent
/// rows at once (nothing is fed again) and Activity's rows, the example
/// under the chips follows, and gui.toml keeps the pick.
#[test]
fn the_chip_changes_home_and_activity_at_once() {
    let _reset = ResetDisplay;
    let dir = temp_dir("chip");
    let (app, vm) = app_on(Screen::Home, GuiConfig::defaults(dir.clone()));
    feed(&vm);
    assert_eq!(
        balances(&app),
        [
            "1,234.56 RTM",
            "< 0.01 RTM",
            "456,400.00 RTM",
            "10,032.99 RTM"
        ],
        "two places, cut — never rounded up"
    );
    assert_eq!(home_amounts(&app), ["-< 0.01 RTM", "+1,234.56 RTM"]);
    shows(&app, "Available 1,234.56 RTM");

    rail(&app, "Settings", Screen::Settings);
    assert!(
        find(&*app, "RTM decimal places", AccessibleRole::Groupbox).is_some(),
        "the chips are named"
    );
    assert_eq!(
        app.global::<rl_gui::Settings>().get_rtm_decimals_choice(),
        2
    );
    assert_eq!(
        example(&app),
        "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234.56 RTM."
    );

    pick(&app, 4);
    assert_eq!(
        app.global::<rl_gui::Settings>().get_rtm_decimals_choice(),
        4
    );
    assert_eq!(
        example(&app),
        "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234.5678 RTM."
    );
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").rtm_decimals,
        4,
        "gui.toml keeps the pick"
    );
    // Home, without a new flush (a wallet screen writes while shown —
    // P6-V41b — so the check is on Home).
    rail(&app, "Home", Screen::Home);
    assert_eq!(
        balances(&app),
        [
            "1,234.5678 RTM",
            "0.0090 RTM",
            "456,400.0062 RTM",
            "10,032.9999 RTM"
        ]
    );
    assert_eq!(home_amounts(&app), ["-0.0090 RTM", "+1,234.5678 RTM"]);
    // Activity, without a new page.
    rail(&app, "Activity", Screen::Activity);
    assert_eq!(activity_amounts(&app), ["-0.0090 RTM", "+1,234.5678 RTM"]);
    let row = app
        .global::<rl_gui::Activity>()
        .get_rows()
        .row_data(1)
        .expect("row");
    shows(
        &app,
        &format!("{} {} {}", row.title, row.subtitle, row.trailing),
    );
    rail(&app, "Home", Screen::Home);
    shows(&app, "Available 1,234.5678 RTM");
    let row = home_row(&app);
    shows(
        &app,
        &format!("{} {} {}", row.title, row.subtitle, row.trailing),
    );

    // The ends: 8 shows the full amount, 0 whole RTM (dust says "< 1").
    rail(&app, "Settings", Screen::Settings);
    pick(&app, 8);
    assert_eq!(example(&app), "Amounts show in full: 1,234.56789012 RTM.");
    rail(&app, "Home", Screen::Home);
    assert_eq!(
        balances(&app),
        [
            "1,234.56789012 RTM",
            "0.00900000 RTM",
            "456,400.00623425 RTM",
            "10,032.99999999 RTM"
        ]
    );
    rail(&app, "Settings", Screen::Settings);
    pick(&app, 0);
    assert_eq!(
        example(&app),
        "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234 RTM."
    );
    rail(&app, "Home", Screen::Home);
    assert_eq!(
        balances(&app),
        ["1,234 RTM", "< 1 RTM", "456,400 RTM", "10,032 RTM"]
    );
    assert_eq!(home_amounts(&app), ["-< 1 RTM", "+1,234 RTM"]);
    rail(&app, "Activity", Screen::Activity);
    assert_eq!(activity_amounts(&app), ["-< 1 RTM", "+1,234 RTM"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pick survives a restart: the next app starts at it (chip and
/// amounts), from gui.toml alone.
#[test]
fn the_pick_persists_across_a_restart() {
    let _reset = ResetDisplay;
    let dir = temp_dir("restart");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    pick(&app, 5);
    assert_eq!(GuiConfig::load(&dir).expect("reload").rtm_decimals, 5);

    let saved = GuiConfig::load(&dir).expect("reload");
    let (app2, vm2) = another_app_on(Screen::Home, saved);
    feed(&vm2);
    assert_eq!(
        balances(&app2),
        [
            "1,234.56789 RTM",
            "0.00900 RTM",
            "456,400.00623 RTM",
            "10,032.99999 RTM"
        ]
    );
    rail(&app2, "Settings", Screen::Settings);
    assert_eq!(
        app2.global::<rl_gui::Settings>().get_rtm_decimals_choice(),
        5
    );
    assert!(
        find(&*app2, "5 decimal places", AccessibleRole::Button)
            .and_then(|c| c.accessible_checked())
            .unwrap_or(false),
        "the chip shows the saved pick"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── what stays exact ────────────────────────────────────────────────────────

fn draft(value_sats: u64) -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00],
            address: Some(address),
            value_sats: Some(value_sats),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: 20_000,
        special_fee_sats: None,
        size_bytes: 226,
        warnings: Vec::new(),
        change_index: None,
        asset_change_index: None,
    }
}

/// At 0 places (whole RTM everywhere it browses) the send review sheet
/// still shows the exact amount, fee and total, to the sat.
#[test]
fn the_send_review_sheet_stays_exact() {
    let _reset = ResetDisplay;
    let dir = temp_dir("review");
    let (app, vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    pick(&app, 0);
    rail(&app, "Home", Screen::Home);
    feed(&vm);
    assert_eq!(balances(&app)[0], "1,234 RTM", "Home browses whole RTM");

    // The review sheet, filled the way `start_review`'s result does (the
    // headless backend never fires the event-loop hop).
    let mut send_vm = SendVm::new(Chain::Regtest);
    send_vm.set_spendable(200_000_000_000);
    send_vm.set_address(REGTEST_ADDR);
    send_vm.set_amount("1234.56789012");
    let req = send_vm.build_request().expect("request");
    let mut review = ReviewVm::new(req, Chain::Regtest);
    // The product call routes to the sheet itself (no global write).
    send::apply_plain_draft(&app, &mut send_vm, &mut review, Ok(draft(BIG)), false);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::SendReview.discriminant());
    let sheet = app.global::<rl_gui::SendReview>();
    assert_eq!(sheet.get_total().as_str(), "1,234.56809012");
    shows(&app, &format!("{REGTEST_ADDR} 1,234.56789012 RTM"));
    shows(&app, "Total leaving your wallet 1,234.56809012");
    let _ = std::fs::remove_dir_all(&dir);
}
