// P6-G33 — screen-reader names carry the VALUE (finding 062, item 1).
//
// In Slint an `accessible-label` on a `Text` REPLACES its content for a screen
// reader, so a text whose content is the information must carry the value in
// its name ("Pending balance 0.5 RTM", not just "Pending balance"); where the
// content speaks for itself (an unlock countdown) the constant label is
// removed so the text reads as itself. A kit field's validation error is
// announced through its `accessible-description`. These tests pin the names
// through the accessibility tree (the testing backend), so a regression back
// to a constant name fails here.
//
// Node-less: the Home / Activity / Receive screens never talk to a `Core`
// themselves — state arrives through the pump's flushes, so the tests feed
// `UiFlush`es (and `ReceiveData`) straight into the app VM.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_core::api::{
    Balances, FutureDirection, FutureLock, PeerSummary, Snapshot, SyncPhase, SyncProgress,
    TxStatus, TxSummary,
};
use rl_core::{Address, BlockHash, Params, Txid};
use rl_gui::FieldHost;
use rl_gui::events::{TipInfo, UiFlush, snapshot_to_flush};
use rl_gui::qr::qr_to_pixels;
use rl_gui::vm::receive::ReceiveData;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, Model, SharedString};

// ── fixtures (the small node-less shapes each screen consumes) ──────────────

fn tx(id: u32, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[(id & 0xff) as u8, ((id >> 8) & 0xff) as u8]),
        height: Some(1_000 + id),
        timestamp,
        status,
        net_sats: net,
        label: None,
        instant_locked: false,
        consolidation: false,
        issue: None,
    }
}

fn tip_flush(height: u32) -> UiFlush {
    UiFlush {
        tip: Some(TipInfo {
            height,
            hash: BlockHash::of(&[9]),
            chainlocked: true,
        }),
        ..Default::default()
    }
}

/// A future lock: confirmed `confirmed_age` seconds ago, locked for
/// `lock_secs` (Core's `lockTime` is a DURATION from the confirming block).
fn future_lock(id: u32, confirmed_age: i64, lock_secs: i64) -> FutureLock {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    FutureLock {
        txid: Txid::of(&[(id & 0xff) as u8, ((id >> 8) & 0xff) as u8]),
        amount_sats: 2_000_000_000,
        maturity: None,
        lock_time: Some(lock_secs as i32),
        confirmed_height: Some(1_900),
        confirmed_time: Some(now - confirmed_age),
        spendable: false,
        direction: FutureDirection::Incoming,
        recipient: None,
    }
}

/// A steady-state snapshot with a given balance set (mirrors ui_home).
fn fake_snapshot(balances: Balances) -> Snapshot {
    Snapshot {
        balances,
        sync: SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 1_458_817,
            target_height: 1_458_817,
            peers: 3,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        },
        tip_height: 1_458_817,
        tip_hash: BlockHash::of(&[1]),
        tip_chainlocked: true,
        peers: PeerSummary {
            connected: 3,
            limit: 8,
            distinct_subnets: 2,
        },
    }
}

// A node-captured mainnet vector address (test-vectors/addresses/mainnet.json).
fn sample_address(which: u8) -> Address {
    let s = if which == 0 {
        "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh" // p2pkh
    } else {
        "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx" // p2sh
    };
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

/// A `receive_address` result carrying the address's own saved label.
fn labeled_data_for(which: u8, label: &str) -> ReceiveData {
    let address = sample_address(which);
    let qr = qr_to_pixels(&address.display(&Params::MAINNET))
        .expect("the sample address encodes a QR symbol");
    ReceiveData {
        address,
        qr,
        label: Some(label.to_string()),
    }
}

// ── app setup (the same shape as ui_home / ui_activity, without a Core) ─────

fn app_on(screen: Screen) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        screen,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), screen.discriminant());
    (app, vm)
}

fn home(app: &rl_gui::App) -> rl_gui::Home<'_> {
    app.global::<rl_gui::Home>()
}

fn receive(app: &rl_gui::App) -> rl_gui::Receive<'_> {
    app.global::<rl_gui::Receive>()
}

fn activity(app: &rl_gui::App) -> rl_gui::Activity<'_> {
    app.global::<rl_gui::Activity>()
}

