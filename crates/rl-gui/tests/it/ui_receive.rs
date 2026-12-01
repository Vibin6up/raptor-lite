//! Receive screen UI tests (P5-B2-1, PLAN §7.2 decisions 1, 2 and 4): the
//! current unused address + its QR render, "New address" changes both, Copy
//! fires through the VM (a toast on the outcome), and the error path (a
//! failed fetch keeps the previous state; a copy without a handle toasts).
//!
//! Node-less: no `Core` (a `None` handle), so `receive_address` is never
//! issued — the tests seed the state through [`AppVm::apply_receive`] (exactly
//! what the command thread would deliver) and drive Copy through the VM. No
//! network, no wallet, no real clipboard.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{
    CoreConfig, CoreError, CreateWallet, ReceiveAddress, RestoreSource, RestoreWallet,
    SecretString, WalletInfo,
};
use rl_core::driver::LiveDriver;
use rl_core::{Address, Params};
use rl_gui::clipboard::{Clipboard, ClipboardError};
use rl_gui::config::GuiConfig;
use rl_gui::core_handle::CoreHandle;
use rl_gui::qr::qr_to_pixels;
use rl_gui::vm::receive::ReceiveData;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};

/// A node-captured mainnet vector address (test-vectors/addresses/mainnet.json
/// — base58 only, ADR-0004; the wallet emits no bech32): `0` = the P2PKH
/// entry, anything else = the P2SH entry (the new-address test needs two
/// distinct addresses — the shorter display string also drops the QR to a
/// smaller symbol version).
fn sample_address(which: u8) -> Address {
    let s = if which == 0 {
        "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh" // p2pkh
    } else {
        "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx" // p2sh
    };
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

/// The VM shape for one `receive_address` result: the address + its QR symbol
/// (encoded off the UI thread, as the command thread does), unlabelled.
fn data_for(which: u8) -> ReceiveData {
    let address = sample_address(which);
    let qr = qr_to_pixels(&address.display(&Params::MAINNET))
        .expect("the sample address encodes a QR symbol");
    ReceiveData {
        address,
        qr,
        label: None,
    }
}

/// A `receive_address` result carrying the address's own label (P6-BOOK-2:
/// the book's OWN half — what `issue_receive` looks up from
/// `Core::own_labels` in the same command pass).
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

/// The app rooted at Home with the VM wired (the same shape as ui_home /
/// ui_router, without a `Core`).
fn setup() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips in these tests
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    (app, vm)
}

/// Navigate to the receive screen (Home → Receive, like the shell's action).
fn enter_receive(app: &Rc<rl_gui::App>, vm: &Rc<Mutex<AppVm>>) {
    vm.lock().expect("vm lock").navigate(Screen::Receive);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Receive.discriminant(),
        "the route is the receive screen"
    );
}

#[test]
fn opening_receive_shows_the_placeholder_then_the_address_and_qr() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);

    // No address yet: the placeholder line renders, the QR is empty and the
    // hint is clear.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No address yet")
            .next()
            .is_some(),
        "the placeholder line renders before any address"
    );
    assert_eq!(receive().get_address_text().as_str(), "");
    assert!(
        receive().get_qr().to_rgba8().is_none(),
        "no QR until an address lands"
    );
    assert!(!receive().get_busy());
    assert_eq!(receive().get_hint().as_str(), "");

    // A `receive_address` result lands (decision 1): the display string and
    // its QR symbol (the buffer's own size — the symbol carries the quiet
    // zone).
    let data = data_for(0);
    let expected = sample_address(0).display(&Params::MAINNET);
    let qr_bytes = data.qr.as_slice().to_vec();

    vm.lock().expect("vm lock").apply_receive(Ok(data));

    assert_eq!(
        receive().get_address_text().as_str(),
        expected.as_str(),
        "the address renders in its display form"
    );
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(qr_bytes),
        "the QR symbol renders exactly the encoded pixels"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No address yet")
            .next()
            .is_none(),
        "the placeholder is gone once the address lands"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            &format!("Receiving address {expected}")
        )
        .next()
        .is_some(),
        "the address line is announced by the address itself (038)"
    );
}

#[test]
fn new_address_changes_the_address_and_the_qr() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    // First address: a 20-byte program.
    let first = data_for(0);
    let first_text = first.address.display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(first));
    assert_eq!(receive().get_address_text().as_str(), first_text.as_str());

    // "New address" (decision 1): the button stays disabled while the fetch
    // is in flight (the hint line says so), then the next address lands.
    vm.lock().expect("vm lock").new_address();
    assert!(receive().get_busy(), "the new-address request is in flight");
    assert_eq!(
        receive().get_hint().as_str(),
        "Requesting address…",
        "the hint line is visible while fetching"
    );

    // Second address: the P2SH vector — a shorter display string (33 vs
    // 34 chars), so the QR symbol lands in a different (smaller) version:
    // both halves change.
    let second = data_for(1);
    let second_text = second.address.display(&Params::MAINNET);
    let second_qr_bytes = second.qr.as_slice().to_vec();
    assert_ne!(second_text, first_text, "the two addresses differ");
    vm.lock().expect("vm lock").apply_receive(Ok(second));

    assert_eq!(
        receive().get_address_text().as_str(),
        second_text.as_str(),
        "the new address replaces the old one"
    );
    assert!(!receive().get_busy(), "the fetch settled");
    assert_eq!(receive().get_hint().as_str(), "");
    // The QR changed: the new payload's exact pixels replaced the old ones.
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(second_qr_bytes),
        "the QR re-renders for the new address"
    );
}

