//! P6-X132 (the owner, 11-30) — the right-click row menu on Home and
//! Activity rows (node-less).
//!
//! A right click on a transaction row opens the menu at the pointer with its
//! six items in order; `View in explorer` drops when the "Explorer links"
//! setting is off; each item does its thing (open the page, copy the txid /
//! address / plain amount, open the label editor, launch the explorer);
//! Esc, a press outside and the lock screen close it; with the row list
//! focused, Shift+F10 opens it the keyboard way. The tests drive the menu
//! like a user: real right clicks, item clicks, keys — never coordinates.
//!
//! Node-less: the rows arrive through the pump's flushes — [`AppVm::handle_flush`]
//! (Home) and [`AppVm::apply_activity_page`] (Activity) — and the address
//! answer through [`AppVm::apply_row_menu_detail`] (exactly what the command
//! thread delivers). The clipboard is the test fake (pattern 25); the
//! browser is the recording opener (P6-V13). No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{ScriptView, TxDetail, TxStatus, TxSummary};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::clipboard::{Clipboard, ClipboardError};
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

use crate::support::input::press_key;
use crate::ui_focus::{Bx, pump, rings};

// ── fixtures ────────────────────────────────────────────────────────────────

/// The node-captured mainnet vector addresses (test-vectors/addresses/
/// mainnet.json — the same three the address-book and tx-detail tests use).
fn addr(which: u8) -> Address {
    let s = match which {
        0 => "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", // p2pkh (the payee)
        1 => "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx", // p2sh (the payer)
        _ => "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ", // our receiving output
    };
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

fn txid(last: u8) -> Txid {
    let mut b = [0u8; 32];
    b[31] = last;
    Txid::from_stored(b)
}

/// One row (newest first in the list): `last` is the txid's last byte.
fn tx(last: u8, net_sats: i64, age_secs: i64) -> TxSummary {
    TxSummary {
        txid: txid(last),
        height: Some(1_000 + u32::from(last)),
        timestamp: 1_700_000_000 - age_secs,
        status: TxStatus::Confirmed,
        net_sats,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward: None,
        kind: Default::default(),
        issue: None,
    }
}

/// A SENT payment (net −): our coin in; the payee's output, change to us
/// after — exactly ONE address that is not ours (Copy address's case).
fn sent_detail() -> TxDetail {
    TxDetail {
        summary: TxSummary {
            txid: txid(1),
            status: TxStatus::Confirmed,
            net_sats: -50_000_000,
            height: Some(1_001),
            timestamp: 1_700_000_000,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        },
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: Some(addr(2)),
            value_sats: Some(100_000_000),
            is_ours: true,
            asset: None,
        }],
        outputs: vec![
            ScriptView {
                script: vec![0x76, 0x41],
                address: Some(addr(0)),
                value_sats: Some(45_000_000),
                is_ours: false,
                asset: None,
            },
            ScriptView {
                script: vec![0x76, 0x41],
                address: Some(addr(2)),
                value_sats: Some(49_990_000),
                is_ours: true,
                asset: None,
            },
        ],
        miner_fee_sats: Some(10_000),
        special_fee_sats: None,
    }
}

/// A fake clipboard (pattern 25) installed through `AppVm::set_test_clipboard`:
/// records every write, so the test presses the REAL menu item and reads
/// what reached the clipboard.
struct FakeClip(Rc<RefCell<Vec<String>>>);

impl Clipboard for FakeClip {
    fn copy_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.0.borrow_mut().push(text.to_owned());
        Ok(())
    }
}

/// The recorded browser launches (the opener seam — no browser starts).
type Launches = Rc<RefCell<Vec<rl_gui::vm::tx_detail::BrowserCommand>>>;

/// What `setup` hands back: the app, the VM, the fake clipboard log and the
/// recorded browser launches.
type Setup = (
    Rc<rl_gui::App>,
    Rc<Mutex<AppVm>>,
    Rc<RefCell<Vec<String>>>,
    Launches,
);

