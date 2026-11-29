//! Create-asset form real-control tests (P6-AS9a, spec A9 first half): the
//! `Create asset` button on the Assets screen opens the form (route 25;
//! Back returns), each field's live check shows its spec-4 sentence through
//! the real inputs, the live maximum-supply line (Q1), the owner picker
//! (`Your first address` first, `New address`, none for an imported-only
//! wallet, the imported-owner warning), the Mint-to picker (owner default,
//! wallet rows, `Another wallet's address…` behind the confirm popup), and
//! the Review — off while any field is bad, fires `draft_asset_create` with
//! the exact request, and Core's refusal shows inline with the form staying.
//!
//! Node-less: the form talks to Core only through the `AssetCreateDoor` —
//! the fake answers synchronously and results arrive over `VmResult` exactly
//! as the command thread delivers them. No network, no wallet.
//! (The review sheet itself is P6-AS9b — the draft result is stored, not
//! consumed.)

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::support::input::{click, type_into};
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, AssetOwnerChoice, CoreError, Draft, DraftId, OwnerChoice,
    TargetChoice,
};
use rl_core::{Address, Chain, Params};
use rl_gui::vm::asset_create::AssetCreateDoor;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;

/// The repo's mainnet test vector (the vm/messages.rs tests use it too).
const MAIN: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";
/// Its picker short form (first 6 … last 6, the Consolidate rows' shape).
const MAIN_SHORT: &str = "R9vME8…HW4Ubu";

fn addr() -> Address {
    Address::parse(MAIN, &Params::MAINNET).expect("the mainnet vector parses")
}

fn choice(label: &str, imported: bool) -> AssetOwnerChoice {
    AssetOwnerChoice {
        address: addr(),
        label: Some(label.to_owned()),
        first: label == "Your first address",
        imported,
    }
}

// ── the fake door ──────────────────────────────────────────────────────────

#[derive(Clone)]
struct FakeInner {
    choices: Vec<AssetOwnerChoice>,
    drafts: Vec<AssetCreateRequest>,
    refusal: Option<String>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<FakeInner>>);

impl Fake {
    fn new(choices: Vec<AssetOwnerChoice>) -> Arc<Self> {
        Arc::new(Self(Arc::new(Mutex::new(FakeInner {
            choices,
            drafts: Vec::new(),
            refusal: None,
        }))))
    }
    /// From now on, the draft is refused with this Core sentence.
    fn refuse(&self, msg: &str) {
        self.0.lock().unwrap().refusal = Some(msg.to_owned());
    }
    /// The requests the review fired so far.
    fn drafts(&self) -> Vec<AssetCreateRequest> {
        self.0.lock().unwrap().drafts.clone()
    }
}

impl AssetCreateDoor for Fake {
    fn owner_choices(
        &self,
        done: Box<dyn FnOnce(Result<Vec<AssetOwnerChoice>, CoreError>) + Send + 'static>,
    ) {
        let c = self.0.lock().unwrap().choices.clone();
        done(Ok(c));
    }
    fn draft(
        &self,
        req: AssetCreateRequest,
        done: Box<dyn FnOnce(Result<AssetCreateDraft, CoreError>) + Send + 'static>,
    ) {
        self.0.lock().unwrap().drafts.push(req.clone());
        match self.0.lock().unwrap().refusal.clone() {
            Some(m) => done(Err(CoreError::Other(m))),
            None => done(Ok(fixture_draft(&req))),
        }
    }
}