#[test]
fn copy_without_a_handle_toasts_a_typed_error() {
    let (app, vm) = setup();

    enter_receive(&app, &vm);
    // Seed an address first: Copy has something to copy.
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));

    // Copy with no `Core` handle: the clipboard write cannot run — the typed
    // error lands as a toast (decision 2 / pattern 25: nothing is written
    // without a working clipboard; the outcome is announced).
    vm.lock().expect("vm lock").copy_address();
    assert!(
        vm.lock().expect("vm lock").pump_results(),
        "the copy result is pending"
    );
    assert!(
        app.get_toast_visible(),
        "a toast appears for the failed copy"
    );
    assert_eq!(
        app.get_toast_message().as_str(),
        "Copy failed",
        "the toast announces the failure"
    );
}

#[test]
fn a_failed_fetch_keeps_the_previous_address_and_toasts() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    let data = data_for(0);
    let expected = sample_address(0).display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(data));
    assert_eq!(receive().get_address_text().as_str(), expected.as_str());

    // A later fetch fails (the frozen `receive_address` signature has no
    // error channel — a violated precondition is delivered as a typed
    // CoreError): the previous address and QR stay, and a toast explains.
    vm.lock()
        .expect("vm lock")
        .apply_receive(Err(rl_core::api::CoreError::Other(
            "the core is not started".into(),
        )));

    assert_eq!(
        receive().get_address_text().as_str(),
        expected.as_str(),
        "the previous address survives the failed fetch"
    );
    assert!(
        receive().get_qr().to_rgba8().is_some(),
        "the previous QR survives"
    );
    assert!(!receive().get_busy(), "the in-flight flag clears");
    assert!(
        app.get_toast_visible(),
        "a toast appears for the failed fetch"
    );
    assert_eq!(
        app.get_toast_message().as_str(),
        "Failed to get a receive address"
    );
}

/// P6-X17 round 2: when Core refuses the current address (or "New address")
/// because the wallet file changed, the toast is Core's own sentence and it
/// stays until dismissed, as on the address list. Any other failure keeps
/// the short "Failed to get a receive address" toast. The address and QR
/// from before stay either way. Red before: the short generic toast.
#[test]
fn a_changed_wallet_file_on_the_current_address_toasts_and_stays() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();
    enter_receive(&app, &vm);
    let expected = sample_address(0).display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    let wait = |secs: u32| {
        for _ in 0..secs * 5 {
            mock_elapsed_time(Duration::from_millis(200));
        }
    };

    // Another failure: the short toast, as before.
    vm.lock()
        .expect("vm lock")
        .apply_receive(Err(CoreError::Other("database is locked".into())));
    assert_eq!(
        app.get_toast_message().as_str(),
        "Failed to get a receive address"
    );
    assert_eq!(app.get_toast_ticks(), 20, "it goes after 4 s");
    wait(5);
    assert!(!app.get_toast_visible(), "the short toast went");

    vm.lock()
        .expect("vm lock")
        .apply_receive(Err(CoreError::WalletFileChanged));
    assert!(app.get_toast_visible(), "a toast");
    assert_eq!(
        app.get_toast_message().as_str(),
        CoreError::WalletFileChanged.to_string(),
        "Core's own sentence"
    );
    assert_eq!(app.get_toast_ticks(), i32::MAX, "sticky");
    assert_eq!(
        receive().get_address_text().as_str(),
        expected.as_str(),
        "the address stays"
    );
    assert!(receive().get_qr().to_rgba8().is_some(), "the QR stays");
    wait(6);
    assert!(app.get_toast_visible(), "it stays past 4 s");
}

#[test]
fn too_many_unused_explains_the_limit_in_the_error_line() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    let data = data_for(0);
    let expected = sample_address(0).display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(data));
    assert_eq!(
        receive().get_new_address_error().as_str(),
        "",
        "no brake line before a refusal"
    );

    // "New address" hits the 20-unused limit (P5-FX-018, the owner's D7): the
    // screen's error line explains the brake — NOT a toast — and the
    // previous address and QR stay.
    vm.lock().expect("vm lock").new_address();
    vm.lock()
        .expect("vm lock")
        .apply_receive(Err(rl_core::api::CoreError::TooManyUnused { count: 20 }));

    assert_eq!(
        receive().get_new_address_error().as_str(),
        "You already have 20 unused addresses: share one of those, or wait for a payment.",
        "the limit is explained in the screen's error line"
    );
    assert!(
        !app.get_toast_visible(),
        "no toast for the brake — the screen explains itself"
    );
    assert_eq!(
        receive().get_address_text().as_str(),
        expected.as_str(),
        "the previous address survives the refusal"
    );
    assert!(
        receive().get_qr().to_rgba8().is_some(),
        "the previous QR survives"
    );
    assert!(!receive().get_busy(), "the in-flight flag clears");

    // A retry supersedes the stale line…
    vm.lock().expect("vm lock").new_address();
    assert_eq!(
        receive().get_new_address_error().as_str(),
        "",
        "a fresh request clears the line"
    );
    // …and a landing address clears it too (and replaces the address).
    let second = data_for(1);
    let second_text = second.address.display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(second));
    assert_eq!(receive().get_new_address_error().as_str(), "");
    assert_eq!(
        receive().get_address_text().as_str(),
        second_text.as_str(),
        "the new address replaces the old one"
    );
}