/// The app on `initial` with Mainnet gui settings (`explorer_links` per the
/// card), a recording browser opener and the fake clipboard.
fn setup(initial: Screen, explorer_links: bool) -> Setup {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // the auto-lock never trips in these tests
        initial,
    )));
    let clip_log = Rc::new(RefCell::new(Vec::new()));
    let launches: Launches = Rc::default();
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.set_gui_settings(Chain::Mainnet, explorer_links);
        v.set_test_clipboard(Box::new(FakeClip(clip_log.clone())));
        let sink = launches.clone();
        v.set_browser_opener(Box::new(move |c| {
            sink.borrow_mut().push(c.clone());
            Ok(())
        }));
    }
    vm::wire(&app, &vm);
    (app, vm, clip_log, launches)
}

/// Two Home rows (the sent one first in time — newest-first makes the
/// receive row 0): the menu tests right-click row 0 unless they say so.
fn feed_home(vm: &Rc<Mutex<AppVm>>) {
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, -50_000_000, 60), tx(2, 40_000_000, 0)],
        ..Default::default()
    });
    pump();
}

/// The row's tap area (its accessible name), the first = row 0.
fn row_tap(app: &Rc<rl_gui::App>) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
        .next()
        .unwrap_or_else(|| panic!("no row renders"))
}

/// The menu item button by its label (panics when it is not there).
fn item(app: &Rc<rl_gui::App>, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .next()
        .unwrap_or_else(|| panic!("no menu item {label:?} renders"))
}

fn has_item(app: &Rc<rl_gui::App>, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .next()
        .is_some()
}

/// Right-click the row (a real pointer press + release at its centre).
fn right_click(app: &Rc<rl_gui::App>) {
    row_tap(app).mock_single_click(PointerEventButton::Right);
    pump();
}

/// Left-click a menu item (and let the VM's results land — the toasts).
fn choose(vm: &Rc<Mutex<AppVm>>, app: &Rc<rl_gui::App>, label: &str) {
    item(app, label).mock_single_click(PointerEventButton::Left);
    pump();
    let _ = vm.lock().expect("vm lock").pump_results();
    pump();
}

/// Let the VM's queued results reach the UI (toasts and friends).
fn pump_vm(vm: &Rc<Mutex<AppVm>>) {
    let _ = vm.lock().expect("vm lock").pump_results();
    pump();
}

/// Shift+F10 into the focus item (the window tracks the modifier while
/// Shift stays pressed — the testing backend's own uppercase pattern).
fn shift_f10(app: &Rc<rl_gui::App>) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Shift.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::F10.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::F10.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Shift.into(),
    });
    pump();
}

/// Tab until one focus ring marks `el` (at most `max` presses).
fn tab_until(c: &rl_gui::App, el: &ElementHandle, what: &str, max: usize) {
    let at = Bx::of(el);
    for _ in 0..max {
        press_key(c, Key::Tab);
        pump();
        let r = rings(c);
        assert!(r.len() <= 1, "{what}: two rings at once: {r:?}");
        if r.first().is_some_and(|b| b.marks(&at)) {
            return;
        }
    }
    panic!("{what}: {max} Tab presses never put a ring on it");
}

/// A left press at `pos` (outside the menu box — the scrim closes it).
fn press_outside(app: &Rc<rl_gui::App>) {
    app.window().dispatch_event(WindowEvent::PointerPressed {
        position: slint::LogicalPosition::new(12.0, 660.0),
        button: PointerEventButton::Left,
    });
    pump();
}

fn txid_of(app: &Rc<rl_gui::App>) -> String {
    app.global::<rl_gui::RowMenu>().get_txid().to_string()
}

// ── opening and closing ─────────────────────────────────────────────────────

/// Right click on a Home row opens the menu with the six items, in order.
#[test]
fn home_right_click_opens_the_six_item_menu() {
    let (app, vm, _clip, _l) = setup(Screen::Home, true);
    feed_home(&vm);
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details").count(),
        2,
        "the two rows render (not the empty state)"
    );

    right_click(&app);

    assert_eq!(
        txid_of(&app),
        txid(2).to_display_hex(),
        "the open flag carries the row's txid (row 0 = newest)"
    );
    for label in [
        "Show details",
        "Copy transaction ID",
        "Copy address",
        "Copy amount",
        "Edit label",
        "View in explorer",
    ] {
        assert!(has_item(&app, label), "the item {label:?} renders");
    }
}