/// A minimal successful draft (the VM stores it for P6-AS9b and shows the
/// fee line from its `fee_rtm`).
fn fixture_draft(req: &AssetCreateRequest) -> AssetCreateDraft {
    let owner = match &req.owner {
        OwnerChoice::Address(a) => Address::parse(a, &Params::MAINNET).unwrap(),
        OwnerChoice::New => addr(),
    };
    let target = match &req.target {
        TargetChoice::Address(a) => Address::parse(a, &Params::MAINNET).unwrap(),
        TargetChoice::SameAsOwner => owner.clone(),
    };
    AssetCreateDraft {
        draft: Draft {
            id: DraftId(1),
            inputs: vec![],
            outputs: vec![],
            miner_fee_sats: 1_000,
            special_fee_sats: Some(2_100_000_000),
            size_bytes: 250,
            warnings: vec![],
            change_index: None,
            asset_change_index: None,
        },
        name: req.name.clone(),
        decimals: req.decimals,
        amount_per_mint: req.amount_per_mint,
        max_mints: req.max_mints as u16,
        updatable: req.updatable,
        reference_hash: req.reference_hash.clone(),
        owner,
        owner_label: None,
        owner_imported: false,
        target,
        target_in_wallet: matches!(req.target, TargetChoice::SameAsOwner),
        fee_rtm: 1_000,
    }
}

// ── the app ────────────────────────────────────────────────────────────────

/// The production wiring with the fake door, on the Assets screen.
fn setup(choices: Vec<AssetOwnerChoice>) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, Arc<Fake>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // P5-A2-3: the testing backend only yields visible elements. This form
    // is taller than the 1024x900 fold the shorter forms used — the button
    // row sits at ~1100px — so the tests run at 1024x1400 (the shots cover
    // the real default and 480x360 sizes).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1400.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Assets,
    )));
    let fake = Fake::new(choices);
    {
        let mut v = vm.lock().unwrap();
        v.start();
        v.set_gui_settings(Chain::Mainnet, false);
        v.set_asset_create_door(fake.clone());
    }
    vm::wire(&app, &vm);
    tick(2);
    (app, vm, fake)
}

/// `n` auto-lock ticks (200 ms each): each drains the results (the door's
/// answers land over `VmResult::AssetCreate`).
fn tick(n: usize) {
    for _ in 0..n {
        mock_elapsed_time(Duration::from_millis(200));
    }
}

fn shown(app: &rl_gui::App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    let l = label.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| {
            e.accessible_role() == Some(role)
                && e.accessible_label().is_some_and(|x| x.as_str() == l)
        })
        .find_first()
}

fn get(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    shown(app, label, role).unwrap_or_else(|| panic!("no visible {role:?} labelled {label:?}"))
}

fn says(app: &rl_gui::App, text: &str) -> bool {
    let t = text.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| e.accessible_label().is_some_and(|x| x.as_str() == t))
        .find_first()
        .is_some()
}

/// The LAST element with this label and role: the popup's `Cancel` sits
/// later in the traversal than the form's own `Cancel` (both are visible
/// while the overlay is up — the covered one only differs by order).
fn get_last(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    let l = label.to_owned();
    let all: Vec<ElementHandle> = app
        .root_element()
        .query_descendants()
        .match_predicate(move |e| {
            e.accessible_role() == Some(role)
                && e.accessible_label().is_some_and(|x| x.as_str() == l)
        })
        .find_all();
    all.into_iter()
        .last()
        .unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
}

fn press(app: &Rc<rl_gui::App>, label: &str) {
    click(app.as_ref(), &get(app, label, AccessibleRole::Button));
}

/// The `AssetCreate` global mirror (headless assertions read state here).
fn form(app: &rl_gui::App) -> rl_gui::AssetCreate<'_> {
    app.global::<rl_gui::AssetCreate>()
}

/// The `Create asset` button (card item 1) and the owner rows landing.
fn open_form(app: &Rc<rl_gui::App>) {
    press(app, "Create asset");
    tick(4);
}

/// Type into the labelled field (the headless set-value action — the same
/// path a keystroke takes through `edited`).
fn into(app: &rl_gui::App, label: &str, text: &str) {
    type_into(app, &get(app, label, AccessibleRole::TextInput), text);
}

// ── the tests ──────────────────────────────────────────────────────────────

