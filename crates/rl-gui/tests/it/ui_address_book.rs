//! Address book + tx label edit UI tests (P5-B2-2, PLAN §7.2 decisions 1 and
//! 2): add / edit / delete a contact through the VM (writes go through
//! `Core::set_label`; with no handle the typed failure toasts), a row's
//! Send records the picked recipient for the Send screen and navigates, and
//! a tx-detail label edit lands on the tx's address and shows in Activity
//! (a label write emits no event — the row updates in place).
//!
//! Node-less: no `Core` (a `None` handle), so `address_book` / `set_label`
//! are never issued — the tests seed through [`AppVm::apply_address_book`] /
//! [`AppVm::apply_tx_detail`] / [`AppVm::apply_activity_page`] (exactly what
//! the command thread delivers) and simulate a write landing through
//! [`AppVm::apply_book_write`] / [`AppVm::apply_tx_label`]. No network, no
//! wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{TxDetail, TxStatus, TxSummary};
use rl_core::{Address, Params, Txid};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;

/// The label of the row whose address displays as `display` (book order =
/// address display string, so rows are addressed by address, not index).
fn label_of(rows: slint::ModelRc<rl_gui::BookEntry>, display: &str) -> String {
    (0..rows.row_count())
        .filter_map(|i| rows.row_data(i))
        .find(|e| e.address.as_str() == display)
        .expect("the row is in the book")
        .label
        .to_string()
}

/// A node-captured mainnet vector address (test-vectors/addresses/mainnet.json
/// — base58 only, ADR-0004; the wallet emits no bech32): `0` = the P2PKH
/// entry (Alice's row), `1` = the P2SH entry (Bob's row), anything else = the
/// same mainnet vector the tx-detail tests use (the third distinct contact).
fn sample_address(which: u8) -> Address {
    let s = match which {
        0 => "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", // p2pkh
        1 => "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx", // p2sh
        _ => "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ", // the tx-detail vector
    };
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

/// `sample_address(which)` in its display form.
fn display(which: u8) -> String {
    sample_address(which).display(&Params::MAINNET)
}

/// One history row (the activity fixture shape — ui_activity.rs).
fn tx(id: u32, timestamp: i64, net: i64) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[(id & 0xff) as u8, ((id >> 8) & 0xff) as u8]),
        height: Some(1_000 + id),
        timestamp,
        status: TxStatus::Confirmed,
        net_sats: net,
        label: None,
        instant_locked: false,
        consolidation: false,
    }
}

/// A SENT detail: the first input is ours at `address` (the coin spent),
/// the payee output decodes (P5-FX-018: the label edit targets the PAYEE —
/// an undecodable output would leave nothing to label). Its txid matches
/// `tx(7, …)` exactly (both are `Txid::of(&[7, 0])` — `of` hashes the given
/// bytes, so the fixtures must use identical input).
fn detail_for(address: &Address) -> TxDetail {
    TxDetail {
        summary: TxSummary {
            txid: Txid::of(&[7u8, 0]),
            height: Some(1_007),
            timestamp: 1_700_000_000,
            status: TxStatus::Confirmed,
            net_sats: -10_000,
            label: None,
            instant_locked: false,
            consolidation: false,
        },
        inputs: vec![rl_core::api::ScriptView {
            script: vec![0x76, 0x41],
            address: Some(address.clone()),
            value_sats: Some(100_000_000),
            is_ours: true,
            asset: None,
        }],
        outputs: vec![rl_core::api::ScriptView {
            script: vec![0x76, 0x41],
            address: Some(sample_address(0)),
            value_sats: Some(99_990_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: Some(10_000),
        special_fee_sats: None,
    }
}

/// The app rooted at Home with the VM wired (the ui_receive shape, without
/// a `Core`).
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

/// Navigate to the address book (like the shell's action).
fn enter_book(vm: &Rc<Mutex<AppVm>>, app: &Rc<rl_gui::App>) {
    vm.lock().expect("vm lock").navigate(Screen::AddressBook);
    assert_eq!(
        app.get_route_mirror(),
        Screen::AddressBook.discriminant(),
        "the route is the address book"
    );
}

#[test]
fn opening_the_book_shows_the_rows_with_their_actions() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No saved addresses yet")
            .next()
            .is_some(),
        "the placeholder renders for an empty book"
    );

    // The `Core::address_book` result lands (book order — the VM keeps it):
    // two contacts.
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    assert_eq!(book().get_rows().row_count(), 2, "the rows render");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No saved addresses yet")
            .next()
            .is_none(),
        "the placeholder is gone once the rows land"
    );
    for label in ["Edit Alice", "Delete Alice", "Edit Bob", "Delete Bob"] {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .is_some(),
            "the row actions render for {label}"
        );
    }
}