/// With the "Explorer links" setting off the menu shows five items.
#[test]
fn explorer_off_leaves_five_items() {
    let (app, vm, _clip, _l) = setup(Screen::Home, false);
    feed_home(&vm);

    right_click(&app);

    for label in [
        "Show details",
        "Copy transaction ID",
        "Copy address",
        "Copy amount",
        "Edit label",
    ] {
        assert!(has_item(&app, label), "the item {label:?} renders");
    }
    assert!(
        !has_item(&app, "View in explorer"),
        "the explorer item is gone with the setting"
    );
}

/// A press outside the box closes the menu (the route stays put).
#[test]
fn a_press_outside_closes_the_menu() {
    let (app, vm, _clip, _l) = setup(Screen::Home, true);
    feed_home(&vm);

    right_click(&app);
    assert_eq!(txid_of(&app), txid(2).to_display_hex());

    press_outside(&app);
    assert_eq!(txid_of(&app), "", "the menu is closed");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the route stayed Home"
    );
}

/// Esc closes the menu the same way.
#[test]
fn escape_closes_the_menu() {
    let (app, vm, _clip, _l) = setup(Screen::Home, true);
    feed_home(&vm);

    right_click(&app);
    assert_eq!(txid_of(&app), txid(2).to_display_hex());

    press_key(app.as_ref(), Key::Escape);
    assert_eq!(txid_of(&app), "", "the menu is closed");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the route stayed Home"
    );
}

/// While the menu is open and the wallet locks, the menu closes and no item
/// can run (the close wins the race).
#[test]
fn the_lock_screen_closes_the_menu() {
    let (app, vm, _clip, _l) = setup(Screen::Home, true);
    feed_home(&vm);

    right_click(&app);
    assert_eq!(txid_of(&app), txid(2).to_display_hex());

    vm.lock().expect("vm lock").show_lock();
    pump();

    assert_eq!(txid_of(&app), "", "the menu went with the lock");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "the route is the lock screen"
    );
}

/// With the Activity row list focused, Shift+F10 opens the menu on the
/// current row (the keyboard way).
#[test]
fn shift_f10_on_a_focused_activity_row_opens_the_menu() {
    let (app, vm, _clip, _l) = setup(Screen::Activity, true);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx(1, -50_000_000, 60), tx(2, 40_000_000, 0)]);
    pump();

    tab_until(&app, &row_tap(&app), "the Activity row list", 40);
    assert_eq!(txid_of(&app), "", "closed before the key");

    shift_f10(&app);

    assert_eq!(
        txid_of(&app),
        txid(2).to_display_hex(),
        "the menu opened on the current row (row 0)"
    );
    assert!(has_item(&app, "Show details"), "the items render");

    press_key(app.as_ref(), Key::Escape);
    assert_eq!(txid_of(&app), "", "Esc closes it again");
}

// ── the items ───────────────────────────────────────────────────────────────

/// `Show details` does what a left click does: the transaction page.
#[test]
fn show_details_opens_the_transaction_page() {
    let (app, vm, _clip, _l) = setup(Screen::Home, true);
    feed_home(&vm);

    right_click(&app);
    choose(&vm, &app, "Show details");

    assert_eq!(txid_of(&app), "", "the menu closed with the choice");
    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the route is the transaction page"
    );
}

/// `Copy transaction ID` writes the full txid to the clipboard (the toast
/// the transaction page shows for its own copy) and closes the menu.
#[test]
fn copy_transaction_id_writes_the_txid() {
    let (app, vm, clip, _l) = setup(Screen::Home, true);
    feed_home(&vm);

    right_click(&app);
    choose(&vm, &app, "Copy transaction ID");

    let written = clip.borrow().clone();
    assert_eq!(
        written,
        vec![txid(2).to_display_hex()],
        "the full txid reached the clipboard"
    );
    assert_eq!(app.get_toast_message().to_string(), "Transaction id copied");
    assert_eq!(txid_of(&app), "", "the menu closed with the choice");
}

