//! P6-X37 (the owner, 11-26): Settings > "Decimal places" — the browsed RTM
//! amounts (Home's balances and recent rows, Activity's rows) follow the
//! chip at once, gui.toml keeps it across a restart, and the send review
//! sheet stays exact whatever the pick. All driven by real chip clicks.
//! P6-X47b (the X37 review's missing cases): the Futures list and Receive's
//! address totals follow the chip too, a transaction's detail stays exact
//! at 0 places, and a pick whose write fails keeps the old one.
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
use rl_core::api::{
    Balances, Draft, DraftId, FutureDirection, FutureLock, ReceiveAddress, ScriptView, TxDetail,
    TxStatus, TxSummary,
};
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
/// 456,400.00623425 RTM (the owner's round-down edge).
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
        reward: None,
        kind: Default::default(),
        issue: None,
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

/// Open a screen the way a user does (click-rule 2): its rail row, or for
/// Receive (no rail row) Home's Receive button. The rail is hidden on
/// Receive, so leaving it goes back first (Escape pops the stack, as in
/// ui_home).
fn go(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, to: Screen) {
    if app.get_route_mirror() == Screen::Receive.discriminant() {
        vm.lock().expect("vm lock").escape();
        pump();
    }
    match to {
        Screen::Receive => {
            rail(app, "Home", Screen::Home);
            ElementHandle::find_by_accessible_label(app, "Receive")
                .next()
                .expect("Home's Receive button")
                .mock_single_click(PointerEventButton::Left);
            pump();
            assert_eq!(app.get_route_mirror(), to.discriminant());
        }
        Screen::Futures => rail(app, "Futures", to),
        Screen::Settings => rail(app, "Settings", to),
        _ => panic!("go: no click path for this screen"),
    }
}

/// A decimals chip's name ("4 decimal places"; P6-X37 review C2: "1
/// decimal place").
fn chip_name(places: u8) -> String {
    if places == 1 {
        "1 decimal place".to_owned()
    } else {
        format!("{places} decimal places")
    }
}

/// A decimals chip.
fn pick(app: &rl_gui::App, places: u8) {
    click(app, &chip_name(places), AccessibleRole::Button);
}