#[test]
fn add_flow_through_the_form_saves_a_contact() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);

    // The "Add" button opens the form (through the wired callback).
    book().invoke_add_requested();
    assert!(book().get_form_open(), "the form opens");
    assert_eq!(book().get_form_heading().as_str(), "New contact");
    assert!(
        !book().get_form_address_fixed(),
        "add: the address is editable"
    );

    // Type the fields (through the wired edited callbacks — the VM mirrors
    // and validates live, the same check Send uses).
    book().invoke_name_edited("Carol".into());
    assert_eq!(book().get_form_name_error().as_str(), "");
    book().invoke_address_edited("not an address".into());
    assert_eq!(
        book().get_form_address_error().as_str(),
        "Not a valid address",
        "a bad address is flagged before Save"
    );
    let good = display(2);
    book().invoke_address_edited(good.into());
    assert_eq!(book().get_form_address_error().as_str(), "");

    // Save (through the wired callback): the write is in flight, then it
    // lands (simulated — no handle issues the real `set_label`).
    book().invoke_save_clicked();
    assert!(book().get_busy(), "the write is in flight");
    vm.lock().expect("vm lock").apply_book_write(Ok(()));
    assert!(!book().get_busy(), "the write settled");
    assert!(!book().get_form_open(), "the form closes on success");
    assert_eq!(book().get_rows().row_count(), 1, "the row was added");
    assert_eq!(
        label_of(book().get_rows(), &display(2)),
        "Carol",
        "the row carries the trimmed name"
    );
}

#[test]
fn edit_prefills_and_relabels_the_row_in_place() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // A row's Edit (through the wired callback): the form prefills and
    // fixes the address (only the name changes).
    book().invoke_edit_clicked(0);
    assert!(book().get_form_open());
    assert_eq!(book().get_form_heading().as_str(), "Edit contact");
    assert!(
        book().get_form_address_fixed(),
        "edit: the address field is disabled"
    );
    assert_eq!(book().get_form_name().as_str(), "Alice");

    book().invoke_name_edited("Alicia".into());
    book().invoke_save_clicked();
    assert!(book().get_busy());
    vm.lock().expect("vm lock").apply_book_write(Ok(()));

    assert!(!book().get_form_open());
    assert_eq!(book().get_rows().row_count(), 2, "no duplicate row");
    assert_eq!(
        label_of(book().get_rows(), &display(0)),
        "Alicia",
        "the row is relabelled in place"
    );
}

#[test]
fn delete_asks_and_a_failed_write_keeps_the_row() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // A row's Delete (through the wired callback): it asks first — the
    // confirmation card opens, no write in flight yet (P5-FX-025).
    book().invoke_delete_clicked(0);
    assert!(!book().get_busy(), "no write before the answer");
    assert!(book().get_confirm_open());
    assert_eq!(
        book().get_confirm_question().as_str(),
        "Delete Alice? The name will also disappear from history rows.",
        "the question names the contact"
    );
    assert_eq!(
        book().get_confirm_action().as_str(),
        "Delete",
        "the primary button carries the verb"
    );
    assert_eq!(
        book().get_rows().row_count(),
        2,
        "the row stays until the question is answered"
    );

    // Accept (through the wired callback): the write is in flight, then it
    // lands.
    book().invoke_confirm_accepted();
    assert!(book().get_busy());
    vm.lock().expect("vm lock").apply_book_write(Ok(()));
    assert_eq!(book().get_rows().row_count(), 1, "the row was removed");
    assert_eq!(book().get_rows().row_data(0).unwrap().label.as_str(), "Bob");

    // A failed delete (error path): ask → accept → the write fails; the row
    // stays and a toast explains.
    book().invoke_delete_clicked(0);
    assert!(book().get_confirm_open());
    book().invoke_confirm_accepted();
    assert!(book().get_busy());
    vm.lock()
        .expect("vm lock")
        .apply_book_write(Err(rl_core::api::CoreError::Other(
            "the core is not started".into(),
        )));
    assert_eq!(
        book().get_rows().row_count(),
        1,
        "the failed write changed nothing"
    );
    assert!(
        app.get_toast_visible(),
        "a toast announces the failed write"
    );
    assert_eq!(
        app.get_toast_message().as_str(),
        "Could not save the contact"
    );
}

