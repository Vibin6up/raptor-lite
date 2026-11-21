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

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_core::{Address, Params};
use rl_gui::qr::qr_to_pixels;
use rl_gui::vm::receive::ReceiveData;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;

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
    assert_eq!(
        receive().get_address_display().as_str(),
        "",
        "the grouped display form is empty with the address (P6-UI2a)"
    );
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
    // P6-UI2a: the main line's form is GROUPED in fours (a view-model string,
    // display only) — Copy and the QR keep the RAW `address-text` above.
    assert_eq!(
        receive().get_address_display().as_str(),
        "RM8D tKBN KwKw deEP j1EJ ygtd Wrbc Qg5U Fh",
        "the shown address is grouped in fours (34-char p2pkh vector)"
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
        ElementHandle::find_by_accessible_label(app.as_ref(), "address")
            .next()
            .is_some(),
        "the address line is announced"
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
fn copy_is_the_primary_button_and_new_address_the_secondary() {
    // Fable 031 (B2): Copy is THE action on Receive — the primary (accent)
    // button; "New address" is the quiet secondary one (surface + border).
    // The fill contrast itself is the component contract pinned in
    // tests/ui_components.rs (primary = accent fill, secondary = surface +
    // outline) and shot-verified; headless we assert both actions render as
    // buttons with their labels, enabled together with the address.
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    // Room for the whole screen first (the Flickable culls below the fold —
    // the actions sit under the two fields; the 1024×900 room pattern from
    // the amount-label test above).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    // No address yet: Copy is disabled, New address is the only live action.
    let copy = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy")
        .next()
        .expect("the Copy button renders");
    assert_eq!(copy.accessible_role(), Some(AccessibleRole::Button));
    assert_eq!(
        copy.accessible_enabled(),
        Some(false),
        "Copy waits for an address"
    );
    let new_address = ElementHandle::find_by_accessible_label(app.as_ref(), "New address")
        .next()
        .expect("the New address button renders");
    assert_eq!(new_address.accessible_role(), Some(AccessibleRole::Button));
    assert_eq!(new_address.accessible_enabled(), Some(true));

    vm.lock().expect("vm lock").apply_receive(Ok(data_for(0)));
    slint::platform::update_timers_and_animations();
    assert!(
        !receive().get_address_text().as_str().is_empty(),
        "the address lands"
    );
    let copy = ElementHandle::find_by_accessible_label(app.as_ref(), "Copy")
        .next()
        .expect("the Copy button still renders");
    assert_eq!(
        copy.accessible_enabled(),
        Some(true),
        "Copy enables with the address — it is the primary action"
    );
    let new_address = ElementHandle::find_by_accessible_label(app.as_ref(), "New address")
        .next()
        .expect("the New address button still renders");
    assert_eq!(new_address.accessible_enabled(), Some(true));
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

    // "New address" hits the 20-unused limit (P5-FX-018, Michael's D7): the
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
        "'1.2.3' is not a plain decimal number",
        "the validation line comes from the VM"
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
fn a_labeled_receive_address_shows_its_saved_label_and_unlabelled_clears() {
    // P6-BOOK-2: own labels left the book list — the current address's own
    // label (the book's OWN half, Core::own_labels) shows under the address
    // on this screen; the book and the Send picker hold contacts only.
    let (app, vm) = setup();
    let receive = || app.global::<rl_gui::Receive>();

    enter_receive(&app, &vm);
    assert_eq!(receive().get_address_label().as_str(), "");

    // A result carrying the address's own label: the line renders under the
    // address (the VM owns the text: "Label: <name>").
    let data = labeled_data_for(0, "Rent");
    vm.lock().expect("vm lock").apply_receive(Ok(data));
    assert_eq!(
        receive().get_address_label().as_str(),
        "Label: Rent",
        "the saved label renders under the address"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "address label")
            .next()
            .is_some(),
        "the label line is announced"
    );

    // An unlabelled next address clears the line (the row collapses —
    // no empty band, the hint-row pattern).
    let second = data_for(1);
    vm.lock().expect("vm lock").apply_receive(Ok(second));
    assert_eq!(
        receive().get_address_label().as_str(),
        "",
        "the line clears with the unlabelled address"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "address label")
            .next()
            .is_none(),
        "the collapsed line is gone from the screen"
    );
}