#[test]
fn an_amount_request_switches_the_qr_to_the_uri_and_clearing_restores_the_address() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    let data = data_for(0);
    let address_text = data.address.display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(data));

    // Baseline: the QR encodes the bare address (the P5-B2-1 behaviour).
    let bare_qr = qr_to_pixels(&address_text).expect("the address encodes a QR symbol");
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(bare_qr.as_slice().to_vec()),
        "before any request the QR is the bare address"
    );

    // An amount request (P5-B2-1b decision 3): the QR payload becomes the
    // raptoreum: URI — built by src/vm/send::uri, validated by the VM.
    vm.lock()
        .expect("vm lock")
        .on_receive_amount_edited("5".to_string());
    let uri = rl_gui::vm::send::uri::build(&address_text, Some("5"), None).expect("the uri builds");
    let uri_qr = qr_to_pixels(&uri).expect("the uri encodes a QR symbol");
    assert_eq!(
        receive().get_amount_value().as_str(),
        "5",
        "the field mirrors the typed text"
    );
    assert_eq!(
        receive().get_amount_error().as_str(),
        "",
        "5 is a valid RTM decimal"
    );
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(uri_qr.as_slice().to_vec()),
        "the QR now encodes the URI"
    );

    // P5-B2-F1 F2: with an amount set, the line under the address says what
    // the QR holds (the copy stays on the address itself).
    assert_eq!(
        receive().get_hint().as_str(),
        "Requests 5 RTM",
        "the request line names the amount"
    );

    // The optional label joins the URI (P5-FX-009: the field reports every
    // edit — driven here THROUGH the screen's own field, the way the user's
    // typing reaches it; room for the whole screen first).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    ElementHandle::find_by_accessible_label(app.as_ref(), "Label")
        .next()
        .expect("the label field")
        .set_accessible_value("Acme");
    let uri_labeled = rl_gui::vm::send::uri::build(&address_text, Some("5"), Some("Acme"))
        .expect("the uri builds");
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(
            qr_to_pixels(&uri_labeled)
                .expect("the uri encodes")
                .as_slice()
                .to_vec()
        ),
        "the label joins the URI"
    );
    assert_eq!(
        receive().get_hint().as_str(),
        "Requests 5 RTM for Acme",
        "the label joins the request line too"
    );

    // Clearing the amount restores the bare-address QR (the label stays in
    // the field, but a URI needs an amount).
    vm.lock()
        .expect("vm lock")
        .on_receive_amount_edited(String::new());
    assert_eq!(
        receive().get_label_value().as_str(),
        "Acme",
        "the label field keeps its text"
    );
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(bare_qr.as_slice().to_vec()),
        "the QR is back on the bare address"
    );
    assert_eq!(
        receive().get_hint().as_str(),
        "",
        "no request stands: the line clears"
    );
}

#[test]
fn an_invalid_amount_keeps_the_bare_address_qr_with_an_error_line_and_no_toast() {
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    let data = data_for(0);
    let address_text = data.address.display(&Params::MAINNET);
    vm.lock().expect("vm lock").apply_receive(Ok(data));
    let bare_qr = qr_to_pixels(&address_text).expect("the address encodes a QR symbol");

    // A malformed amount (the send form's RTM rules, owned by the VM): the
    // error line shows, the QR NEVER switches to a URI, and a field error is
    // not a toast.
    vm.lock()
        .expect("vm lock")
        .on_receive_amount_edited("1.2.3".to_string());
    assert_eq!(
        receive().get_amount_error().as_str(),
        "Enter a number like 1.5",
        "the validation line comes from the VM (P6-V29a wording)"
    );
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(bare_qr.as_slice().to_vec()),
        "the QR stays on the bare address"
    );
    assert!(
        !app.get_toast_visible(),
        "a field-level error is not a toast"
    );

    // A zero amount is rejected too (the same rule the URI parser enforces).
    vm.lock()
        .expect("vm lock")
        .on_receive_amount_edited("0".to_string());
    assert_eq!(
        receive().get_amount_error().as_str(),
        "The amount must be more than zero",
        "zero is rejected"
    );
    assert_eq!(
        receive().get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(bare_qr.as_slice().to_vec()),
        "still the bare address"
    );
}

#[test]
fn a_labeled_receive_address_fills_the_label_field_and_unlabelled_clears() {
    // P6-BOOK-2 + P6-V11 (Fable 015): the shown address's saved own label
    // (Core::own_labels) is the Label field's text — the field IS the
    // address's label now (it saves); the old read-only "Label: …" line is
    // gone. An unlabelled next address clears the field.
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    assert_eq!(receive().get_label_value().as_str(), "");

    vm.lock()
        .expect("vm lock")
        .apply_receive(Ok(labeled_data_for(0, "Rent")));
    assert_eq!(
        receive().get_label_value().as_str(),
        "Rent",
        "the saved label fills the field"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "address label")
            .next()
            .is_none(),
        "no separate read-only label line"
    );

    vm.lock().expect("vm lock").apply_receive(Ok(data_for(1)));
    assert_eq!(
        receive().get_label_value().as_str(),
        "",
        "the field follows the shown address"
    );
}

// ── P6-V11 (Fable 015 / 038 / 062 item 9) ───────────────────────────────────

/// A fake clipboard (pattern 25) installed through `AppVm::set_test_clipboard`:
/// records every write, so a test presses the REAL copy control and reads
/// what reached the clipboard.
struct FakeClip(Rc<RefCell<Vec<String>>>);

impl Clipboard for FakeClip {
    fn copy_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.0.borrow_mut().push(text.to_owned());
        Ok(())
    }
}

fn install_fake_clipboard(vm: &Rc<Mutex<AppVm>>) -> Rc<RefCell<Vec<String>>> {
    let log = Rc::new(RefCell::new(Vec::new()));
    vm.lock()
        .expect("vm lock")
        .set_test_clipboard(Box::new(FakeClip(log.clone())));
    log
}