#[test]
fn an_overwrite_of_a_saved_name_asks_and_replaces_on_accept() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // Add a contact whose ADDRESS is already saved (a different name): Save
    // asks instead of writing (P5-FX-025).
    book().invoke_add_requested();
    book().invoke_name_edited("Alice 2".into());
    book().invoke_address_edited(display(0).into());
    book().invoke_save_clicked();
    assert!(!book().get_busy(), "no write before the answer");
    assert!(book().get_confirm_open());
    assert_eq!(
        book().get_confirm_question().as_str(),
        "This address is already saved as Alice. Replace it?",
        "the question quotes the saved name"
    );
    assert_eq!(book().get_confirm_action().as_str(), "Replace");
    assert_eq!(
        label_of(book().get_rows(), &display(0)),
        "Alice",
        "the row is untouched until the question is answered"
    );

    // Decline: nothing is written, the form stays open for a retry.
    book().invoke_confirm_declined();
    assert!(!book().get_confirm_open());
    assert!(book().get_form_open(), "the form stays open");
    assert!(!book().get_busy());
    assert_eq!(label_of(book().get_rows(), &display(0)), "Alice");

    // Ask again and accept: the write lands and the row is relabelled.
    book().invoke_save_clicked();
    assert!(book().get_confirm_open());
    book().invoke_confirm_accepted();
    assert!(book().get_busy());
    vm.lock().expect("vm lock").apply_book_write(Ok(()));
    assert!(!book().get_form_open(), "the form closes on success");
    assert_eq!(
        book().get_rows().row_count(),
        2,
        "the upsert does not duplicate"
    );
    assert_eq!(
        label_of(book().get_rows(), &display(0)),
        "Alice 2",
        "the row carries the new name"
    );
}

#[test]
fn a_negative_row_index_is_a_noop() {
    // P5-B2-F1 F5: a negative index (a stale / synthetic row callback) is a
    // no-op — it maps past the end, never to row 0.
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // Negative delete: nothing is removed, no write goes in flight, no toast.
    book().invoke_delete_clicked(-1);
    assert!(!book().get_busy(), "no write was issued");
    assert_eq!(book().get_rows().row_count(), 2, "nothing was removed");
    assert!(!app.get_toast_visible(), "a no-op does not toast");

    // Negative edit: the form does not open (row 0 is never implied).
    book().invoke_edit_clicked(-1);
    assert!(!book().get_form_open(), "the form stays closed");

    // Negative pick: no recipient is recorded and the route does not move.
    book().invoke_use_clicked(-1);
    assert_eq!(
        app.get_route_mirror(),
        Screen::AddressBook.discriminant(),
        "the route stays on the address book"
    );
    assert!(
        vm.lock().expect("vm lock").send_recipient().is_none(),
        "no recipient was recorded"
    );
}

#[test]
fn picking_a_row_fills_send_and_navigates() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // A row's Send — pick-for-Send (through the wired callback): the
    // contact becomes the Send screen's recipient and the route moves.
    book().invoke_use_clicked(1);

    let v = vm.lock().expect("vm lock");
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "the route is the send screen"
    );
    let recipient = v.send_recipient().expect("the recipient was recorded");
    let expected = display(1);
    assert_eq!(
        recipient.address, expected,
        "the picked address in display form"
    );
    assert_eq!(recipient.name, "Bob", "the contact's name rides along");
    drop(v);
}

