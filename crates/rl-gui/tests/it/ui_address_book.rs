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
        reward: None,
        kind: Default::default(),
        issue: None,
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
            reward: None,
            kind: Default::default(),
            issue: None,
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

// ── P6-X72: my addresses AND the addresses I send to ───────────────────────

/// P6-X72 (the owner, 11-27): the book shows two clearly labelled groups —
/// "Addresses I send to" (the saved contacts, `Core::address_book`) and "My
/// addresses" (this wallet's receiving addresses, `Core::receive_addresses`,
/// as Receive lists them). Every row says which group it is in beyond the
/// heading (a "Contact" / "Mine" tag and its own copy action), and an own
/// address is never deletable here. Node-less: the tests seed both loads
/// exactly as the command thread delivers them and press the real controls.
mod x72 {
    use super::*;
    use std::cell::RefCell;

    use i_slint_backend_testing::{AccessibleRole, mock_elapsed_time};
    use rl_core::api::ReceiveAddress;
    use rl_gui::clipboard::{Clipboard, ClipboardError};
    use slint::platform::{PointerEventButton, WindowEvent};

    /// A fake clipboard (pattern 25, the ui_receive shape): records every
    /// write, so a test presses the REAL copy icon and reads what was copied.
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

    /// A fourth mainnet vector (the one the send-form tests use): the
    /// wallet's second own receiving address in these fixtures.
    fn own_b() -> Address {
        Address::parse("R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu", &Params::MAINNET)
            .expect("the mainnet vector parses")
    }

    /// One "My addresses" row as `Core::receive_addresses` returns it.
    fn own_row(address: Address, label: Option<&str>) -> ReceiveAddress {
        ReceiveAddress {
            address,
            index: 0,
            label: label.map(str::to_owned),
            used: false,
            payments: 0,
            received_sats: 0,
            last_used: None,
        }
    }