/// The app at an explicit logical size (node-less), wired, on Home.
fn setup_at(width: f32, height: f32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let (app, vm) = setup();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    for _ in 0..4 {
        mock_elapsed_time(Duration::from_millis(10));
    }
    (app, vm)
}

/// A mouse-wheel scroll over the page (a real user gesture — the Flickable
/// moves; the testing backend then yields the elements now on screen).
fn wheel(app: &Rc<rl_gui::App>, dy: f32) {
    let size = app.window().size().to_logical(app.window().scale_factor());
    app.window().dispatch_event(WindowEvent::PointerScrolled {
        position: slint::LogicalPosition::new(size.width / 2.0, size.height / 2.0),
        delta_x: 0.0,
        delta_y: dy,
    });
    mock_elapsed_time(Duration::from_millis(500));
}

fn click(app: &Rc<rl_gui::App>, label: &str) {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .unwrap_or_else(|| panic!("no button labelled {label:?} on screen"))
        .mock_single_click(PointerEventButton::Left);
}

fn pump_results(vm: &Rc<Mutex<AppVm>>) {
    let _ = vm.lock().expect("vm lock").pump_results();
}

/// One list row for the node-less seed (what `Core::receive_addresses`
/// returns).
fn list_row(which: u8, label: Option<&str>, used: bool, payments: u32) -> ReceiveAddress {
    ReceiveAddress {
        address: sample_address(which),
        index: u32::from(which),
        label: label.map(str::to_owned),
        used,
        payments,
        received_sats: u64::from(payments) * 100_000_000,
        last_used: None,
    }
}

/// 038: the main line is the PLAIN address (no grouping), the copy icon sits
/// on the same row, pressing it writes the raw address (a toast confirms),
/// and the old word button "Copy" is gone. Red on main: the line showed
/// "RM8D tKBN …" and there was no "Copy address" control.
#[test]
fn the_copy_icon_sits_beside_the_plain_address_and_copies_it() {
    let (app, vm) = setup_at(1024.0, 700.0);
    let log = install_fake_clipboard(&vm);
    enter_receive(&app, &vm);
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    let raw = sample_address(0).display(&Params::MAINNET);

    let line =
        ElementHandle::find_by_accessible_label(app.as_ref(), &format!("Receiving address {raw}"))
            .next()
            .expect("the address line is named by the address itself");
    assert_eq!(
        line.accessible_value()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        "",
        "a text, not an input"
    );
    let icon = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy address")
        .next()
        .expect("the copy icon renders");
    let (ly, lh) = (line.absolute_position().y, line.size().height);
    let (iy, ih) = (icon.absolute_position().y, icon.size().height);
    assert!(
        iy < ly + lh && ly < iy + ih,
        "the icon shares the address's row: line {ly}+{lh}, icon {iy}+{ih}"
    );
    assert!(
        icon.absolute_position().x > line.absolute_position().x,
        "the icon is to the right of the address"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Copy")
            .next()
            .is_none(),
        "no word button \"Copy\" remains"
    );
    assert_eq!(
        app.global::<rl_gui::Receive>().get_address_text().as_str(),
        raw,
        "the shown text is the raw address (no spaces)"
    );

    icon.mock_single_click(PointerEventButton::Left);
    pump_results(&vm);
    assert_eq!(*log.borrow(), vec![raw.clone()], "exactly the raw address");
    assert_eq!(app.get_toast_message().as_str(), "Address copied");
}

/// 038 layout: at the minimum window (480x360) the address and its icon fit
/// inside the window, unclipped.
#[test]
fn at_the_minimum_window_the_address_and_icon_fit() {
    let (app, vm) = setup_at(480.0, 360.0);
    enter_receive(&app, &vm);
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    mock_elapsed_time(Duration::from_millis(10));
    let raw = sample_address(0).display(&Params::MAINNET);
    let line =
        ElementHandle::find_by_accessible_label(app.as_ref(), &format!("Receiving address {raw}"))
            .next()
            .expect("the address line is on screen at 480x360");
    let icon = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy address")
        .next()
        .expect("the icon is on screen at 480x360");
    let lx = line.absolute_position().x;
    let ix = icon.absolute_position().x;
    assert!(lx >= 0.0, "the address starts inside the window: {lx}");
    assert!(
        ix + icon.size().width <= 480.0,
        "the icon ends inside the window: {ix}+{}",
        icon.size().width
    );
    assert!(
        lx + line.size().width <= ix,
        "the address is not overlapped by the icon"
    );
    let bottom = icon.absolute_position().y + icon.size().height;
    assert!(bottom <= 360.0, "the row is above the fold: {bottom}");
}

/// 062 item 9: with an amount set, "Copy payment link" copies exactly the
/// URI the QR holds ("Payment link copied"); the icon keeps copying the bare
/// address. Red on main: Copy copied the bare address only.
#[test]
fn copy_payment_link_copies_what_the_qr_holds() {
    let (app, vm) = setup_at(1024.0, 700.0);
    let log = install_fake_clipboard(&vm);
    enter_receive(&app, &vm);
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    let raw = sample_address(0).display(&Params::MAINNET);
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Copy payment link")
            .next()
            .is_none(),
        "no request: no link button"
    );

    ElementHandle::find_by_accessible_label(app.as_ref(), "Amount (RTM)")
        .find(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
        .expect("the amount field")
        .set_accessible_value("2.5");
    mock_elapsed_time(Duration::from_millis(10));
    let uri = rl_gui::vm::send::uri::build(&raw, Some("2.5"), None).expect("uri builds");
    click(&app, "Copy payment link");
    pump_results(&vm);
    assert_eq!(*log.borrow(), vec![uri.clone()], "the link is the QR's URI");
    assert_eq!(app.get_toast_message().as_str(), "Payment link copied");
    assert_eq!(
        app.global::<rl_gui::Receive>()
            .get_qr()
            .to_rgba8()
            .map(|b| b.as_slice().to_vec()),
        Some(qr_to_pixels(&uri).expect("encodes").as_slice().to_vec()),
        "and the QR holds the same URI"
    );

    click(&app, "Copy address");
    pump_results(&vm);
    assert_eq!(
        log.borrow().last(),
        Some(&raw),
        "the icon: the bare address"
    );
}