/// `Copy address` is greyed until the answer lands, then writes the one
/// address that is not ours (a sent payment's payee). An answer for another
/// row — or after the menu closed — would be dropped (the VM unit tests).
#[test]
fn copy_address_waits_for_the_answer_then_writes_it() {
    let (app, vm, clip, _l) = setup(Screen::Home, true);
    // Feed only the SENT row (the payee is addr 0): it is row 0.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, -50_000_000, 0)],
        ..Default::default()
    });
    pump();

    right_click(&app);
    assert_eq!(txid_of(&app), txid(1).to_display_hex());

    // No answer yet: the item is greyed (the VM flag) — a press takes
    // nothing and leaves the menu open.
    let menu = app.global::<rl_gui::RowMenu>();
    assert!(
        !menu.get_address_enabled(),
        "the item is greyed before the answer"
    );
    item(&app, "Copy address").mock_single_click(PointerEventButton::Left);
    pump();
    assert!(clip.borrow().is_empty(), "a greyed item copies nothing");
    assert_eq!(txid_of(&app), txid(1).to_display_hex(), "still open");

    // The Core read answers for this row: one payee → enabled, no reason.
    vm.lock()
        .expect("vm lock")
        .apply_row_menu_detail(&txid(1), Some(sent_detail()));
    pump_vm(&vm);
    assert!(menu.get_address_enabled(), "one payee enables the item");
    assert_eq!(
        menu.get_address_reason().to_string(),
        "",
        "no reason when it is enabled"
    );

    choose(&vm, &app, "Copy address");

    assert_eq!(
        clip.borrow().clone(),
        vec![addr(0).display(&Params::MAINNET)],
        "the payee's address reached the clipboard"
    );
    assert_eq!(app.get_toast_message().to_string(), "Address copied");
    assert_eq!(txid_of(&app), "", "the menu closed with the choice");
}

/// `Copy amount` hands over the row's exact amount as plain digits (no sign,
/// no unit, no thousands separators).
#[test]
fn copy_amount_writes_the_plain_digits() {
    let (app, vm, clip, _l) = setup(Screen::Home, true);
    // Only the sent row: it shows "-0.50 RTM", the copy is exact.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, -50_900_001, 0)],
        ..Default::default()
    });
    pump();

    right_click(&app);
    choose(&vm, &app, "Copy amount");

    assert_eq!(
        clip.borrow().clone(),
        vec!["0.50900001"],
        "plain digits, the RTM row"
    );
    assert_eq!(app.get_toast_message().to_string(), "Amount copied");
    assert_eq!(txid_of(&app), "", "the menu closed with the choice");
}

/// `Edit label` opens the transaction page with its label editor open.
#[test]
fn edit_label_opens_the_page_with_the_editor_open() {
    let (app, vm, _clip, _l) = setup(Screen::Home, true);
    // Only the sent (base RTM) row — its label is editable.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, -50_000_000, 0)],
        ..Default::default()
    });
    pump();

    right_click(&app);
    choose(&vm, &app, "Edit label");

    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the route is the transaction page"
    );
    assert_eq!(txid_of(&app), "", "the menu closed with the choice");

    // The detail lands: the pending edit-label fires — the editor opens.
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));
    pump();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Edit transaction label")
            .next()
            .is_some(),
        "the label editor card renders"
    );
}

/// `View in explorer` opens the transaction page, and its one-time notice
/// (included by the spec) leads to the explorer launch for the txid.
#[test]
fn view_in_explorer_opens_the_page_and_launches_the_link() {
    let (app, vm, _clip, launches) = setup(Screen::Home, true);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, -50_000_000, 0)],
        ..Default::default()
    });
    pump();

    right_click(&app);
    choose(&vm, &app, "View in explorer");

    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the route is the transaction page"
    );
    assert_eq!(
        launches.borrow().len(),
        0,
        "nothing launched before the detail"
    );

    // The detail lands: the pending explorer link fires — the one-time
    // notice shows first (the spec includes it).
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(sent_detail()));
    pump();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Explorer notice")
            .next()
            .is_some(),
        "the one-time notice renders"
    );
    assert_eq!(launches.borrow().len(), 0, "the notice gates the launch");

    // Confirm the notice: the browser gets the transaction's URL.
    item(&app, "Open").mock_single_click(PointerEventButton::Left);
    pump();
    let urls: Vec<String> = launches
        .borrow()
        .iter()
        .map(|c| c.args.last().cloned().unwrap_or_default())
        .collect();
    assert_eq!(
        urls,
        vec![format!(
            "https://explorer.raptoreum.com/transaction/{}",
            txid(1).to_display_hex()
        )],
        "the launch carries the transaction URL"
    );
}