/// The decimals chip that shows the pick (`accessible-checked`).
fn picked(app: &rl_gui::App) -> Vec<u8> {
    (0..=8)
        .filter(|&p| {
            find(app, &chip_name(p), AccessibleRole::Button)
                .and_then(|c| c.accessible_checked())
                .unwrap_or(false)
        })
        .collect()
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

// ── P6-X47b: the X37 review's missing cases ─────────────────────────────────

/// An incoming future of `sats`, confirmed, not spendable yet.
fn future(sats: u64) -> FutureLock {
    FutureLock {
        txid: Txid::of(&[9]),
        amount_sats: sats,
        maturity: Some(100),
        lock_time: None,
        confirmed_height: Some(50),
        confirmed_time: Some(rl_gui::vm::home::unix_now() - 600),
        spendable: false,
        direction: FutureDirection::Incoming,
        recipient: None,
    }
}

/// One used receive address that took `sats`.
fn received(sats: u64) -> ReceiveAddress {
    ReceiveAddress {
        address: Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address"),
        index: 0,
        label: None,
        used: true,
        payments: 1,
        received_sats: sats,
        last_used: None,
    }
}

/// The Futures list's incoming amounts.
fn futures_amounts(app: &rl_gui::App) -> Vec<String> {
    let rows = app.global::<rl_gui::Futures>().get_incoming();
    (0..rows.row_count())
        .map(|i| rows.row_data(i).expect("row").amount.to_string())
        .collect()
}

/// Receive's address rows' totals ("Received 1,234.56 RTM").
fn receive_totals(app: &rl_gui::App) -> Vec<String> {
    let rows = app.global::<rl_gui::Receive>().get_rows();
    (0..rows.row_count())
        .map(|i| rows.row_data(i).expect("row").meta.to_string())
        .collect()
}

/// P6-X37 review C1 and missing case 1: a chip click changes the Futures
/// list and Receive's address totals too. Receive's rows were built before
/// the pick, and it rebuilds them only when marked; with no new address
/// answer (none comes here), the next visit still showed the old decimals.
/// Red (C1): "Received 1,234.56 RTM" stayed after picking 4. Also C2: the
/// chip for 1 reads "1 decimal place".
#[test]
fn the_chip_changes_the_futures_list_and_the_receive_totals() {
    let _reset = ResetDisplay;
    let dir = temp_dir("futures-receive");
    let (app, vm) = app_on(Screen::Home, GuiConfig::defaults(dir.clone()));
    {
        let mut v = vm.lock().expect("vm lock");
        v.apply_futures(vec![future(LOCKED)], 120, Vec::new());
        v.apply_receive_list(Ok(vec![received(BIG)]), 100, false);
    }
    pump();
    go(&app, &vm, Screen::Receive);
    assert_eq!(receive_totals(&app), ["Received 1,234.56 RTM"]);
    go(&app, &vm, Screen::Futures);
    assert_eq!(futures_amounts(&app), ["456,400.00 RTM"]);

    go(&app, &vm, Screen::Settings);
    assert!(
        find(&*app, "1 decimal place", AccessibleRole::Button).is_some()
            && find(&*app, "1 decimal places", AccessibleRole::Button).is_none(),
        "C2: one place reads in the singular"
    );
    pick(&app, 4);
    go(&app, &vm, Screen::Futures);
    assert_eq!(futures_amounts(&app), ["456,400.0062 RTM"]);
    go(&app, &vm, Screen::Receive);
    assert_eq!(
        receive_totals(&app),
        ["Received 1,234.5678 RTM"],
        "C1: the next visit shows the new decimals"
    );

    go(&app, &vm, Screen::Settings);
    pick(&app, 1);
    assert_eq!(picked(&app), [1], "the singular chip picks 1");
    go(&app, &vm, Screen::Receive);
    assert_eq!(receive_totals(&app), ["Received 1,234.5 RTM"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X37 review missing case 2: at 0 places a transaction's detail still
/// shows the exact amount and fee (8 decimals, so the default 2 places
/// would change them too: nothing rests on fixture luck).
#[test]
fn a_transaction_detail_stays_exact() {
    let _reset = ResetDisplay;
    let dir = temp_dir("detail");
    let (app, vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    pick(&app, 0);
    let t = tx(3, 1_700_000_000, TxStatus::Confirmed, -123_456_789_012);
    {
        let mut v = vm.lock().expect("vm lock");
        v.open_tx_detail(t.txid.to_display_hex());
        v.apply_tx_detail(Some(TxDetail {
            summary: t,
            inputs: Vec::new(),
            outputs: Vec::new(),
            miner_fee_sats: Some(22_600),
            special_fee_sats: None,
        }));
    }
    pump();
    assert_eq!(app.get_route_mirror(), Screen::TxDetail.discriminant());
    let g = app.global::<rl_gui::TxDetail>();
    assert_eq!(g.get_amount().as_str(), "-1,234.56789012 RTM");
    assert_eq!(g.get_miner_fee().as_str(), "0.000226 RTM");
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X37 review missing case 3: a pick whose gui.toml write fails keeps
/// the old one. A toast says so, the chips and the example show the old
/// pick, and every browsed amount stays at it.
#[test]
fn a_failed_write_keeps_the_old_pick() {
    let _reset = ResetDisplay;
    let dir = temp_dir("failed-write");
    let (app, vm) = app_on(Screen::Home, GuiConfig::defaults(dir.clone()));
    feed(&vm);
    rail(&app, "Settings", Screen::Settings);
    pick(&app, 4);
    // A damaged gui.toml: the next save refuses before it writes.
    std::fs::write(dir.join("gui.toml"), "rtm_decimals = [[[").expect("damage gui.toml");
    pick(&app, 6);
    assert!(
        app.get_toast_message().starts_with("cannot save settings"),
        "a toast says so: {}",
        app.get_toast_message()
    );
    assert_eq!(
        app.global::<rl_gui::Settings>().get_rtm_decimals_choice(),
        4,
        "the choice goes back"
    );
    assert_eq!(picked(&app), [4], "the chips show the old pick");
    assert_eq!(
        example(&app),
        "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234.5678 RTM."
    );
    assert_eq!(format::rtm_decimals(), 4);
    rail(&app, "Home", Screen::Home);
    assert_eq!(balances(&app)[0], "1,234.5678 RTM", "Home stays at 4");
    let _ = std::fs::remove_dir_all(&dir);
}