/// Fable 015 (node-less half): "Your addresses" renders the rows (label or
/// "No label", status chip, the full address for a screen reader); a row's
/// copy icon copies ITS address; a click on a row swaps part 1's address and
/// QR. Red on main: there was no list.
#[test]
fn the_address_list_renders_copies_and_a_row_click_swaps_the_qr() {
    let (app, vm) = setup_at(1024.0, 700.0);
    let log = install_fake_clipboard(&vm);
    enter_receive(&app, &vm);
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    vm.lock().expect("vm lock").apply_receive_list(
        Ok(vec![
            list_row(1, None, false, 0),
            list_row(0, Some("Rent"), true, 3),
        ]),
        100,
        false,
    );
    let first = sample_address(0).display(&Params::MAINNET);
    let second = sample_address(1).display(&Params::MAINNET);
    wheel(&app, -2000.0); // down to the list

    for label in [
        "Your addresses",
        "No label",
        "Rent",
        "Unused",
        "Used · 3 payments",
        "Received 3.00 RTM",
        first.as_str(),
        second.as_str(),
    ] {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .is_some(),
            "{label:?} renders in the list"
        );
    }
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Using a new address for each payment keeps your payments harder to link."
        )
        .next()
        .is_some(),
        "the privacy line"
    );

    click(&app, &format!("Copy {second}"));
    pump_results(&vm);
    assert_eq!(*log.borrow(), vec![second.clone()], "the row's own address");

    let qr_before = app.global::<rl_gui::Receive>().get_qr().to_rgba8();
    click(&app, &format!("Show {second}"));
    mock_elapsed_time(Duration::from_millis(10));
    let r = app.global::<rl_gui::Receive>();
    assert_eq!(
        r.get_address_text().as_str(),
        second,
        "part 1 shows the row"
    );
    assert_eq!(
        r.get_qr().to_rgba8().map(|b| b.as_slice().to_vec()),
        Some(qr_to_pixels(&second).expect("encodes").as_slice().to_vec()),
        "the QR swapped to the row's address"
    );
    assert_ne!(
        qr_before.map(|b| b.as_slice().to_vec()),
        r.get_qr().to_rgba8().map(|b| b.as_slice().to_vec())
    );
    assert_eq!(r.get_label_value().as_str(), "", "the row's (empty) label");
}

/// P6-X17: when Core refuses the address list because the wallet file
/// changed (P6-X05), the toast is Core's own sentence and it stays until
/// dismissed, like the lock screen's line for the same refusal. Any other
/// failure keeps the short toast that goes after 4 s. The rows from before
/// stay either way. Red before the card: "Failed to load your addresses",
/// gone after 4 s.
#[test]
fn a_changed_wallet_file_on_the_address_list_toasts_and_stays() {
    let (app, vm) = setup_at(1024.0, 700.0);
    enter_receive(&app, &vm);
    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    vm.lock().expect("vm lock").apply_receive_list(
        Ok(vec![
            list_row(1, None, false, 0),
            list_row(0, Some("Rent"), true, 3),
        ]),
        100,
        false,
    );
    let shown = || -> Vec<String> {
        rows(&app)
            .iter()
            .map(|r| r.address_full.to_string())
            .collect()
    };
    let before = shown();
    assert_eq!(before.len(), 2);

    // Another failure: today's short toast.
    vm.lock().expect("vm lock").apply_receive_list(
        Err(CoreError::Other("database is locked".into())),
        100,
        false,
    );
    assert_eq!(
        app.get_toast_message().as_str(),
        "Failed to load your addresses"
    );
    assert_eq!(app.get_toast_ticks(), 20, "it goes after 4 s");
    assert_eq!(shown(), before, "the rows stay");
    let wait = |secs: u32| {
        for _ in 0..secs * 5 {
            mock_elapsed_time(Duration::from_millis(200));
        }
    };
    wait(5);
    assert!(!app.get_toast_visible(), "the short toast went");

    vm.lock()
        .expect("vm lock")
        .apply_receive_list(Err(CoreError::WalletFileChanged), 100, false);
    assert!(app.get_toast_visible(), "a toast");
    assert_eq!(
        app.get_toast_message().as_str(),
        CoreError::WalletFileChanged.to_string(),
        "Core's own sentence"
    );
    assert_eq!(app.get_toast_ticks(), i32::MAX, "sticky");
    assert_eq!(shown(), before, "the rows stay");
    wait(6);
    assert!(app.get_toast_visible(), "it stays past 4 s");
}

/// Stops the shared Core slot even when the test fails, so the next test in
/// the binary does not meet "core is already started".
struct StopOnDrop(Option<CoreHandle>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.stop();
        }
    }
}