/// Card item 1: the button opens the form (route 25), the owner rows land
/// (the first row is the default), and Back returns to the list.
#[test]
fn create_button_opens_the_form_and_back_returns() {
    let (app, vm, _fake) = setup(vec![
        choice("Your first address", false),
        choice("Backup wallet", true),
    ]);
    assert_eq!(vm.lock().unwrap().route(), Screen::Assets);
    open_form(&app);
    assert_eq!(vm.lock().unwrap().route(), Screen::AssetCreate);
    assert!(says(&app, "Create asset"), "the page title");
    get(&app, "Name", AccessibleRole::TextInput);
    assert_eq!(
        form(&app).get_owner_title().as_str(),
        "Your first address",
        "the first row is the default owner"
    );
    press(&app, "Back");
    tick(2);
    assert_eq!(vm.lock().unwrap().route(), Screen::Assets);
}

/// Card item 2: the name's live 1.4 check (too short, a reserved name, and a
/// valid one clearing it) — the spec-4 sentences, verbatim.
#[test]
fn name_field_shows_the_spec_sentences() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Name", "ab");
    assert_eq!(
        g.get_name_error().as_str(),
        "Use 3 to 128 characters: A-Z, 0-9, dot or underscore."
    );
    into(&app, "Name", "RTM");
    assert_eq!(g.get_name_error().as_str(), "This name is reserved.");
    into(&app, "Name", "RLTEST.5");
    assert_eq!(g.get_name_error().as_str(), "");
}

#[test]
fn decimals_field_check() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Decimals", "9");
    assert_eq!(g.get_decimals_error().as_str(), "Enter 0 to 8.");
    into(&app, "Decimals", "8");
    assert_eq!(g.get_decimals_error().as_str(), "");
}

#[test]
fn amount_field_check() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Amount per mint", "0");
    assert_eq!(
        g.get_amount_error().as_str(),
        "Enter a whole number from 1 to 21,000,000,000."
    );
    into(&app, "Amount per mint", "21000000001");
    assert_eq!(
        g.get_amount_error().as_str(),
        "Enter a whole number from 1 to 21,000,000,000."
    );
    into(&app, "Amount per mint", "1000");
    assert_eq!(g.get_amount_error().as_str(), "");
}

#[test]
fn mints_field_check() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Number of mints", "0");
    assert_eq!(
        g.get_mints_error().as_str(),
        "Enter a number from 1 to 65535."
    );
    into(&app, "Number of mints", "65536");
    assert_eq!(
        g.get_mints_error().as_str(),
        "Enter a number from 1 to 65535."
    );
    into(&app, "Number of mints", "65535");
    assert_eq!(g.get_mints_error().as_str(), "");
}

#[test]
fn ref_hash_field_check() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "IPFS hash (optional)", &"q".repeat(129));
    assert_eq!(
        g.get_ref_hash_error().as_str(),
        "The IPFS hash is too long (128 characters at most)."
    );
    into(&app, "IPFS hash (optional)", &"q".repeat(128));
    assert_eq!(g.get_ref_hash_error().as_str(), "");
}

/// Q1: the live line `Maximum supply: {amount} × {mints} mints = {total}
/// {NAME}` while both numbers are in range (and empty otherwise).
#[test]
fn max_supply_line_is_live() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Amount per mint", "1000");
    into(&app, "Number of mints", "3");
    assert_eq!(
        g.get_max_supply().as_str(),
        "Maximum supply: 1000 × 3 mints = 3000"
    );
    assert!(
        says(&app, "Maximum supply: 1000 × 3 mints = 3000"),
        "the line renders"
    );
    into(&app, "Name", "RLTEST.5");
    assert_eq!(
        g.get_max_supply().as_str(),
        "Maximum supply: 1000 × 3 mints = 3000 RLTEST.5"
    );
    into(&app, "Number of mints", "0"); // bad: the line goes off
    assert_eq!(g.get_max_supply().as_str(), "");
}