    /// The app at a logical size, wired, on the book with BOTH groups
    /// seeded: contacts Alice (`sample_address(0)`) + Bob (`1`), and my own
    /// addresses "Savings" (`sample_address(2)`) + an unlabelled one
    /// (`own_b()`).
    fn book_with_both(width: f32, height: f32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
        let (app, vm) = setup();
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width,
                height,
            }));
        enter_book(&vm, &app);
        {
            let mut v = vm.lock().expect("vm lock");
            v.apply_address_book(Ok(vec![
                (sample_address(0), "Alice".to_string()),
                (sample_address(1), "Bob".to_string()),
            ]));
            v.apply_book_own_list(
                Ok(vec![
                    own_row(sample_address(2), Some("Savings")),
                    own_row(own_b(), None),
                ]),
                100,
                false,
            );
        }
        for _ in 0..4 {
            mock_elapsed_time(Duration::from_millis(10));
        }
        (app, vm)
    }

    /// The first element on the BOOK screen (every screen is instantiated;
    /// the search stays inside this one) labelled `label`, of `role` if set.
    fn on_book(
        app: &Rc<rl_gui::App>,
        label: &str,
        role: Option<AccessibleRole>,
    ) -> Option<ElementHandle> {
        let screen = ElementHandle::find_by_element_id(app.as_ref(), "App::address-book-screen")
            .next()
            .expect("the book screen");
        let label = label.to_owned();
        screen
            .query_descendants()
            .match_predicate(move |e| {
                e.accessible_label().is_some_and(|l| l == label.as_str())
                    && role.is_none_or(|r| e.accessible_role() == Some(r))
            })
            .find_first()
    }

    fn present(app: &Rc<rl_gui::App>, label: &str) -> bool {
        on_book(app, label, None).is_some()
    }

    fn click(app: &Rc<rl_gui::App>, label: &str) {
        on_book(app, label, Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("no button labelled {label:?} on the book"))
            .mock_single_click(PointerEventButton::Left);
    }

    fn type_into(app: &Rc<rl_gui::App>, label: &str, text: &str) {
        on_book(app, label, Some(AccessibleRole::TextInput))
            .unwrap_or_else(|| panic!("no field labelled {label:?} on the book"))
            .set_accessible_value(text);
    }

    /// Every button's label inside one row (its trailing controls).
    fn buttons_in(row: &ElementHandle) -> Vec<String> {
        row.query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
            .iter()
            .filter_map(|b| b.accessible_label().map(|s| s.to_string()))
            .collect()
    }

    /// Every text's label inside one row (title, tag — role text — and the
    /// address line, role content-info).
    fn texts_in(row: &ElementHandle) -> Vec<String> {
        row.query_descendants()
            .match_predicate(|e| {
                matches!(
                    e.accessible_role(),
                    Some(AccessibleRole::Text | AccessibleRole::ContentInfo)
                )
            })
            .find_all()
            .iter()
            .filter_map(|b| b.accessible_label().map(|s| s.to_string()))
            .collect()
    }

    fn rows(app: &Rc<rl_gui::App>, id: &str) -> Vec<ElementHandle> {
        let mut v: Vec<ElementHandle> =
            ElementHandle::find_by_element_id(app.as_ref(), id).collect();
        v.sort_by(|a, b| {
            a.absolute_position()
                .y
                .partial_cmp(&b.absolute_position().y)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v
    }

    /// Both groups list through the real screen, under their own titles, and
    /// every row says which group it is in: a contact row carries the
    /// "Contact" tag, Send and the contact copy; a row of mine carries the
    /// "Mine" tag, "No label" or its label, the my-address copy and the
    /// label edit — never Send, never Delete.
    #[test]
    fn both_groups_list_through_the_real_screen_and_each_row_says_which() {
        let (app, _vm) = book_with_both(1024.0, 1400.0);

        assert!(
            present(&app, "Addresses I send to"),
            "the contacts group title"
        );
        assert!(present(&app, "My addresses"), "the own group title");
        let contacts_title = on_book(&app, "Addresses I send to", None).unwrap();
        let own_title = on_book(&app, "My addresses", None).unwrap();

        let contacts = rows(&app, "AddressBookScreen::row");
        let mine = rows(&app, "AddressBookScreen::own-row");
        assert_eq!(contacts.len(), 2, "both contacts render");
        assert_eq!(mine.len(), 2, "both of my addresses render");

        // Each group's rows sit under its own title.
        for r in &contacts {
            let y = r.absolute_position().y;
            assert!(
                y > contacts_title.absolute_position().y && y < own_title.absolute_position().y,
                "a contact row sits in the contacts group"
            );
        }
        for r in &mine {
            assert!(
                r.absolute_position().y > own_title.absolute_position().y,
                "a row of mine sits in the My addresses group"
            );
        }

        // Contact rows: the "Contact" tag, never "Mine"; Send + the contact
        // copy + edit + delete.
        for (r, name) in contacts.iter().zip(["Alice", "Bob"]) {
            let texts = texts_in(r);
            assert!(
                texts.iter().any(|t| t == "Contact"),
                "{name}: the Contact tag ({texts:?})"
            );
            assert!(!texts.iter().any(|t| t == "Mine"), "{name}: no Mine tag");
            assert!(
                texts.iter().any(|t| t == "Contact address"),
                "{name}: the address reads as a contact's"
            );
            let b = buttons_in(r);
            for want in [
                "Send".to_string(),
                format!("Copy contact address {name}"),
                format!("Edit {name}"),
                format!("Delete {name}"),
            ] {
                assert!(b.contains(&want), "{name}: {want:?} in {b:?}");
            }
        }

        // My rows: the "Mine" tag, never "Contact"; the label or "No label";
        // the my-address copy and the label edit only.
        let shown = |a: &Address| a.display(&Params::MAINNET);
        let want_mine = [
            ("Savings", shown(&sample_address(2))),
            ("No label", shown(&own_b())),
        ];
        for (r, (title, addr)) in mine.iter().zip(want_mine.iter()) {
            let texts = texts_in(r);
            assert!(
                texts.iter().any(|t| t == "Mine"),
                "{title}: the Mine tag ({texts:?})"
            );
            assert!(
                !texts.iter().any(|t| t == "Contact"),
                "{title}: no Contact tag"
            );
            assert!(
                texts.iter().any(|t| t == title),
                "{title}: the title ({texts:?})"
            );
            assert!(
                texts.iter().any(|t| t == "My address"),
                "{title}: the address reads as mine"
            );
            let mut b = buttons_in(r);
            b.sort();
            let mut want = vec![
                format!("Copy my address {addr}"),
                format!("Edit label of {addr}"),
            ];
            want.sort();
            assert_eq!(
                b, want,
                "{title}: copy + label edit only (no Send, no Delete)"
            );
        }
    }

    /// An own address can't be deleted: its row has no delete control, and
    /// the Add form refuses one of my own addresses as a contact (it would
    /// otherwise be filed as mine by Core and vanish from the contacts).
    #[test]
    fn an_own_address_cannot_be_deleted_or_saved_as_a_contact() {
        let (app, vm) = book_with_both(1024.0, 1400.0);
        let book = || app.global::<rl_gui::AddressBook>();

        for r in rows(&app, "AddressBookScreen::own-row") {
            let b = buttons_in(&r);
            assert!(
                !b.iter().any(|l| l.starts_with("Delete")),
                "no delete on my address: {b:?}"
            );
        }

        // Add (the real button) → my own address → refused inline; Save
        // writes nothing.
        click(&app, "Add");
        assert!(book().get_form_open(), "the add form opens");
        type_into(&app, "Name", "Me");
        type_into(&app, "Address", &display(2));
        assert_eq!(
            book().get_form_address_error().as_str(),
            "This is your own address",
            "my own address is flagged before Save"
        );
        click(&app, "Save");
        assert!(!book().get_busy(), "no write for my own address");
        assert!(book().get_form_open(), "the form stays open");
        click(&app, "Cancel");
        assert_eq!(
            book().get_rows().row_count(),
            2,
            "the contacts are unchanged"
        );
        assert_eq!(
            book().get_own_rows().row_count(),
            2,
            "my addresses are unchanged"
        );
        let _ = vm;
    }

    /// A contact edit still works beside the new group: the real Edit icon,
    /// the Name field, Save — the contact is relabelled, my addresses stay.
    #[test]
    fn a_contact_edit_still_works_beside_my_addresses() {
        let (app, vm) = book_with_both(1024.0, 1400.0);
        let book = || app.global::<rl_gui::AddressBook>();

        click(&app, "Edit Alice");
        assert_eq!(book().get_form_heading().as_str(), "Edit contact");
        assert!(
            book().get_form_address_fixed(),
            "edit: the address is fixed"
        );
        type_into(&app, "Name", "Alicia");
        click(&app, "Save");
        assert!(book().get_busy(), "the write is in flight");
        vm.lock().expect("vm lock").apply_book_write(Ok(()));
        assert!(!book().get_form_open(), "the form closes");
        assert_eq!(
            label_of(book().get_rows(), &display(0)),
            "Alicia",
            "relabelled in place"
        );
        assert_eq!(book().get_rows().row_count(), 2, "no duplicate contact");
        let own: Vec<String> = (0..book().get_own_rows().row_count())
            .filter_map(|i| book().get_own_rows().row_data(i))
            .map(|r| r.title.to_string())
            .collect();
        assert_eq!(
            own,
            vec!["Savings", "No label"],
            "my addresses are untouched"
        );
    }

    /// A label on one of my addresses edits through the same form: the
    /// row's "Edit label of …" icon opens it with Receive's "Label" field
    /// (the address fixed), Save writes that address only.
    #[test]
    fn a_label_on_my_address_edits_through_the_form() {
        let (app, vm) = book_with_both(1024.0, 1400.0);
        let book = || app.global::<rl_gui::AddressBook>();
        let addr = own_b().display(&Params::MAINNET);

        click(&app, &format!("Edit label of {addr}"));
        assert!(book().get_form_open());
        assert_eq!(book().get_form_heading().as_str(), "Edit label");
        assert!(book().get_form_address_fixed(), "my address is fixed");
        assert_eq!(book().get_form_address().as_str(), addr);
        type_into(&app, "Label", "Cold storage");
        click(&app, "Save");
        assert!(book().get_busy(), "the write is in flight");
        vm.lock().expect("vm lock").apply_book_write(Ok(()));
        assert!(!book().get_form_open(), "the form closes");
        let own: Vec<String> = (0..book().get_own_rows().row_count())
            .filter_map(|i| book().get_own_rows().row_data(i))
            .map(|r| r.title.to_string())
            .collect();
        assert_eq!(
            own,
            vec!["Savings", "Cold storage"],
            "only that row is relabelled"
        );
        assert_eq!(
            book().get_rows().row_count(),
            2,
            "nothing joined the contacts"
        );
        assert_eq!(label_of(book().get_rows(), &display(0)), "Alice");
    }

    /// The copy actions differ per group: my row's copy writes my address
    /// and says "My address copied".
    #[test]
    fn copying_my_address_says_it_is_mine() {
        let (app, vm) = book_with_both(1024.0, 1400.0);
        let log = install_fake_clipboard(&vm);
        let addr = display(2);
        click(&app, &format!("Copy my address {addr}"));
        let _ = vm.lock().expect("vm lock").pump_results();
        assert_eq!(*log.borrow(), vec![addr], "exactly my address");
        assert_eq!(app.get_toast_message().as_str(), "My address copied");
    }

    /// …and a contact row's copy writes the contact's address and says
    /// "Contact address copied".
    #[test]
    fn copying_a_contact_says_it_is_a_contact() {
        let (app, vm) = book_with_both(1024.0, 1400.0);
        let log = install_fake_clipboard(&vm);
        click(&app, "Copy contact address Bob");
        let _ = vm.lock().expect("vm lock").pump_results();
        assert_eq!(*log.borrow(), vec![display(1)], "exactly Bob's address");
        assert_eq!(app.get_toast_message().as_str(), "Contact address copied");
    }

    /// Each group has its empty state: no contacts → "No saved addresses
    /// yet"; my addresses → Receive's "Loading addresses…", then "No
    /// addresses yet" once an empty list lands.
    #[test]
    fn each_group_has_its_empty_state() {
        let (app, vm) = setup();
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: 1024.0,
                height: 900.0,
            }));
        enter_book(&vm, &app);
        assert!(
            present(&app, "No saved addresses yet"),
            "the contacts' empty state"
        );
        assert!(
            present(&app, "Loading addresses…"),
            "my addresses are loading"
        );
        vm.lock()
            .expect("vm lock")
            .apply_book_own_list(Ok(Vec::new()), 100, false);
        assert!(
            present(&app, "No addresses yet"),
            "my addresses' empty state"
        );
        assert!(!present(&app, "Loading addresses…"));
        assert!(present(&app, "No saved addresses yet"));
        assert!(
            present(&app, "Addresses I send to") && present(&app, "My addresses"),
            "both titles show over their empty states"
        );
    }

    /// At the minimum window (480x360) both groups fit the width (every
    /// row's controls end inside the window) and the page scrolls down to my
    /// addresses.
    #[test]
    fn both_groups_fit_and_scroll_at_the_minimum_window() {
        let (app, _vm) = book_with_both(480.0, 360.0);
        let fits = |r: &ElementHandle| {
            for b in r
                .query_descendants()
                .match_accessible_role(AccessibleRole::Button)
                .find_all()
            {
                let right = b.absolute_position().x + b.size().width;
                assert!(
                    right <= 480.0 + 0.5,
                    "a control ends inside the window ({right})"
                );
            }
            let title = r
                .query_descendants()
                .match_id("KitAddressRow::title-t")
                .find_first()
                .expect("the row's title");
            assert!(title.size().width > 0.0, "the title keeps some width");
        };
        let contacts = rows(&app, "AddressBookScreen::row");
        assert!(!contacts.is_empty(), "the contacts show at the top");
        contacts.iter().for_each(fits);

        // Scroll (a real wheel gesture) until my addresses are on screen.
        let mut seen = false;
        for _ in 0..20 {
            if !rows(&app, "AddressBookScreen::own-row").is_empty() {
                seen = true;
                break;
            }
            app.window().dispatch_event(WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(240.0, 180.0),
                delta_x: 0.0,
                delta_y: -120.0,
            });
            mock_elapsed_time(Duration::from_millis(500));
        }
        assert!(seen, "the page scrolls down to my addresses");
        rows(&app, "AddressBookScreen::own-row")
            .iter()
            .for_each(fits);
    }
}