/// One real node-less Core on a fresh regtest dir with a created wallet
/// (the ui_security shape; the connect target is a closed port).
fn real_core(tag: &str) -> (CoreHandle, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-receive-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    let (core, driver) = LiveDriver::start(cfg, Some(vec![("127.0.0.1".to_string(), 1)]))
        .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let (ctx, crx) = std::sync::mpsc::channel::<Result<WalletInfo, CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "receive-test".into(),
                password: SecretString::new("Kp4!zW9#mQ2x".to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = ctx.send(res.and_then(|r| r));
        },
    );
    crx.recv_timeout(Duration::from_secs(60))
        .expect("create_wallet returns")
        .expect("the wallet is created");
    (handle, dir)
}

fn pump_until(vm: &Rc<Mutex<AppVm>>, what: &str, pred: impl Fn(&AppVm) -> bool) {
    let start = Instant::now();
    loop {
        {
            let mut v = vm.lock().expect("vm lock");
            let _ = v.pump_results();
            if pred(&v) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "pump_until: {what} not reached within 60 s"
        );
    }
    mock_elapsed_time(Duration::from_millis(10));
}

fn rows(app: &Rc<rl_gui::App>) -> Vec<rl_gui::ReceiveRow> {
    app.global::<rl_gui::Receive>().get_rows().iter().collect()
}

/// Fable 015 with a REAL Core (offline regtest wallet), through the real
/// controls: the list fills on entry; "New address" adds a row at the top
/// (five rows); a row's edit icon shows that address and typing a label +
/// Enter saves it through `Core::set_label` (the row updates, "Label saved");
/// a label typed for the current address survives leaving the screen and
/// coming back; the 20-unused refusal still shows. Red on main: no list, and
/// the label field saved nothing.
#[test]
fn receive_list_labels_and_new_address_with_a_real_core() {
    let (handle, dir) = real_core("list");
    let guard = StopOnDrop(Some(handle.clone()));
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
        Some(handle),
        Duration::from_secs(3600),
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        let mut cfg = GuiConfig::defaults(dir.clone());
        cfg.network = Chain::Regtest;
        v.apply_gui_config(cfg);
    }
    vm::wire(&app, &vm);
    let r = || app.global::<rl_gui::Receive>();

    // Entry: the current address lands, then the list (one row).
    vm.lock().expect("vm lock").navigate(Screen::Receive);
    pump_until(&vm, "the first list", |_| r().get_rows().row_count() == 1);
    let first = r().get_address_text().to_string();
    assert_eq!(rows(&app)[0].address_full.as_str(), first);
    assert!(rows(&app)[0].current, "the shown address is marked");
    assert_eq!(rows(&app)[0].status.as_str(), "Unused");

    // "New address" ×4 through the button: each lands at the top.
    for n in 2..=5 {
        click(&app, "New address");
        pump_until(&vm, "a new row", |_| r().get_rows().row_count() == n);
        assert_eq!(
            rows(&app)[0].address_full.as_str(),
            r().get_address_text().as_str(),
            "the new address is the top row and the shown one"
        );
    }
    assert_eq!(rows(&app)[4].address_full.as_str(), first, "oldest last");

    // Typing a label for the CURRENT address, leaving and coming back.
    let current = r().get_address_text().to_string();
    ElementHandle::find_by_accessible_label(app.as_ref(), "Label")
        .find(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
        .expect("the label field")
        .set_accessible_value("Rent from Bob");
    mock_elapsed_time(Duration::from_millis(10));
    vm.lock().expect("vm lock").navigate(Screen::Settings);
    pump_until(&vm, "the label write", |v| {
        v.receive().address_label() == "Rent from Bob"
    });
    vm.lock().expect("vm lock").escape();
    pump_until(&vm, "back on Receive", |v| {
        v.route() == Screen::Receive && !v.receive().in_flight()
    });
    pump_until(&vm, "the list reload", |_| {
        rows(&app)
            .iter()
            .any(|row| row.title.as_str() == "Rent from Bob")
    });
    assert_eq!(r().get_address_text().as_str(), current);
    assert_eq!(
        r().get_label_value().as_str(),
        "Rent from Bob",
        "the label survived leaving the screen"
    );

    // A row's edit icon: that address shows; a label + Enter saves it.
    let oldest = rows(&app)[4].address_full.to_string();
    wheel(&app, -3000.0);
    click(&app, &format!("Edit label of {oldest}"));
    mock_elapsed_time(Duration::from_millis(10));
    assert_eq!(r().get_address_text().as_str(), oldest, "the row shows");
    ElementHandle::find_by_accessible_label(app.as_ref(), "Label")
        .find(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
        .expect("the label field is back in view")
        .set_accessible_value("Savings");
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Return.into(),
    });
    pump_until(&vm, "the edit-label write", |_| {
        rows(&app)
            .iter()
            .any(|row| row.address_full.as_str() == oldest && row.title.as_str() == "Savings")
    });
    assert_eq!(r().get_label_note().as_str(), "Label saved");

    // The 20-unused brake still refuses (5 allocated so far).
    for _ in 0..15 {
        vm.lock().expect("vm lock").new_address();
        pump_until(&vm, "an allocation", |v| !v.receive().in_flight());
    }
    assert_eq!(r().get_new_address_error().as_str(), "");
    vm.lock().expect("vm lock").new_address();
    pump_until(&vm, "the refusal", |v| !v.receive().in_flight());
    assert_eq!(
        r().get_new_address_error().as_str(),
        "You already have 20 unused addresses: share one of those, or wait for a payment."
    );
    drop(vm);
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-X74: "New address" in a wallet made by importing a key ─────────────