/// Card item 3: the owner picker — the rows land from the door, a pick
/// changes the box's title, and an imported owner shows the warning.
#[test]
fn owner_picker_rows_selection_and_imported_warning() {
    let (app, _vm, _fake) = setup(vec![
        choice("Your first address", false),
        choice("Backup wallet", true),
    ]);
    open_form(&app);
    let g = form(&app);
    const WARNING: &str = "This address was imported, so your recovery phrase can't restore it. Keep the private key you imported: without it, no one can mint this asset.";
    // The box opens on a click (its touch area).
    click(
        app.as_ref(),
        &get(&app, "Owner address", AccessibleRole::Combobox),
    );
    assert!(g.get_owner_open(), "the list is open");
    click(
        app.as_ref(),
        &get(
            &app,
            "Backup wallet · R9vME8…HW4Ubu",
            AccessibleRole::ListItem,
        ),
    );
    assert!(!g.get_owner_open(), "the list closes on a pick");
    assert_eq!(g.get_owner_title().as_str(), "Backup wallet");
    assert_eq!(g.get_owner_short().as_str(), MAIN_SHORT);
    assert_eq!(g.get_imported_warning().as_str(), WARNING);
    assert!(says(&app, WARNING), "the warning renders");
    // Back to the first row: the warning goes away.
    click(
        app.as_ref(),
        &get(&app, "Owner address", AccessibleRole::Combobox),
    );
    click(
        app.as_ref(),
        &get(
            &app,
            "Your first address · R9vME8…HW4Ubu",
            AccessibleRole::ListItem,
        ),
    );
    assert_eq!(g.get_imported_warning().as_str(), "");
    assert_eq!(g.get_owner_title().as_str(), "Your first address");
}

/// Q5: the `New address` button selects the next unused receive address.
#[test]
fn new_address_button_selects_new() {
    let (app, _vm, _fake) = setup(vec![
        choice("Your first address", false),
        choice("Backup wallet", false),
    ]);
    open_form(&app);
    let g = form(&app);
    assert!(g.get_new_address_available());
    click(
        app.as_ref(),
        &get(&app, "New address", AccessibleRole::Button),
    );
    assert_eq!(g.get_owner_title().as_str(), "New address");
    assert_eq!(g.get_owner_short().as_str(), "");
}

/// Q5: a wallet of imported keys only has no `New address` button at all
/// (its first row is the first imported address).
#[test]
fn imported_only_wallet_has_no_new_address() {
    let (app, _vm, _fake) = setup(vec![
        choice("Your first address", true),
        choice("Backup wallet", true),
    ]);
    open_form(&app);
    let g = form(&app);
    assert!(!g.get_new_address_available(), "no HD key: no button");
    assert!(shown(&app, "New address", AccessibleRole::Button).is_none());
    assert_eq!(g.get_owner_title().as_str(), "Your first address");
}

/// Q3: the Mint-to picker — the owner is the default, the wallet addresses
/// are rows, and the last row reveals the outside-address field.
#[test]
fn mint_to_picker_defaults_to_owner_and_picks_rows() {
    let (app, _vm, _fake) = setup(vec![
        choice("Your first address", false),
        choice("Backup wallet", false),
    ]);
    open_form(&app);
    let g = form(&app);
    assert_eq!(g.get_target_title().as_str(), "Same as owner");
    click(
        app.as_ref(),
        &get(&app, "Mint to", AccessibleRole::Combobox),
    );
    assert!(g.get_target_open(), "the list is open");
    // The wallet address row (index 1 = the first choice).
    click(
        app.as_ref(),
        &get(
            &app,
            "Backup wallet · R9vME8…HW4Ubu",
            AccessibleRole::ListItem,
        ),
    );
    assert!(!g.get_target_open());
    assert_eq!(g.get_target_title().as_str(), "Backup wallet");
    // The last row: the typed address outside this wallet.
    click(
        app.as_ref(),
        &get(&app, "Mint to", AccessibleRole::Combobox),
    );
    click(
        app.as_ref(),
        &get(&app, "Another wallet's address…", AccessibleRole::ListItem),
    );
    assert!(g.get_outside_shown(), "the outside field appears");
    get(
        &app,
        "Address outside this wallet",
        AccessibleRole::TextInput,
    );
    assert_eq!(g.get_target_title().as_str(), "Another wallet's address…");
}