// ── tests ───────────────────────────────────────────────────────────────────

/// 062 item 1: the Home pending balance announces the AMOUNT, not just the
/// words "Pending balance". Red on main, where the label was the constant
/// "Pending balance" (never the value).
#[test]
fn home_pending_balance_name_carries_the_amount() {
    let (app, vm) = app_on(Screen::Home);
    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
            confirmed_sats: 1_250_000_000,
            unconfirmed_sats: 50_000_000, // 0.5 RTM
            future_locked_sats: 200_000_000,
            maturing_sats: 0,
        })));

    let pending = home(&app).get_pending_text();
    let amount = pending.as_str();
    assert_eq!(amount, "0.50 RTM", "the screen shows 0.50 RTM pending");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &format!("Pending balance {amount}"))
            .next()
            .is_some(),
        "the pending balance is announced as \"Pending balance {amount}\""
    );
}

/// 062 item 1: an Activity future row's unlock countdown reads as ITS OWN
/// text (the constant "unlock countdown" label is gone). Red on main, where
/// the countdown announced the constant "unlock countdown", never the text.
#[test]
fn activity_countdown_reads_as_its_own_text() {
    let (app, vm) = app_on(Screen::Activity);
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx(90, 450, TxStatus::Confirmed, -2_000_000_000)]);

    // The Futures filter shows the single lock row (so its countdown renders).
    ElementHandle::find_by_accessible_label(app.as_ref(), "Futures filter")
        .next()
        .expect("the Futures chip")
        .mock_single_click(PointerEventButton::Left);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx(90, 450, TxStatus::Confirmed, -2_000_000_000)]);
    vm.lock()
        .expect("vm lock")
        .apply_aux(vec![future_lock(90, 3_600, 3_600)], vec![]);

    let rows = activity(&app).get_rows();
    let countdown = rows.row_data(0).expect("row 0").countdown.clone();
    assert!(
        !countdown.as_str().is_empty(),
        "the future row carries a countdown ({countdown})"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), countdown.as_str())
            .next()
            .is_some(),
        "the unlock countdown is announced by its own text ({countdown})"
    );
}

/// 062 item 1: a saved address label is announced by the label field's VALUE
/// (the field's name is "Label"; a reader hears the value, "Coffee shop").
/// Regression guard: the old constant "address label" name was already removed
/// by P6-V11 (row-based layout), so this holds on main and pins it.
#[test]
fn receive_saved_label_is_announced() {
    let (app, vm) = app_on(Screen::Receive);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Receive.discriminant(),
        "the route is the receive screen"
    );
    vm.lock()
        .expect("vm lock")
        .apply_receive(Ok(labeled_data_for(0, "Coffee shop")));

    assert_eq!(
        receive(&app).get_label_value().as_str(),
        "Coffee shop",
        "the field is seeded with the saved label"
    );
    let field = ElementHandle::find_by_accessible_label(app.as_ref(), "Label")
        .find(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
        .expect("the label field (text input)");
    let val = field
        .accessible_value()
        .map(|s| s.to_string())
        .unwrap_or_default();
    assert!(
        val.contains("Coffee shop"),
        "the saved label reads as the field's value (got {val:?})"
    );
}

/// 062 item 1: the Activity search box is named "Search labels" — without a
/// visible label its reserved slot would push the title row, so it used to
/// announce as the generic "field". Red on main, where it read as "field".
#[test]
fn activity_search_box_named_search_labels() {
    let (app, _vm) = app_on(Screen::Activity);
    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "Search labels")
        .next()
        .expect("the search box is named \"Search labels\"");
    assert_eq!(
        search.accessible_role(),
        Some(AccessibleRole::TextInput),
        "it is the search input"
    );
}

/// 062 item 1: a kit field with a validation error announces that error as its
/// `accessible-description` (the error line's role is `none`, so otherwise it
/// is never spoken). Red on main, where the description was unset.
#[test]
fn kit_field_error_announced_as_description() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.show().expect("show");
    host.set_error(SharedString::from("Required"));

    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("the field input");
    let desc = input
        .accessible_description()
        .map(|s| s.to_string())
        .unwrap_or_default();
    assert_eq!(
        desc, "Required",
        "the validation error is announced with the field"
    );
}