// Published regtest test vectors (test-vectors/keys/regtest_derivation.json,
// the ones ui_onboarding_import uses) — the only key material here.
const X74_MNEMONIC: &str = "letter advice cage absurd amount doctor acoustic avoid letter advice \
                            cage absurd amount doctor acoustic avoid letter advice cage absurd \
                            amount doctor acoustic bless";
const X74_HD_SEED: &str = "848bbe19cad445e46f35fd3d1a89463583ac2b60b5eb4cfcf955731775a5d9e17a81a71613fed83f1ae27b408478fdec2bbc75b5161d1937aa7cdf4ad686ef5f";
const X74_XPRV: &str = "tprv8ZgxMBicQKsPeXXuG5CcUJUZVh5Job2CUhj4N2ymjPfJtMEQcC1nLmWuSnz1f6NGosH9wMa2o7Uocw1Wdmhnv4VQdW5N2u7zqbJvkWjJYmP";
const X74_XPUB: &str = "tpubD6NzVbkrYhZ4XzZh9isCsi8g4ibExvD741KqeZ259fThiqVBEaqNXG8mctMKZ2iGSDi8c5KamcAogBkbKi9JQxLjjjbFrBJDXfVuzYhQDiu";
const X74_WIF: &str = "cR3XHCh9BeyBZdqNKr6E8MGxfCMNxsWt77nQ7G2caCx8BEbcjZvo";
const X74_WIF_ADDR: &str = "yLMQFeatLD6TbHJW7v7yvsHigPwMLvx6Gc";

/// The warning's title and its key sentence, as the screen shows them.
const X74_WARN_TITLE: &str = "Before you make a new address";
const X74_WARN_LOSS: &str = "If you lose this wallet file and have no backup of it, any coins sent to a new address are lost.";
/// The no-new-addresses explanation's title and its safe path.
const X74_NONE_TITLE: &str = "This wallet can't make new addresses";
const X74_NONE_PATH: &str = "To use a new address for each payment, create a new wallet with recovery words and send your coins to it.";

/// A dumpwallet file with an HD section and one imported key line (the
/// shape Core writes: header, HD section, counters, a key line, end).
fn x74_dump_text() -> String {
    format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T16:15:19Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\
         \n\
         # mnemonic: {X74_MNEMONIC}\n\
         # mnemonic passphrase: \n\
         \n\
         # HD seed: {X74_HD_SEED}\n\
         \n\
         # extended private masterkey: {X74_XPRV}\n\
         # extended public masterkey: {X74_XPUB}\n\
         \n\
         # external chain counter: 0\n\
         # internal chain counter: 0\n\
         \n\
         {X74_WIF} 2026-10-29T03:05:27Z label=OldKey # addr={X74_WIF_ADDR}\n\
         \n\
         # End of dump\n"
    )
}

/// One real node-less Core on a fresh regtest dir whose wallet was IMPORTED
/// (`source` gets the dir, for a dump file), unlocked as a restore leaves it.
fn restored_core(
    tag: &str,
    source: impl FnOnce(&std::path::Path) -> RestoreSource,
) -> (CoreHandle, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-receive-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let source = source(&dir);
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    let (core, driver) = LiveDriver::start(cfg, Some(vec![("127.0.0.1".to_string(), 1)]))
        .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let (ctx, crx) = std::sync::mpsc::channel::<Result<WalletInfo, CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.restore_wallet(RestoreWallet {
                name: "imported".into(),
                password: SecretString::new("Kp4!zW9#mQ2x".to_owned()),
                source,
                birthday: None,
            }))
        },
        move |res| {
            let _ = ctx.send(res.and_then(|r| r));
        },
    );
    crx.recv_timeout(Duration::from_secs(60))
        .expect("restore_wallet returns")
        .expect("the wallet is imported");
    (handle, dir)
}

/// The app on Home, tall enough that the whole Receive page (with its
/// panel) is on screen, wired to `handle`.
fn x74_app(handle: CoreHandle, dir: &std::path::Path) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1600.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle),
        Duration::from_secs(3600),
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        let mut cfg = GuiConfig::defaults(dir.to_path_buf());
        cfg.network = Chain::Regtest;
        v.apply_gui_config(cfg);
        // As `main` does: addresses display in the wallet chain's form.
        v.set_gui_settings(Chain::Regtest, true);
    }
    vm::wire(&app, &vm);
    (app, vm)
}

/// Whether a text with exactly this accessible name is on screen.
fn has_text(app: &Rc<rl_gui::App>, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .any(|e| e.accessible_role() == Some(AccessibleRole::Text))
}

/// Whether a button with exactly this accessible name is on screen.
fn has_button(app: &Rc<rl_gui::App>, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .any(|e| e.accessible_role() == Some(AccessibleRole::Button))
}

/// The owner's rc3f: the box's button ran over its lower border.
fn button_inside_card(app: &rl_gui::App, button: &'static str, card: &'static str) {
    let at = |id: &str| {
        let e = ElementHandle::find_by_element_id(app, id)
            .next()
            .unwrap_or_else(|| panic!("no element {id}"));
        (e.absolute_position().y, e.size().height)
    };
    let (by, bh) = at(button);
    let (cy, ch) = at(card);
    assert!(
        by >= cy && by + bh + 12.0 <= cy + ch,
        "{button} ({by} + {bh}) inside {card} ({cy} + {ch})"
    );
}