/// Q3: the outside address — an invalid one shows its error, a valid one
/// opens the confirm popup on Review; Cancel leaves it unconfirmed (Review
/// re-opens the popup); `Use this address` confirms and continues straight
/// into the review.
#[test]
fn outside_address_popup_confirm_cancels_and_confirms() {
    let (app, _vm, fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Name", "RLTEST.5");
    into(&app, "Decimals", "2");
    into(&app, "Amount per mint", "1000");
    into(&app, "Number of mints", "3");
    // Pick the outside row.
    click(
        app.as_ref(),
        &get(&app, "Mint to", AccessibleRole::Combobox),
    );
    click(
        app.as_ref(),
        &get(&app, "Another wallet's address…", AccessibleRole::ListItem),
    );
    into(&app, "Address outside this wallet", "not-an-address");
    assert_ne!(
        g.get_outside_error().as_str(),
        "",
        "the invalid address errors"
    );
    into(&app, "Address outside this wallet", MAIN);
    assert_eq!(g.get_outside_error().as_str(), "");
    // Review with the unconfirmed outside address: the popup opens, no draft.
    press(&app, "Review");
    assert!(g.get_popup_open(), "the warning popup is up");
    assert!(says(&app, "Mint to another wallet?"), "the popup title");
    assert_eq!(fake.drafts().len(), 0, "nothing fired");
    // Cancel: it closes, the address stays, the confirmation is gone. The
    // popup's `Cancel` is the LATER one (the form's own sits covered under
    // the overlay).
    click(
        app.as_ref(),
        &get_last(&app, "Cancel", AccessibleRole::Button),
    );
    assert!(!g.get_popup_open());
    assert!(!g.get_outside_done());
    // Review again: the popup re-opens (still unconfirmed).
    press(&app, "Review");
    assert!(g.get_popup_open());
    // `Use this address`: confirmed AND the review fires with the address.
    press(&app, "Use this address");
    assert!(!g.get_popup_open());
    assert!(g.get_outside_done(), "the done line shows");
    assert!(says(&app, "Outside this wallet"), "the done line renders");
    tick(2);
    let drafts = fake.drafts();
    assert_eq!(drafts.len(), 1, "the draft fired on the confirm");
    assert_eq!(
        drafts[0].target,
        TargetChoice::Address(MAIN.to_owned()),
        "the mint goes to the outside address"
    );
}

/// Card item 2: Review stays off while any field is bad — and turns on the
/// moment the form is whole.
#[test]
fn review_stays_off_while_a_field_is_bad() {
    let (app, _vm, _fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    // Empty form: off (the owner row is the default, everything else blank).
    let el = get(&app, "Review", AccessibleRole::Button);
    assert_eq!(el.accessible_enabled(), Some(false), "empty form");
    into(&app, "Name", "RLTEST.5");
    into(&app, "Decimals", "2");
    into(&app, "Amount per mint", "0"); // bad
    into(&app, "Number of mints", "3");
    let el = get(&app, "Review", AccessibleRole::Button);
    assert_eq!(
        el.accessible_enabled(),
        Some(false),
        "a bad amount keeps it off"
    );
    into(&app, "Amount per mint", "1000");
    let el = get(&app, "Review", AccessibleRole::Button);
    assert_eq!(
        el.accessible_enabled(),
        Some(true),
        "the whole form turns it on"
    );
}

/// Card item 4: Review calls `draft_asset_create` with the request the form
/// holds (the updatable toggle, the reference hash, the picked owner row)
/// and — on success — shows the fee line (the TODO(P6-AS9b) hook keeps the
/// draft for the review sheet).
#[test]
fn review_fires_draft_with_the_right_request() {
    let (app, _vm, fake) = setup(vec![
        choice("Your first address", false),
        choice("Backup wallet", true),
    ]);
    open_form(&app);
    let g = form(&app);
    into(&app, "Name", "RLTEST.5");
    into(&app, "Decimals", "2");
    into(&app, "Amount per mint", "1000");
    into(&app, "Number of mints", "3");
    into(&app, "IPFS hash (optional)", "ipfs://x");
    // The toggle: default off, one press on.
    assert!(!g.get_updatable());
    click(
        app.as_ref(),
        &get(&app, "Allow changes later", AccessibleRole::Switch),
    );
    assert!(g.get_updatable());
    // The owner: pick the second row (an imported key).
    click(
        app.as_ref(),
        &get(&app, "Owner address", AccessibleRole::Combobox),
    );
    click(
        app.as_ref(),
        &get(
            &app,
            "Backup wallet · R9vME8…HW4Ubu",
            AccessibleRole::ListItem,
        ),
    );
    // The Mint-to stays on the owner (the default).
    press(&app, "Review");
    tick(2);
    let drafts = fake.drafts();
    assert_eq!(drafts.len(), 1, "the review fired once");
    let req = &drafts[0];
    assert_eq!(req.name, "RLTEST.5");
    assert_eq!(req.decimals, 2);
    assert_eq!(req.amount_per_mint, 1_000);
    assert_eq!(req.max_mints, 3);
    assert!(req.updatable, "the toggle went into the request");
    assert_eq!(req.reference_hash, "ipfs://x");
    assert_eq!(
        req.owner,
        OwnerChoice::Address(MAIN.to_owned()),
        "the picked owner row"
    );
    assert_eq!(req.target, TargetChoice::SameAsOwner);
    // The success: the fee line shows (the spork-22 fee from the draft).
    assert_eq!(
        g.get_fee_line().as_str(),
        "Creating costs 1000 RTM. Each mint costs 1000 RTM more. The network sets this fee. Names are first come, first served."
    );
    assert!(!g.get_in_flight());
}

/// Card item 4: a refused draft shows Core's sentence inline, the form stays
/// on the screen, and Review turns back on (nothing was sent).
#[test]
fn draft_refusal_shows_inline_and_the_form_stays() {
    let (app, vm, fake) = setup(vec![choice("Your first address", false)]);
    open_form(&app);
    into(&app, "Name", "RLTEST.5");
    into(&app, "Decimals", "2");
    into(&app, "Amount per mint", "1000");
    into(&app, "Number of mints", "3");
    fake.refuse("That name is already taken on this network.");
    press(&app, "Review");
    tick(2);
    assert_eq!(
        vm.lock().unwrap().route(),
        Screen::AssetCreate,
        "the form stays"
    );
    let g = form(&app);
    assert_eq!(
        g.get_refusal().as_str(),
        "That name is already taken on this network."
    );
    assert!(
        says(&app, "That name is already taken on this network."),
        "the refusal renders inline"
    );
    assert!(!g.get_in_flight());
    let el = get(&app, "Review", AccessibleRole::Button);
    assert_eq!(el.accessible_enabled(), Some(true), "Review turns back on");
    // The fields kept their values.
    assert_eq!(
        get(&app, "Name", AccessibleRole::TextInput)
            .accessible_value()
            .unwrap_or_default(),
        "RLTEST.5"
    );
    assert_eq!(
        get(&app, "Amount per mint", AccessibleRole::TextInput)
            .accessible_value()
            .unwrap_or_default(),
        "1000"
    );
}