#[test]
fn a_tx_label_edit_shows_in_activity() {
    let (app, vm) = setup();
    let activity = || app.global::<rl_gui::Activity>();
    let detail = || app.global::<rl_gui::TxDetail>();

    let address = sample_address(2);

    // Seed the history: one confirmed tx of our address (no label yet).
    let row = tx(7, 1_700_000_000, -10_000);
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, std::slice::from_ref(&row));
    assert_eq!(
        activity().get_rows().row_count(),
        1,
        "the activity row renders"
    );
    assert_eq!(
        activity().get_rows().row_data(0).unwrap().title.as_str(),
        "Sent",
        "an unlabelled send shows its direction (Fable 031 B4)"
    );

    // Open the tx detail the way an activity row tap does (this records
    // the selected txid — the label write's target; without a handle the
    // fetch issues nothing, so the result is fed directly next).
    vm.lock()
        .expect("vm lock")
        .open_tx_detail(row.txid.to_display_hex());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail_for(&address)));
    assert!(detail().get_label_editable(), "the edit button renders");
    assert!(!detail().get_label_editing());

    // "Edit label" (through the wired callback): the field opens prefilled
    // (empty — no label yet), then typing mirrors into the draft.
    detail().invoke_edit_label_requested();
    assert!(detail().get_label_editing(), "the edit opens");
    detail().invoke_set_label_text("Alice".into());
    assert_eq!(
        detail().get_label_edit_value().as_str(),
        "Alice",
        "the typed text mirrors into the draft"
    );

    // Save (through the wired callback): the write is issued (no handle —
    // the typed failure stays queued; the landing is simulated next).
    detail().invoke_save_label_clicked();
    vm.lock().expect("vm lock").apply_tx_label(Ok(()));

    assert!(!detail().get_label_editing(), "the edit closes on success");
    assert_eq!(
        detail().get_label().as_str(),
        "",
        "no optimistic patch — the re-read settles the label"
    );

    // The re-read lands: Core now resolves the label (on the payee output)
    // for the tx's detail…
    let mut reread = detail_for(&address);
    reread.summary.label = Some("Alice".into());
    vm.lock().expect("vm lock").apply_tx_detail(Some(reread));
    assert_eq!(
        detail().get_label().as_str(),
        "Alice",
        "the re-read shows the new label"
    );
    // …and for the loaded history row (a label write emits no event — the
    // row refreshes only from Core's own resolution, in place, without
    // paging bookkeeping).
    let mut labelled = tx(7, 1_700_000_000, -10_000);
    labelled.label = Some("Alice".into());
    vm.lock()
        .expect("vm lock")
        .apply_activity_label_refresh(None, std::slice::from_ref(&labelled));

    // Back to Activity: the row shows the re-read label.
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    assert_eq!(
        activity().get_rows().row_data(0).unwrap().title.as_str(),
        "Alice",
        "the activity row shows the new label"
    );
}

#[test]
fn delete_asks_and_a_decline_keeps_the_row_and_the_name() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // A row's Delete (through the wired callback): it asks first — the
    // confirmation card opens, no write in flight yet (P5-FX-025).
    book().invoke_delete_clicked(0);
    assert!(book().get_confirm_open(), "the question opens");
    assert!(!book().get_busy(), "no write before the answer");
    assert_eq!(
        book().get_rows().row_count(),
        2,
        "the row stays while it asks"
    );

    // Decline: nothing is written — the row keeps its name (so history
    // rows keep resolving it too), and a decline is not a failure: no
    // toast.
    book().invoke_confirm_declined();
    assert!(!book().get_confirm_open(), "the question closes");
    assert!(!book().get_busy(), "no write went in flight");
    assert_eq!(
        book().get_rows().row_count(),
        2,
        "the decline deletes nothing"
    );
    assert_eq!(
        label_of(book().get_rows(), &display(0)),
        "Alice",
        "the name survives the declined delete"
    );
    assert!(
        !app.get_toast_visible(),
        "a decline is not a failure — no toast"
    );
}

#[test]
fn a_too_long_name_shows_its_inline_error_and_blocks_the_save() {
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    book().invoke_add_requested();
    assert!(book().get_form_open());

    // 65 characters: the rule mirrors Core's set_label (1–64 visible
    // characters, no control characters) — the inline error shows live.
    let long = "n".repeat(65);
    book().invoke_name_edited(long.into());
    assert_eq!(
        book().get_form_name_error().as_str(),
        "Names are at most 64 characters",
        "the name rule mirrors Core"
    );

    // Save with the error line showing: nothing writes (the form stays
    // open for a fix — no confirm question, no busy flag).
    book().invoke_save_clicked();
    assert!(!book().get_busy(), "an invalid name blocks the write");
    assert!(book().get_form_open(), "the form stays open on the error");
    assert_eq!(book().get_rows().row_count(), 0, "nothing was added");

    // Shorten the name: the live check clears the line and the save
    // proceeds normally.
    book().invoke_name_edited("Carol".into());
    assert_eq!(
        book().get_form_name_error().as_str(),
        "",
        "the error clears as soon as the name is valid"
    );
    book().invoke_address_edited(display(2).into());
    book().invoke_save_clicked();
    assert!(book().get_busy(), "the write is in flight");
    vm.lock().expect("vm lock").apply_book_write(Ok(()));
    assert_eq!(book().get_rows().row_count(), 1, "the row was added");
}