/// P6-X74 (the owner, 11-27, rc.1 notes): a wallet imported from a dumpwallet
/// file with an HD section holds an imported key AND its own key chain.
/// Through the real controls: the first "New address" shows the warning and
/// makes no address; Cancel closes it; the next press warns again, and its
/// backup button opens Tools; back on Receive, "I understand, make a new
/// address" derives one; every later press makes one at once (the warning
/// shows once per wallet). Red on main: the first press derived at once,
/// with no warning.
#[test]
fn new_address_in_an_imported_wallet_warns_once_then_derives() {
    let (handle, dir) = restored_core("x74-dump", |d| {
        let p = d.join("dumpwallet.txt");
        std::fs::write(&p, x74_dump_text()).expect("the dump file writes");
        RestoreSource::DumpFile(p)
    });
    let guard = StopOnDrop(Some(handle.clone()));
    let (app, vm) = x74_app(handle, &dir);
    let r = || app.global::<rl_gui::Receive>();

    vm.lock().expect("vm lock").navigate(Screen::Receive);
    pump_until(&vm, "the first list", |_| r().get_rows().row_count() == 1);
    let first = r().get_address_text().to_string();
    assert!(!has_text(&app, X74_WARN_TITLE), "no warning before a press");

    // First press: the warning, and no new address.
    click(&app, "New address");
    pump_until(&vm, "the first press lands", |v| !v.receive().in_flight());
    assert!(has_text(&app, X74_WARN_TITLE), "the warning shows");
    assert!(has_text(&app, X74_WARN_LOSS), "it says what is lost");
    assert!(has_button(&app, "Show words"), "the words are offered");
    assert!(
        has_button(&app, "Back up the wallet file"),
        "the backup is offered"
    );
    assert_eq!(r().get_address_text().as_str(), first, "no new address yet");
    assert_eq!(r().get_rows().row_count(), 1, "no new row yet");

    // Cancel: closed, still no new address.
    click(&app, "Cancel");
    mock_elapsed_time(Duration::from_millis(10));
    assert!(!has_text(&app, X74_WARN_TITLE), "Cancel closes the warning");
    pump_results(&vm);
    assert_eq!(r().get_rows().row_count(), 1, "Cancel made no address");

    // Not acknowledged: the next press warns again; its backup button
    // opens Tools (the backup section is the page's first).
    click(&app, "New address");
    pump_until(&vm, "the second press lands", |v| !v.receive().in_flight());
    assert!(has_text(&app, X74_WARN_TITLE), "the warning shows again");
    click(&app, "Back up the wallet file");
    mock_elapsed_time(Duration::from_millis(10));
    assert_eq!(
        app.get_route_mirror(),
        Screen::Tools.discriminant(),
        "Tools opens"
    );

    // Back on Receive: the warning is closed until the next press.
    vm.lock().expect("vm lock").navigate(Screen::Receive);
    pump_until(&vm, "back on Receive", |_| {
        r().get_rows().row_count() == 1 && r().get_address_text().as_str() == first
    });
    assert!(!has_text(&app, X74_WARN_TITLE), "closed on return");
    click(&app, "New address");
    pump_until(&vm, "the third press lands", |v| !v.receive().in_flight());
    assert!(has_text(&app, X74_WARN_TITLE), "still not acknowledged");
    click(&app, "I understand, make a new address");
    pump_until(&vm, "the new address", |_| r().get_rows().row_count() == 2);
    assert_ne!(
        r().get_address_text().as_str(),
        first,
        "a new address shows"
    );
    assert_eq!(
        rows(&app)[0].address_full.as_str(),
        r().get_address_text().as_str(),
        "the new address tops the list"
    );
    assert!(!has_text(&app, X74_WARN_TITLE), "the warning is gone");

    // Acknowledged: the next press makes an address at once.
    click(&app, "New address");
    pump_until(&vm, "another new address", |_| {
        r().get_rows().row_count() == 3
    });
    assert!(
        !has_text(&app, X74_WARN_TITLE),
        "no warning the second time"
    );
    drop(vm);
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X74: a wallet made from one imported private key (WIF) has no key
/// chain of its own, so it cannot make new addresses. "New address" says so
/// and names the safe path, every time it is pressed. Red on main: the press
/// silently showed the same imported address again.
#[test]
fn new_address_in_a_wif_wallet_explains_there_are_none() {
    let (handle, dir) = restored_core("x74-wif", |_| RestoreSource::Wif(X74_WIF.to_owned()));
    let guard = StopOnDrop(Some(handle.clone()));
    let (app, vm) = x74_app(handle, &dir);
    let r = || app.global::<rl_gui::Receive>();

    vm.lock().expect("vm lock").navigate(Screen::Receive);
    pump_until(&vm, "the imported address", |_| {
        !r().get_address_text().is_empty() || app.get_toast_visible()
    });
    assert_eq!(
        r().get_address_text().as_str(),
        X74_WIF_ADDR,
        "the imported key's address shows (toast: {:?})",
        app.get_toast_message()
    );
    assert!(!has_text(&app, X74_NONE_TITLE), "nothing before a press");

    for press in 1..=2 {
        click(&app, "New address");
        pump_until(&vm, "the press lands", |v| !v.receive().in_flight());
        assert!(has_text(&app, X74_NONE_TITLE), "press {press}: it explains");
        assert!(
            has_text(&app, X74_NONE_PATH),
            "press {press}: the safe path"
        );
        assert!(
            !has_text(&app, X74_WARN_TITLE),
            "not the imported-key warning"
        );
        button_inside_card(&app, "ReceiveScreen::none-ok-b", "ReceiveScreen::none-card");
        assert_eq!(
            r().get_address_text().as_str(),
            X74_WIF_ADDR,
            "the imported address stays"
        );
        click(&app, "OK");
        mock_elapsed_time(Duration::from_millis(10));
        assert!(!has_text(&app, X74_NONE_TITLE), "OK closes it");
    }
    drop(vm);
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}