#[test]
fn the_book_lists_only_the_contacts_core_returned() {
    // P6-BOOK-1 split the book in Core: `address_book()` is the CONTACT
    // half only — own labels live in `Core::own_labels` and show on
    // Receive (ui_receive.rs). The GUI renders exactly what Core
    // delivers: no own-label row can leak into the list, and the
    // Send picker offers exactly those contacts.
    let (app, vm) = setup();
    let book = || app.global::<rl_gui::AddressBook>();

    enter_book(&vm, &app);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), "Bob".to_string()),
    ];
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // Exactly the two delivered contacts — nothing more, nothing less.
    assert_eq!(book().get_rows().row_count(), 2, "no extra rows");
    assert_eq!(label_of(book().get_rows(), &display(0)), "Alice");
    assert_eq!(label_of(book().get_rows(), &display(1)), "Bob");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No saved addresses yet")
            .next()
            .is_none(),
        "rows replace the placeholder"
    );

    // The Send picker offers the same contacts: picking one records the
    // contact (the name rides along) and navigates to Send.
    book().invoke_use_clicked(1);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "the route is the send screen"
    );
    let recipient = vm
        .lock()
        .expect("vm lock")
        .send_recipient()
        .expect("recorded");
    assert_eq!(recipient.name, "Bob", "the contact's name rides along");
}

// ── P6-UI2d: a long name elides before the Send button ─────────────────────

/// P6-UI2d (ui-design-pass part 2): a row's long name ends in an ellipsis
/// BEFORE the action column — the label truncates (`overflow: elide` in the
/// texts box the actions leave) instead of reaching or pushing the Send
/// button. Measured at 1024x700 (P5-A2-3: the default 480x693 test window
/// puts lower rows below the fold, where the accessibility search skips
/// them). The VM's string stays whole — the ellipsis is display-side
/// truncation, never data loss.
#[test]
fn a_long_name_elides_before_the_send_button() {
    let (app, vm) = setup();

    // One short contact and one whose label is far too wide for the row's
    // texts box (120 chars ≫ the ~700 px of room at 1024): without elision
    // it would overflow the row or push the actions off it.
    let long = "L".repeat(120);
    let rows = vec![
        (sample_address(0), "Alice".to_string()),
        (sample_address(1), long.clone()),
    ];
    enter_book(&vm, &app);
    vm.lock().expect("vm lock").apply_address_book(Ok(rows));

    // Render the whole list inside the window.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    slint::platform::update_timers_and_animations();

    // Both rows render their name and their Send button. Row order is book
    // order, so the SHORT name sits above the long one.
    let mut names: Vec<ElementHandle> =
        ElementHandle::find_by_element_id(app.as_ref(), "KitAddressRow::title-t").collect();
    let mut sends: Vec<ElementHandle> =
        ElementHandle::find_by_element_id(app.as_ref(), "AddressBookScreen::send-b").collect();
    assert_eq!(names.len(), 2, "both rows' names are on screen");
    assert_eq!(sends.len(), 2, "both rows' Send buttons are on screen");
    names.sort_by(|a, b| {
        a.absolute_position()
            .y
            .partial_cmp(&b.absolute_position().y)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    sends.sort_by(|a, b| {
        a.absolute_position()
            .y
            .partial_cmp(&b.absolute_position().y)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let (short_name, long_name) = (&names[0], &names[1]);
    let (short_send, long_send) = (&sends[0], &sends[1]);

    // The VM's string is intact (accessible label = the full label).
    assert_eq!(
        long_name
            .accessible_label()
            .map(|s| s.to_string())
            .as_deref(),
        Some(long.as_str()),
        "the label is not truncated in the data"
    );
    assert_eq!(
        short_name
            .accessible_label()
            .map(|s| s.to_string())
            .as_deref(),
        Some("Alice"),
    );

    // The elided name ends BEFORE the Send button: its right edge stays
    // left of the button's left edge.
    let name_right = long_name.absolute_position().x + long_name.size().width;
    let send_left = long_send.absolute_position().x;
    assert!(
        name_right < send_left,
        "the elided name does not reach the Send button (name right {name_right} >= send left {send_left})"
    );

    // And the action column is stable: the long name did not push the Send
    // button (it sits at the same x as on the short-name row — an
    // unelided 120-char label would shift it right).
    assert_eq!(
        long_send.absolute_position().x,
        short_send.absolute_position().x,
        "a long name does not push the action column"
    );
}
