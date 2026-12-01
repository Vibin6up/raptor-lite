//! Create-asset real-control tests (P6-AS9a, P6-AS9b; spec A9).
//!
//! The form: the `Create asset` button on the Assets screen opens it (route
//! 25; Back returns), each field's live check shows its spec-4 sentence
//! through the real inputs, the live maximum-supply line (Q1), the owner
//! picker (`Your first address` first, `New address`, none for an
//! imported-only wallet, the imported-owner warning), the Mint-to picker
//! (owner default, wallet rows, `Another wallet's address…` behind the
//! confirm popup), and the Review — off while any field is empty or bad.
//!
//! Review: the name is asked about once, `draft_asset_create` gets the exact
//! request, and Core's draft opens the shared review sheet with the create's
//! rows; a refusal shows inline with the form staying. Confirm goes through
//! the sheet's own path; what it answers comes back to the form and the
//! Assets list.
//!
//! Node-less: the form talks to Core only through the `AssetCreateDoor`, the
//! sheet through the `ReviewDoor` — the fakes record every call and answer
//! at once or when told to, and results arrive over `VmResult` exactly as the
//! command thread delivers them. No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::support::input::{click, click_disabled, press_key, type_into, type_keys_focused};
use crate::ui_focus::{Bx, rings};
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, AssetOwnerChoice, AssetSendRequest, CoreError, Draft,
    DraftId, LockStatus, OwnedAsset, OwnerChoice, SecretString, SendRequest, TargetChoice,
};
use rl_core::asset_names::NameStatus;
use rl_core::broadcast::MAY_STILL_GO_THROUGH;
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::vm::asset_create::{AssetCreateDoor, AssetCreateResult};
use rl_gui::vm::asset_mint::OwnedRow;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{ReviewDoor, ReviewVm, SendVm};
use rl_gui::vm::{self, AppVm, VmResult};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};

// Mainnet addresses, one per row: hash bytes 1, 2 and 3, and one outside.
const FIRST: &str = "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ";
const FIRST_ROW: &str = "Your first address · R9NVxT…6fjaaZ";
const BACKUP: &str = "R9ToqQZmi4Xrqxc8sPENoEL6keJAUrARpy";
const BACKUP_ROW: &str = "Backup wallet · R9ToqQ…UrARpy";
const PLAIN: &str = "R9Z7iMQWmBQ1ESE74zMW9aq3kLDSoaTixz";
const PLAIN_ROW: &str = "R9Z7iM…oaTixz";
const OUTSIDE: &str = "R9eRbJFFpJG9cur5GbUdVwKzk28j8FG19V";
const OUTSIDE_ROW: &str = "Another wallet's address…";
const PASSWORD: &str = "Kp4!zW9#mQ2x";
const NAME_TAKEN: &str = "This name is taken. Checking names costs nothing.";
const NAME_UNKNOWN: &str = "Couldn't check this name right now. The network checks it when you create, and a taken name costs nothing.";
const NOTE: &str =
    "The creation fee is not refundable. The name and decimals can never be changed.";
const WATCH_ONLY: &str = "This is a watch-only wallet, so it can't create or mint assets.";

fn addr(a: &str) -> Address {
    Address::parse(a, &Params::MAINNET).expect("a mainnet vector")
}

fn choice(a: &str, label: Option<&str>, imported: bool) -> AssetOwnerChoice {
    AssetOwnerChoice {
        address: addr(a),
        label: label.map(str::to_owned),
        first: label == Some("Your first address"),
        imported,
    }
}

/// The first address, an imported one with a label, and one without.
fn wallet() -> Vec<AssetOwnerChoice> {
    vec![
        choice(FIRST, Some("Your first address"), false),
        choice(BACKUP, Some("Backup wallet"), true),
        choice(PLAIN, None, false),
    ]
}

// ── the fake doors ──────────────────────────────────────────────────────────

type DraftDone = Box<dyn FnOnce(Result<AssetCreateDraft, CoreError>) + Send + 'static>;
type NameDone = Box<dyn FnOnce(NameStatus) + Send + 'static>;
type SavedDone = Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>;

#[derive(Default)]
struct Calls {
    /// What the owner rows answer with.
    choices: Option<Result<Vec<AssetOwnerChoice>, CoreError>>,
    /// Every draft asked for, with the completions held back.
    drafts: Vec<AssetCreateRequest>,
    hold_drafts: bool,
    held_drafts: Vec<DraftDone>,
    /// The next drafts are refused with this.
    refuse: Option<CoreError>,
    /// Core's draft, changed before it lands.
    twist: Option<fn(&mut AssetCreateDraft)>,
    /// The Settings switch, and every position written to it.
    name_check: bool,
    written: Vec<bool>,
    hold_writes: bool,
    held_writes: Vec<SavedDone>,
    refuse_write: bool,
    /// The refreshes, with the completions held back.
    refreshes: usize,
    held_refreshes: Vec<Box<dyn FnOnce() + Send + 'static>>,
    /// Every question about a name, `(name, the explorer too)`.
    asked: Vec<(String, bool)>,
    hold_names: bool,
    held_names: Vec<(String, NameDone)>,
    /// What the local list and the explorer answer.
    local_taken: Vec<String>,
    explorer: Option<NameStatus>,
    stops: usize,
}

struct Fake(Mutex<Calls>);

impl Fake {
    fn new(choices: Vec<AssetOwnerChoice>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Calls {
            choices: Some(Ok(choices)),
            ..Calls::default()
        })))
    }
    fn calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.0.lock().unwrap()
    }
    /// From now on, the draft is refused with this Core sentence.
    fn refuse(&self, msg: &str) {
        self.calls().refuse = Some(CoreError::Other(msg.to_owned()));
    }
    /// The requests Review fired so far.
    fn drafts(&self) -> Vec<AssetCreateRequest> {
        self.calls().drafts.clone()
    }
    /// The questions that went to the explorer.
    fn explorer_asked(&self) -> Vec<String> {
        let asked = &self.calls().asked;
        asked
            .iter()
            .filter(|(_, ask)| *ask)
            .map(|(n, _)| n.clone())
            .collect()
    }
    /// The oldest held draft lands.
    fn land_draft(&self) {
        let (done, req) = {
            let mut c = self.calls();
            let n = c.drafts.len() - c.held_drafts.len();
            (c.held_drafts.remove(0), c.drafts[n].clone())
        };
        done(Ok(fixture_draft(&req, 1)));
    }
    /// The oldest held question about `name` is answered.
    fn answer_name(&self, name: &str, status: NameStatus) {
        let done = {
            let mut c = self.calls();
            let i = c
                .held_names
                .iter()
                .position(|(n, _)| n == name)
                .expect("the name was asked about");
            c.held_names.remove(i).1
        };
        done(status);
    }
}

impl AssetCreateDoor for Fake {
    fn owner_choices(
        &self,
        done: Box<dyn FnOnce(Result<Vec<AssetOwnerChoice>, CoreError>) + Send + 'static>,
    ) {
        let c = self.calls().choices.clone();
        done(c.unwrap());
    }
    fn draft(&self, req: AssetCreateRequest, done: DraftDone) {
        let mut c = self.calls();
        c.drafts.push(req.clone());
        if c.hold_drafts {
            c.held_drafts.push(done);
            return;
        }
        let res = match c.refuse.clone() {
            Some(e) => Err(e),
            None => {
                let mut d = fixture_draft(&req, c.drafts.len() as u64);
                if let Some(twist) = c.twist {
                    twist(&mut d);
                }
                Ok(d)
            }
        };
        drop(c);
        done(res);
    }
    fn name_check_enabled(&self, done: Box<dyn FnOnce(bool) + Send + 'static>) {
        let on = self.calls().name_check;
        done(on);
    }
    fn names_refresh(&self, done: Box<dyn FnOnce() + Send + 'static>) {
        let mut c = self.calls();
        c.refreshes += 1;
        c.held_refreshes.push(done);
    }
    fn name_status(&self, name: String, ask_explorer: bool, done: NameDone) {
        let mut c = self.calls();
        c.asked.push((name.clone(), ask_explorer));
        if c.hold_names {
            c.held_names.push((name, done));
            return;
        }
        let status = if c.local_taken.contains(&name) {
            NameStatus::Taken
        } else if ask_explorer {
            c.explorer.unwrap_or(NameStatus::Unknown)
        } else {
            NameStatus::Unknown
        };
        drop(c);
        done(status);
    }
    fn set_name_check(&self, on: bool, done: SavedDone) {
        let mut c = self.calls();
        c.written.push(on);
        if c.hold_writes {
            c.held_writes.push(done);
            return;
        }
        let res = if c.refuse_write {
            Err(CoreError::Other("disk".to_owned()))
        } else {
            c.name_check = on;
            Ok(())
        };
        drop(c);
        done(res);
    }
    fn stop_explorer(&self) {
        self.calls().stops += 1;
    }
}

/// What Core drafts for `req`.
fn fixture_draft(req: &AssetCreateRequest, id: u64) -> AssetCreateDraft {
    let owner = match &req.owner {
        OwnerChoice::Address(a) => addr(a),
        OwnerChoice::New => addr(PLAIN),
    };
    let target = match &req.target {
        TargetChoice::Address(a) => addr(a),
        TargetChoice::SameAsOwner => owner.clone(),
    };
    let target_in_wallet = target != addr(OUTSIDE);
    AssetCreateDraft {
        draft: Draft {
            id: DraftId(id),
            inputs: vec![],
            outputs: vec![],
            miner_fee_sats: 1_234,
            special_fee_sats: Some(10_000_000_000),
            size_bytes: 250,
            warnings: vec![
                "creating this asset costs 100 RTM in network fees on top of the miner fee"
                    .to_owned(),
                "a warning the user should read".to_owned(),
            ],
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
        target_in_wallet,
        fee_rtm: 100,
    }
}

/// The sheet's door: what it confirmed, and the window it reports.
#[derive(Default)]
struct Sheet {
    confirms: Mutex<Vec<DraftId>>,
    unlocked: Mutex<Vec<DraftId>>,
    retries: Mutex<usize>,
    status: Mutex<Option<LockStatus>>,
}

impl ReviewDoor for Sheet {
    fn draft_send(
        &self,
        _req: SendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        *self.retries.lock().unwrap() += 1;
    }
    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        *self.retries.lock().unwrap() += 1;
    }
    fn confirm(
        &self,
        id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.confirms.lock().unwrap().push(id);
    }
    fn lock_status(
        &self,
        on_done: Box<dyn FnOnce(Result<LockStatus, CoreError>) + Send + 'static>,
    ) {
        let st = *self.status.lock().unwrap();
        if let Some(st) = st {
            on_done(Ok(st));
        }
    }
    fn confirm_unlocked(
        &self,
        id: DraftId,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.unlocked.lock().unwrap().push(id);
    }
}

// ── the app ────────────────────────────────────────────────────────────────

struct Rig {
    app: Rc<rl_gui::App>,
    vm: Rc<Mutex<AppVm>>,
    fake: Arc<Fake>,
    sheet: Arc<Sheet>,
    review: Arc<Mutex<ReviewVm>>,
    send: Arc<Mutex<SendVm>>,
}

/// The production wiring with the fake doors, on the Assets screen. The form
/// with a list open and its notes is ~1400px tall and the testing backend
/// only yields visible elements: the window holds all of it (the fit test
/// and the shots cover the real sizes).
fn setup(choices: Vec<AssetOwnerChoice>) -> Rig {
    setup_at(choices, Screen::Assets)
}

/// [`setup`] opened on `start` instead of the Assets screen (P6-X105: the
/// onboarding services tests start on that screen).
fn setup_at(choices: Vec<AssetOwnerChoice>, start: Screen) -> Rig {
    // Once for the test's thread (some tests build more than one app).
    thread_local!(static BACKEND: () = init_no_event_loop());
    BACKEND.with(|()| ());
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        start,
    )));
    let fake = Fake::new(choices);
    {
        let mut v = vm.lock().unwrap();
        v.start();
        v.set_gui_settings(Chain::Mainnet, false);
        v.set_asset_create_door(fake.clone());
    }
    vm::wire(&app, &vm);
    let sheet = Arc::new(Sheet::default());
    let d: Arc<dyn ReviewDoor> = sheet.clone();
    let (send, review) = vm::wire_send(&app, Chain::Mainnet, d.clone(), Some(&vm));
    vm.lock().unwrap().set_asset_review(review.clone());
    vm::assets::wire_asset_send(&app, &vm, &review, &d);
    let rig = Rig {
        app,
        vm,
        fake,
        sheet,
        review,
        send,
    };
    rig.size(1024.0, 1600.0);
    rig.tick(2);
    rig
}

impl Rig {
    /// The form open with the wallet's three rows.
    fn form() -> Self {
        let rig = setup(wallet());
        rig.open_form();
        rig
    }

    /// The form open and whole: Review is on.
    fn filled() -> Self {
        let rig = Self::form();
        rig.fill();
        rig
    }

    /// Review pressed and its draft landed: the sheet is open.
    fn on_sheet() -> Self {
        let rig = Self::filled();
        rig.review();
        assert_eq!(rig.route(), Screen::SendReview, "the sheet opened");
        rig
    }

    fn size(&self, width: f32, height: f32) {
        self.app
            .window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width,
                height,
            }));
    }

    /// `n` auto-lock ticks (200 ms each): each drains the results.
    fn tick(&self, n: usize) {
        for _ in 0..n {
            mock_elapsed_time(Duration::from_millis(200));
        }
    }

    fn route(&self) -> Screen {
        let r = self.vm.lock().unwrap().route();
        assert_eq!(self.app.get_route_mirror(), r.discriminant(), "shown route");
        r
    }

    fn shown(&self, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
        let l = label.to_owned();
        self.app
            .root_element()
            .query_descendants()
            .match_predicate(move |e| {
                e.accessible_role() == Some(role)
                    && e.accessible_label().is_some_and(|x| x.as_str() == l)
            })
            .find_first()
    }

    fn get(&self, label: &str, role: AccessibleRole) -> ElementHandle {
        self.shown(label, role)
            .unwrap_or_else(|| panic!("no visible {role:?} labelled {label:?}"))
    }

    fn says(&self, text: &str) -> bool {
        let t = text.to_owned();
        self.app
            .root_element()
            .query_descendants()
            .match_predicate(move |e| e.accessible_label().is_some_and(|x| x.as_str() == t))
            .find_first()
            .is_some()
    }

    fn button(&self, label: &str) -> ElementHandle {
        self.get(label, AccessibleRole::Button)
    }

    fn press(&self, label: &str) {
        click(self.app.as_ref(), &self.button(label));
        self.tick(1);
    }

    /// The LAST button with this label: the popup's `Cancel` sits later in
    /// the traversal than the form's own (covered) one.
    fn press_last(&self, label: &str) {
        let l = label.to_owned();
        let all: Vec<ElementHandle> = self
            .app
            .root_element()
            .query_descendants()
            .match_predicate(move |e| {
                e.accessible_role() == Some(AccessibleRole::Button)
                    && e.accessible_label().is_some_and(|x| x.as_str() == l)
            })
            .find_all();
        let last = all.into_iter().last().expect("a button");
        click(self.app.as_ref(), &last);
        self.tick(1);
    }

    /// The `AssetCreate` global mirror (headless assertions read state here).
    fn g(&self) -> rl_gui::AssetCreate<'_> {
        self.app.global::<rl_gui::AssetCreate>()
    }

    /// A click on the rail.
    fn rail(&self, item: &str, screen: Screen) {
        click(self.app.as_ref(), &self.get(item, AccessibleRole::ListItem));
        self.tick(2);
        assert_eq!(self.route(), screen);
    }

    fn open_form(&self) {
        self.press("Create asset");
        self.tick(4);
        assert_eq!(self.route(), Screen::AssetCreate);
    }

    /// Type into the labelled box, key by key.
    fn enter(&self, label: &str, text: &str) {
        type_into(
            self.app.as_ref(),
            &self.get(label, AccessibleRole::TextInput),
            text,
        );
        self.tick(1);
    }

    /// The box's error line, as a screen reader hears it.
    fn error(&self, label: &str) -> String {
        self.get(label, AccessibleRole::TextInput)
            .accessible_description()
            .unwrap_or_default()
            .to_string()
    }

    fn value(&self, label: &str) -> String {
        self.get(label, AccessibleRole::TextInput)
            .accessible_value()
            .unwrap_or_default()
            .to_string()
    }

    fn fill(&self) {
        self.enter("Name", "RLTEST.5");
        self.enter("Decimals", "2");
        self.enter("Amount per mint", "1000");
        self.enter("Number of mints", "3");
        assert!(self.review_on(), "the whole form turns Review on");
    }

    /// Open a picker and press one of its rows.
    fn pick(&self, picker: &str, row: &str) {
        click(
            self.app.as_ref(),
            &self.get(picker, AccessibleRole::Combobox),
        );
        self.tick(1);
        click(self.app.as_ref(), &self.get(row, AccessibleRole::ListItem));
        self.tick(1);
    }

    fn outside(&self, address: &str) {
        self.pick("Mint to", OUTSIDE_ROW);
        self.enter("Address outside this wallet", address);
    }

    fn review_on(&self) -> bool {
        self.button("Review").accessible_enabled() == Some(true)
    }

    /// Press Review and let every answer land.
    fn review(&self) {
        self.press("Review");
        self.tick(4);
    }

    fn key(&self, k: impl Into<slint::SharedString>) {
        press_key(self.app.as_ref(), k);
        self.tick(1);
    }

    /// A press at a point of the window, whatever is there.
    fn press_at(&self, x: f32, y: f32) {
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        let w = self.app.window();
        w.dispatch_event(WindowEvent::PointerMoved { position });
        w.dispatch_event(WindowEvent::PointerPressed { position, button });
        w.dispatch_event(WindowEvent::PointerReleased { position, button });
        self.tick(1);
    }

    fn rows(&self) -> Vec<(String, String)> {
        let rows = self.app.global::<rl_gui::SendReview>().get_issue_rows();
        (0..rows.row_count())
            .map(|i| {
                let r = rows.row_data(i).unwrap();
                (r.label.to_string(), r.value.to_string())
            })
            .collect()
    }

    fn row(&self, label: &str) -> Option<String> {
        self.rows()
            .into_iter()
            .find(|(l, _)| l == label)
            .map(|(_, v)| v)
    }

    fn password(&self) {
        self.enter("Password", PASSWORD);
    }

    /// The password typed and Confirm pressed.
    fn confirm(&self) {
        self.password();
        self.press("Create asset");
    }

    fn confirms(&self) -> Vec<DraftId> {
        self.sheet.confirms.lock().unwrap().clone()
    }

    /// The confirm's result, as the event loop delivers it.
    fn land(&self, id: DraftId, res: Result<Txid, CoreError>) {
        let tx = self.vm.lock().unwrap().results_sender();
        let door: Arc<dyn ReviewDoor> = self.sheet.clone();
        vm::send::land_confirm(
            &self.app,
            &self.review,
            &self.send,
            &door,
            Some(&tx),
            id,
            res,
        );
        self.tick(2);
    }

    /// Confirm pressed and its result landed.
    fn confirmed(&self, res: Result<Txid, CoreError>) {
        self.confirm();
        let id = *self.confirms().last().expect("a confirm went out");
        self.land(id, res);
    }

    fn toast(&self) -> String {
        self.app.get_toast_message().to_string()
    }

    /// The sheet holds nothing of a create.
    fn assert_sheet_empty(&self, what: &str) {
        let r = self.review.lock().unwrap();
        assert!(r.draft_id().is_none(), "{what}: no draft");
        assert!(r.issue().is_none() && !r.is_asset(), "{what}: no context");
        let g = self.app.global::<rl_gui::SendReview>();
        assert!(g.get_password().is_empty(), "{what}: no password");
        assert!(!g.get_sheet_open() || r.draft_id().is_some(), "{what}");
        assert_eq!(g.get_issue_rows().row_count(), 0, "{what}: no rows");
    }

    /// The strip's padlock, then the lock screen.
    fn lock(&self) {
        let pad = self
            .shown("Lock wallet", AccessibleRole::Button)
            .or_else(|| self.shown("Wallet locked", AccessibleRole::Button))
            .expect("the strip's lock button");
        click(self.app.as_ref(), &pad);
        self.tick(2);
        assert_eq!(self.route(), Screen::Lock);
    }

    /// The lock screen's own form, and Core's answer.
    fn unlock(&self) {
        self.enter("Password", PASSWORD);
        self.press("Unlock");
        let tx = self.vm.lock().unwrap().results_sender();
        let _ = tx.send(VmResult::Unlock(Ok(())));
        self.tick(4);
    }

    /// Tab until the one focus ring marks `el`.
    fn tab_to(&self, el: &ElementHandle, what: &str) {
        let at = Bx::of(el);
        for _ in 0..40 {
            press_key(self.app.as_ref(), Key::Tab);
            mock_elapsed_time(Duration::from_millis(10));
            if rings(self.app.as_ref())
                .first()
                .is_some_and(|b| b.marks(&at))
            {
                return;
            }
        }
        panic!("Tab never reached {what}");
    }
}

fn rejected(reason: &str) -> CoreError {
    CoreError::BroadcastRejected {
        reason: reason.to_owned(),
        fee: false,
    }
}

const TAKEN_BY_NETWORK: &str = "The name RLTEST.5 already exists on the network. Nothing was spent. Pick another name and try again.";

// ── 1. the form ─────────────────────────────────────────────────────────────

/// The button opens the form (route 25), the owner rows land (the first row
/// is the default), and Back returns to the list.
#[test]
fn create_button_opens_the_form_and_back_returns() {
    let rig = setup(wallet());
    assert_eq!(rig.route(), Screen::Assets);
    rig.open_form();
    assert!(rig.says("Create asset"), "the page title");
    rig.get("Name", AccessibleRole::TextInput);
    assert_eq!(
        rig.g().get_owner_title().as_str(),
        "Your first address",
        "the first row is the default owner"
    );
    rig.press("Back");
    rig.tick(2);
    assert_eq!(rig.route(), Screen::Assets);
}

/// The name's live 1.4 check (too short, a reserved name, and a valid one
/// clearing it) — the spec-4 sentences, verbatim.
#[test]
fn name_field_shows_the_spec_sentences() {
    let rig = Rig::form();
    rig.enter("Name", "ab");
    assert_eq!(
        rig.error("Name"),
        "Use 3 to 128 characters: A-Z, 0-9, dot or underscore."
    );
    rig.enter("Name", "RTM");
    assert_eq!(rig.error("Name"), "This name is reserved.");
    rig.enter("Name", "RLTEST.5");
    assert_eq!(rig.error("Name"), "");
}

#[test]
fn decimals_field_check() {
    let rig = Rig::form();
    rig.enter("Decimals", "9");
    assert_eq!(rig.error("Decimals"), "Enter 0 to 8.");
    rig.enter("Decimals", "8");
    assert_eq!(rig.error("Decimals"), "");
}

#[test]
fn amount_field_check() {
    let rig = Rig::form();
    for bad in ["0", "21000000001"] {
        rig.enter("Amount per mint", bad);
        assert_eq!(
            rig.error("Amount per mint"),
            "Enter a whole number from 1 to 21,000,000,000."
        );
    }
    rig.enter("Amount per mint", "1000");
    assert_eq!(rig.error("Amount per mint"), "");
}

#[test]
fn mints_field_check() {
    let rig = Rig::form();
    for bad in ["0", "65536"] {
        rig.enter("Number of mints", bad);
        assert_eq!(
            rig.error("Number of mints"),
            "Enter a number from 1 to 65535."
        );
    }
    rig.enter("Number of mints", "65535");
    assert_eq!(rig.error("Number of mints"), "");
}

/// The hash is counted in bytes, as Core counts it.
#[test]
fn ref_hash_field_check() {
    let rig = Rig::form();
    const TOO_LONG: &str = "The IPFS hash is too long (128 characters at most).";
    for (text, error) in [
        ("q".repeat(129), TOO_LONG),
        ("q".repeat(128), ""),
        ("é".repeat(65), TOO_LONG),
        ("é".repeat(64), ""),
    ] {
        rig.enter("IPFS hash (optional)", &text);
        assert_eq!(rig.error("IPFS hash (optional)"), error);
    }
}

/// Q1: the live line `Maximum supply: {amount} × {mints} mints = {total}
/// {NAME}` while both numbers are in range (and empty otherwise).
#[test]
fn max_supply_line_is_live() {
    let rig = Rig::form();
    rig.enter("Amount per mint", "1000");
    rig.enter("Number of mints", "3");
    assert!(
        rig.says("Maximum supply: 1000 × 3 mints = 3000"),
        "the line renders"
    );
    rig.enter("Name", "RLTEST.5");
    assert!(rig.says("Maximum supply: 1000 × 3 mints = 3000 RLTEST.5"));
    rig.enter("Number of mints", "0");
    assert_eq!(rig.g().get_max_supply().as_str(), "", "a bad number");
    rig.enter("Number of mints", "1");
    rig.enter("Amount per mint", "21000000001");
    assert_eq!(rig.g().get_max_supply().as_str(), "", "over the cap");
}

/// The owner picker — the rows land from the door, a pick changes the box's
/// title, and an imported owner shows the warning.
#[test]
fn owner_picker_rows_selection_and_imported_warning() {
    let rig = Rig::form();
    let g = rig.g();
    const WARNING: &str = "This address was imported, so your recovery phrase can't restore it. Keep the private key you imported: without it, no one can mint this asset.";
    click(
        rig.app.as_ref(),
        &rig.get("Owner address", AccessibleRole::Combobox),
    );
    assert!(g.get_owner_open(), "the list is open");
    for row in [FIRST_ROW, BACKUP_ROW, PLAIN_ROW] {
        rig.get(row, AccessibleRole::ListItem);
    }
    click(
        rig.app.as_ref(),
        &rig.get(BACKUP_ROW, AccessibleRole::ListItem),
    );
    assert!(!g.get_owner_open(), "the list closes on a pick");
    assert_eq!(g.get_owner_title().as_str(), "Backup wallet");
    assert_eq!(g.get_owner_short().as_str(), "R9ToqQ…UrARpy");
    assert!(rig.says(WARNING), "the warning renders");
    // Back to the first row: the warning goes away.
    rig.pick("Owner address", FIRST_ROW);
    assert!(!rig.says(WARNING));
    assert_eq!(g.get_owner_title().as_str(), "Your first address");
    // A row without a label is its short address.
    rig.pick("Owner address", PLAIN_ROW);
    assert_eq!(g.get_owner_title().as_str(), PLAIN_ROW);
}

/// Q5: a wallet of imported keys only has no `New address` button at all
/// (its first row is the first imported address).
#[test]
fn imported_only_wallet_has_no_new_address() {
    let rig = setup(vec![
        choice(FIRST, Some("Your first address"), true),
        choice(BACKUP, Some("Backup wallet"), true),
    ]);
    rig.open_form();
    assert!(rig.shown("New address", AccessibleRole::Button).is_none());
    assert_eq!(rig.g().get_owner_title().as_str(), "Your first address");
}

/// Q3: the Mint-to picker — the owner is the default, the wallet addresses
/// are rows, and the last row reveals the outside-address field.
#[test]
fn mint_to_picker_defaults_to_owner_and_picks_rows() {
    let rig = Rig::form();
    let g = rig.g();
    assert_eq!(g.get_target_title().as_str(), "Same as owner");
    rig.pick("Mint to", BACKUP_ROW);
    assert!(!g.get_target_open());
    assert_eq!(g.get_target_title().as_str(), "Backup wallet");
    rig.pick("Mint to", OUTSIDE_ROW);
    rig.get("Address outside this wallet", AccessibleRole::TextInput);
    assert_eq!(g.get_target_title().as_str(), OUTSIDE_ROW);
}

/// Item 1 of the AS9a review: nothing the user never entered becomes a
/// value. Each box emptied alone turns Review off, and a press there asks
/// Core nothing.
#[test]
fn each_empty_box_alone_keeps_review_off() {
    let rig = Rig::form();
    assert!(!rig.review_on(), "the empty form");
    rig.fill();
    for (label, text) in [
        ("Name", "RLTEST.5"),
        ("Decimals", "2"),
        ("Amount per mint", "1000"),
        ("Number of mints", "3"),
    ] {
        rig.enter(label, "");
        assert_eq!(rig.value(label), "");
        click_disabled(rig.app.as_ref(), &rig.button("Review"));
        rig.tick(2);
        assert!(rig.fake.drafts().is_empty(), "{label} empty: no draft");
        rig.enter(label, text);
        assert!(rig.review_on(), "{label} back");
    }
    rig.enter("Amount per mint", "0");
    assert!(!rig.review_on(), "a bad amount");
}

/// Item 5: a wallet that cannot create says so on the form at once.
#[test]
fn a_watch_only_wallet_says_so() {
    let rig = setup(wallet());
    rig.fake.calls().choices = Some(Err(CoreError::Other(WATCH_ONLY.to_owned())));
    rig.open_form();
    assert!(rig.says(WATCH_ONLY));
    rig.enter("Name", "RLTEST.5");
    rig.enter("Decimals", "2");
    rig.enter("Amount per mint", "1000");
    rig.enter("Number of mints", "3");
    assert!(rig.says(WATCH_ONLY), "typing changes nothing");
    click_disabled(rig.app.as_ref(), &rig.button("Review"));
    rig.tick(2);
    assert!(rig.fake.drafts().is_empty());
}

/// Item 7: the rows move between two visits; a pick stays on its address.
#[test]
fn a_pick_keeps_its_address_when_the_rows_move() {
    let rig = Rig::filled();
    rig.pick("Owner address", BACKUP_ROW);
    rig.pick("Mint to", PLAIN_ROW);
    rig.press("Back");
    rig.tick(2);
    let mut moved = wallet();
    moved.insert(1, choice(OUTSIDE, Some("Newest"), false));
    rig.fake.calls().choices = Some(Ok(moved));
    rig.open_form();
    assert_eq!(rig.g().get_owner_title().as_str(), "Backup wallet");
    rig.review();
    let d = rig.fake.drafts();
    assert_eq!(d[0].owner, OwnerChoice::Address(BACKUP.to_owned()));
    assert_eq!(d[0].target, TargetChoice::Address(PLAIN.to_owned()));
}

// ── 2. the outside address and its popup ────────────────────────────────────

/// Q3: an invalid outside address shows its error, a valid one opens the
/// confirm popup on Review; Cancel leaves it unconfirmed; `Use this address`
/// confirms and continues straight into the review.
#[test]
fn outside_address_popup_confirm_cancels_and_confirms() {
    let rig = Rig::filled();
    let g = rig.g();
    rig.outside("not-an-address");
    assert_ne!(rig.error("Address outside this wallet"), "");
    assert!(!rig.review_on());
    rig.enter("Address outside this wallet", OUTSIDE);
    assert_eq!(rig.error("Address outside this wallet"), "");
    rig.review();
    assert!(g.get_popup_open(), "the warning popup is up");
    assert!(rig.says("Mint to another wallet?"), "the popup title");
    assert!(rig.says(
        "Tokens minted to an address outside this wallet belong to whoever holds that address. This wallet can't see or move them."
    ));
    assert!(rig.fake.drafts().is_empty(), "nothing fired");
    rig.press_last("Cancel");
    assert!(!g.get_popup_open());
    assert!(!g.get_outside_done());
    assert_eq!(rig.route(), Screen::AssetCreate, "the popup's Cancel only");
    rig.review();
    assert!(g.get_popup_open(), "still unconfirmed");
    rig.press("Use this address");
    rig.tick(3);
    let drafts = rig.fake.drafts();
    assert_eq!(drafts.len(), 1, "the draft fired on the confirm");
    assert_eq!(drafts[0].target, TargetChoice::Address(OUTSIDE.to_owned()));
    assert_eq!(rig.route(), Screen::SendReview);
    // The sheet says where the mints go, and the form that it is confirmed.
    assert_eq!(
        rig.row("Mint to").as_deref(),
        Some("R9eRbJ…8FG19V · outside this wallet")
    );
    rig.press("Cancel");
    assert_eq!(rig.route(), Screen::AssetCreate);
    assert!(rig.says("Outside this wallet"), "the done line");
    rig.review();
    assert!(!g.get_popup_open(), "confirmed stays confirmed");
    assert_eq!(rig.fake.drafts().len(), 2);
}

/// Item 6 (and 2): an edit after the confirm, and a move of the picker away
/// and back, both ask again; nothing fires without the new answer.
#[test]
fn an_edit_or_a_moved_row_after_the_confirm_asks_again() {
    let rig = Rig::filled();
    let g = rig.g();
    rig.outside(OUTSIDE);
    rig.review();
    rig.press("Use this address");
    rig.tick(3);
    rig.press("Cancel");
    assert!(g.get_outside_done());

    // Edited, and edited back: the typed text is the same again.
    click(
        rig.app.as_ref(),
        &rig.get("Address outside this wallet", AccessibleRole::TextInput),
    );
    press_key(rig.app.as_ref(), Key::End);
    press_key(rig.app.as_ref(), Key::Backspace);
    type_keys_focused(rig.app.as_ref(), "V");
    rig.tick(1);
    assert_eq!(rig.value("Address outside this wallet"), OUTSIDE);
    assert!(!g.get_outside_done(), "the edit took the confirm back");
    rig.review();
    assert!(g.get_popup_open());
    assert_eq!(rig.fake.drafts().len(), 1, "only the first one");
    rig.press("Use this address");
    rig.tick(3);
    assert_eq!(rig.fake.drafts().len(), 2);
    rig.press("Cancel");

    // Away and back.
    rig.pick("Mint to", "Same as owner");
    rig.pick("Mint to", OUTSIDE_ROW);
    assert!(!g.get_outside_done());
    assert_eq!(rig.value("Address outside this wallet"), "", "an empty box");
    assert!(!rig.review_on());
    rig.enter("Address outside this wallet", OUTSIDE);
    rig.review();
    assert!(g.get_popup_open());
    assert_eq!(rig.fake.drafts().len(), 2);
}

/// Item 3: the popup takes the pointer and the keyboard, its confirm is only
/// for the address it asked about, and Escape is its Cancel.
#[test]
fn the_popup_is_modal() {
    let rig = Rig::filled();
    let g = rig.g();
    rig.outside(OUTSIDE);
    let box_at = |label: &str, role: AccessibleRole| {
        let e = rig.get(label, role);
        let (p, s) = (e.absolute_position(), e.size());
        (p.x + s.width / 2.0, p.y + s.height / 2.0)
    };
    let mint_to = box_at("Mint to", AccessibleRole::Combobox);
    let toggle = box_at("Allow changes later", AccessibleRole::Switch);
    rig.review();
    assert!(g.get_popup_open());
    // Presses on what is beneath do nothing.
    rig.press_at(mint_to.0, mint_to.1);
    assert!(!g.get_target_open(), "the Mint-to box beneath");
    rig.press_at(toggle.0, toggle.1);
    assert!(!g.get_updatable(), "the toggle beneath");
    assert!(g.get_popup_open());
    // Keys do not reach the box beneath.
    type_keys_focused(rig.app.as_ref(), "X");
    rig.tick(1);
    assert_eq!(rig.value("Address outside this wallet"), OUTSIDE);
    // Return is on Cancel, the safe answer.
    rig.review_popup_return();
    assert!(rig.fake.drafts().is_empty(), "nothing fired");
    // Escape is Cancel too, and leaves the page alone.
    rig.review();
    assert!(g.get_popup_open());
    rig.key(Key::Escape);
    assert!(!g.get_popup_open());
    assert_eq!(rig.route(), Screen::AssetCreate);
    rig.key(Key::Escape);
    assert_eq!(rig.route(), Screen::Assets);
    assert!(rig.fake.drafts().is_empty());
}

impl Rig {
    /// Return with the popup up: its focused Cancel closes it.
    fn review_popup_return(&self) {
        self.key(Key::Return);
        assert!(!self.g().get_popup_open(), "Return cancelled the popup");
        assert!(!self.g().get_outside_done());
    }
}

/// Item 11: one of the wallet's own addresses is not outside it: its row is
/// picked, with no popup.
#[test]
fn an_own_address_typed_outside_picks_its_row() {
    let rig = Rig::filled();
    rig.outside(BACKUP);
    assert_eq!(rig.g().get_target_title().as_str(), "Backup wallet");
    assert!(
        rig.shown("Address outside this wallet", AccessibleRole::TextInput)
            .is_none()
    );
    rig.review();
    assert!(!rig.g().get_popup_open());
    assert_eq!(
        rig.fake.drafts()[0].target,
        TargetChoice::Address(BACKUP.to_owned())
    );
    assert_eq!(
        rig.row("Mint to").as_deref(),
        Some(BACKUP_ROW),
        "labelled, not outside"
    );
}

/// Item 10: a script address, the zero hash and another network's address
/// are refused on the form.
#[test]
fn an_address_no_mint_can_pay_is_refused_on_the_form() {
    let rig = Rig::filled();
    rig.pick("Mint to", OUTSIDE_ROW);
    for bad in [
        "7SVxdgcMR1HAUQrMbKTE7MrY4m3NmuyV5U",
        "R9HC5WtHbpoa51NCUAz86XLCmGTbkf45NT",
        "yLQkj9a5TNjotA96dLkkEuc67JzLvi9DbJ",
    ] {
        rig.enter("Address outside this wallet", bad);
        assert_ne!(rig.error("Address outside this wallet"), "", "{bad}");
        assert!(!rig.review_on(), "{bad}");
    }
    rig.enter("Address outside this wallet", OUTSIDE);
    assert!(rig.review_on());
}

/// Item 8: an open list closes with its page and takes no Escape elsewhere.
#[test]
fn escape_elsewhere_is_not_the_forms() {
    let rig = Rig::form();
    click(
        rig.app.as_ref(),
        &rig.get("Owner address", AccessibleRole::Combobox),
    );
    rig.tick(1);
    assert!(rig.g().get_owner_open());
    rig.key(Key::Escape);
    assert!(!rig.g().get_owner_open(), "the list first");
    assert_eq!(rig.route(), Screen::AssetCreate);
    // Open again, then leave through the strip.
    click(
        rig.app.as_ref(),
        &rig.get("Owner address", AccessibleRole::Combobox),
    );
    rig.tick(1);
    rig.press("Home");
    assert_eq!(rig.route(), Screen::Home);
    assert!(!rig.g().get_owner_open(), "closed with the page");
    rig.rail("Assets", Screen::Assets);
    rig.open_form();
    click(
        rig.app.as_ref(),
        &rig.get("Owner address", AccessibleRole::Combobox),
    );
    rig.tick(1);
    rig.lock();
    assert!(!rig.g().get_owner_open(), "closed with the lock");
}

// ── 3. Review: the draft ────────────────────────────────────────────────────

/// Review calls `draft_asset_create` with the request the form holds (the
/// updatable toggle, the reference hash, the picked owner row) and shows the
/// fee line from the draft.
#[test]
fn review_fires_draft_with_the_right_request() {
    let rig = Rig::filled();
    rig.enter("IPFS hash (optional)", "ipfs://x");
    assert!(!rig.g().get_updatable(), "default off");
    click(
        rig.app.as_ref(),
        &rig.get("Allow changes later", AccessibleRole::Switch),
    );
    rig.pick("Owner address", BACKUP_ROW);
    rig.review();
    let drafts = rig.fake.drafts();
    assert_eq!(drafts.len(), 1, "the review fired once");
    let req = &drafts[0];
    assert_eq!(req.name, "RLTEST.5");
    assert_eq!(req.decimals, 2);
    assert_eq!(req.amount_per_mint, 1_000);
    assert_eq!(req.max_mints, 3);
    assert!(req.updatable, "the toggle went into the request");
    assert_eq!(req.reference_hash, "ipfs://x");
    assert_eq!(req.owner, OwnerChoice::Address(BACKUP.to_owned()));
    assert_eq!(req.target, TargetChoice::SameAsOwner);
    assert!(!rig.g().get_in_flight());
    rig.press("Cancel");
    assert!(rig.says(
        "Creating costs 100 RTM. Each mint costs 100 RTM more. The network sets this fee. Names are first come, first served."
    ));
}

/// Item 6: the other owner and target choices in a fired request.
#[test]
fn new_owner_and_wallet_target_reach_the_request() {
    let rig = Rig::filled();
    rig.press("New address");
    assert_eq!(rig.g().get_owner_title().as_str(), "New address");
    rig.pick("Mint to", BACKUP_ROW);
    rig.review();
    let d = rig.fake.drafts();
    assert_eq!(d[0].owner, OwnerChoice::New);
    assert_eq!(d[0].target, TargetChoice::Address(BACKUP.to_owned()));
}

/// P6-X153 (the owner, 12-01): while the wallet's first scan runs Review is
/// greyed, its hover and its Tab stop say why, and nothing is drafted; it is
/// on again by itself when the scan is through.
#[test]
fn review_says_why_it_is_off_while_the_first_scan_runs() {
    let say = "The wallet is still syncing. You can create an asset once it is synced.";
    let rig = Rig::filled();
    let scan = |on: bool| {
        rig.vm.lock().unwrap().set_first_scan_seam(Some(on));
        rig.tick(1);
    };
    let point = |x: f32, y: f32| {
        let position = slint::LogicalPosition::new(x, y);
        rig.app
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        rig.tick(3);
    };
    let box_shown = || rig.shown(say, AccessibleRole::Text);
    let zone = || rig.shown(say, AccessibleRole::ContentInfo);
    assert!(zone().is_none(), "nothing to explain");

    scan(true);
    assert!(!rig.review_on(), "greyed");
    assert!(zone().is_some(), "the Tab stop carries the sentence");
    assert!(box_shown().is_none(), "no box before a hover");
    let review = rig.button("Review");
    let (at, size) = (review.absolute_position(), review.size());
    point(at.x + size.width / 2.0, at.y + size.height / 2.0);
    let tip = box_shown().expect("the hover says why");
    let (tp, ts) = (tip.absolute_position(), tip.size());
    assert!(
        tp.x >= 0.0 && tp.x + ts.width <= 1024.5 && tp.y >= 0.0 && tp.y + ts.height <= 1600.5,
        "the box stays in the window: {tp:?} {ts:?}"
    );
    click_disabled(rig.app.as_ref(), &rig.button("Review"));
    rig.tick(3);
    assert!(rig.fake.drafts().is_empty(), "no draft");
    point(2.0, 2.0);
    assert!(box_shown().is_none(), "off the button: gone");

    scan(false);
    assert!(rig.review_on(), "on again by itself");
    assert!(zone().is_none());
    rig.review();
    assert_eq!(rig.fake.drafts().len(), 1);
}

/// Item 6: while a draft is out Review is off (one press, one draft), and a
/// second press or Return asks nothing.
#[test]
fn a_double_press_on_review_drafts_once() {
    let rig = Rig::filled();
    rig.fake.calls().hold_drafts = true;
    let review = rig.button("Review");
    click(rig.app.as_ref(), &review);
    review.mock_single_click(PointerEventButton::Left);
    rig.tick(3);
    assert!(rig.g().get_in_flight());
    assert_eq!(rig.fake.drafts().len(), 1);
    click_disabled(rig.app.as_ref(), &rig.button("Review"));
    rig.key(Key::Return);
    assert_eq!(rig.fake.drafts().len(), 1);
    assert_eq!(rig.fake.calls().asked.len(), 4 + 2 + 1, "typed, then once");
    rig.fake.land_draft();
    rig.tick(2);
    assert_eq!(rig.route(), Screen::SendReview);
}

/// Items 4 and 6: an edit while the draft is out ends that press. The late
/// draft (for the OLD values) opens nothing and leaves nothing behind, and
/// the next press drafts the new ones.
#[test]
fn a_draft_for_edited_fields_opens_nothing() {
    let rig = Rig::filled();
    rig.fake.calls().hold_drafts = true;
    rig.press("Review");
    rig.tick(3);
    assert_eq!(rig.fake.drafts().len(), 1);
    rig.enter("Amount per mint", "7");
    assert!(rig.review_on(), "Review is free again");
    rig.fake.land_draft();
    rig.tick(3);
    assert_eq!(rig.route(), Screen::AssetCreate, "no sheet for old values");
    rig.assert_sheet_empty("late draft");
    rig.press("Review");
    rig.tick(3);
    assert_eq!(rig.fake.drafts()[1].amount_per_mint, 7);
    rig.fake.land_draft();
    rig.tick(3);
    assert_eq!(rig.route(), Screen::SendReview);
    assert_eq!(rig.row("Amount per mint").as_deref(), Some("7"));
}

/// The form left or the wallet locked while the draft is out: it opens
/// nothing, leaves no context for the next asset sheet, and Review works
/// again on the next visit, with the fields as they were.
#[test]
fn a_draft_that_lands_after_the_form_is_left_opens_nothing() {
    for way in ["back", "escape", "cancel", "lock"] {
        let rig = Rig::filled();
        rig.fake.calls().hold_drafts = true;
        rig.press("Review");
        rig.tick(3);
        assert_eq!(rig.fake.drafts().len(), 1, "{way}");
        match way {
            "back" => rig.press("Back"),
            "escape" => rig.key(Key::Escape),
            "cancel" => rig.press("Cancel"),
            _ => rig.lock(),
        }
        let at = rig.route();
        assert_ne!(at, Screen::AssetCreate, "{way}");
        rig.fake.land_draft();
        rig.tick(3);
        assert_eq!(rig.route(), at, "{way}: no sheet");
        rig.assert_sheet_empty(way);
        if way == "lock" {
            rig.unlock();
            assert_eq!(rig.route(), Screen::AssetCreate, "{way}: back on it");
        } else {
            rig.open_form();
        }
        assert_eq!(rig.value("Name"), "RLTEST.5", "{way}");
        assert!(rig.review_on(), "{way}: Review works again");
        rig.fake.calls().hold_drafts = false;
        rig.review();
        assert_eq!(rig.route(), Screen::SendReview, "{way}");
    }
}

/// Another wallet (or a relaunch into onboarding) empties the form.
#[test]
fn another_network_empties_the_form() {
    let rig = Rig::filled();
    rig.vm
        .lock()
        .unwrap()
        .set_gui_settings(Chain::Regtest, false);
    rig.tick(2);
    rig.press("Back");
    rig.open_form();
    for label in ["Name", "Decimals", "Amount per mint", "Number of mints"] {
        assert_eq!(rig.value(label), "", "{label}");
    }
    assert!(!rig.review_on());
}

/// A refused draft shows Core's sentence inline (S-R1 to S-R7, as Core words
/// them; a refusal with its own type in its words), the form stays with its
/// fields, Review works again, and an edit takes the sentence away.
#[test]
fn a_refused_draft_shows_inline_and_the_form_stays() {
    let cases = [
        "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.",
        "The network has asset creation switched off right now. Try again later.",
        "The network's asset fee is 300 RTM, above this wallet's limit of 255 RTM. Nothing was sent.",
        "Not enough RTM. You need 101 RTM for the fee.",
        WATCH_ONLY,
        "The wallet could not confirm it holds the owner key. Nothing was sent.",
    ];
    let rig = Rig::filled();
    let mut amount = 1_000;
    for s in cases {
        rig.fake.refuse(s);
        rig.review();
        assert_eq!(rig.route(), Screen::AssetCreate, "the form stays");
        assert!(rig.says(s), "{s}");
        assert!(rig.review_on(), "Review turns back on");
        assert_eq!(rig.value("Name"), "RLTEST.5");
        rig.assert_sheet_empty(s);
        amount += 1;
        rig.enter("Amount per mint", &amount.to_string());
        assert!(!rig.says(s), "an edit takes it away");
    }
    // Refusals with a type of their own: their own words, never Core's debug
    // text and never "Send failed".
    for (e, text) in [
        (
            CoreError::CollateralLocked {
                outpoint: rl_core::OutPoint {
                    txid: Txid::of(&[1]),
                    vout: 0,
                },
            },
            "Not enough funds: this send needs the locked smartnode collateral. Unlock it in Tools only if you mean to end that smartnode.",
        ),
        (
            CoreError::StillSyncing,
            "The wallet is still syncing. Wait for sync to finish, then mint.",
        ),
        (
            CoreError::Other(String::new()),
            "The wallet couldn't start the create. Nothing was sent. Try again",
        ),
    ] {
        rig.fake.calls().refuse = Some(e.clone());
        rig.review();
        assert_eq!(rig.route(), Screen::AssetCreate);
        assert!(rig.says(text), "{e:?}: {}", rig.g().get_refusal());
        assert!(rig.review_on(), "{e:?}");
    }
}

// ── 4. the name check ───────────────────────────────────────────────────────

/// Opening the form refreshes the list in the background; typing asks the
/// local list only; Review asks the explorer once. Free lets Review go on
/// and says so on the form.
#[test]
fn the_explorer_is_asked_once_at_review() {
    let rig = setup(wallet());
    {
        let mut c = rig.fake.calls();
        c.name_check = true;
        c.explorer = Some(NameStatus::Free);
    }
    assert_eq!(rig.fake.calls().refreshes, 0);
    rig.open_form();
    assert_eq!(rig.fake.calls().refreshes, 1, "one refresh on opening");
    rig.fill();
    assert!(rig.fake.explorer_asked().is_empty(), "typing is local");
    assert!(
        rig.fake
            .calls()
            .asked
            .contains(&("RLTEST.5".to_owned(), false))
    );
    assert_eq!(rig.g().get_name_note().as_str(), "", "nothing to say yet");
    rig.review();
    assert_eq!(rig.fake.explorer_asked(), ["RLTEST.5"], "once");
    assert_eq!(rig.route(), Screen::SendReview);
    rig.press("Cancel");
    assert!(rig.says("Name looks free."));
    assert_eq!(rig.fake.calls().refreshes, 1, "no second one");
}

/// Unknown keeps Review on and says why.
#[test]
fn an_unknown_name_still_drafts() {
    let rig = setup(wallet());
    rig.fake.calls().name_check = true;
    rig.open_form();
    rig.fill();
    rig.review();
    assert_eq!(rig.route(), Screen::SendReview, "Unknown goes on");
    rig.press("Cancel");
    assert!(rig.says(
        "Couldn't check this name right now. The network checks it when you create, and a taken name costs nothing."
    ));
    assert!(rig.review_on());
}

/// Taken (the explorer's answer, or the local list's while typing) turns
/// Review off until the name changes.
#[test]
fn a_taken_name_blocks_review() {
    let rig = setup(wallet());
    {
        let mut c = rig.fake.calls();
        c.name_check = true;
        c.explorer = Some(NameStatus::Taken);
        c.local_taken = vec!["GOLD".to_owned()];
    }
    rig.open_form();
    rig.fill();
    rig.review();
    assert_eq!(rig.route(), Screen::AssetCreate);
    assert_eq!(rig.error("Name"), NAME_TAKEN);
    assert!(rig.fake.drafts().is_empty(), "no draft for a taken name");
    click_disabled(rig.app.as_ref(), &rig.button("Review"));
    rig.tick(2);
    assert_eq!(rig.fake.explorer_asked().len(), 1);
    // Another name: free again; one on the local list: taken at once.
    rig.enter("Name", "RLTEST.6");
    assert!(rig.error("Name").is_empty() && rig.review_on());
    rig.enter("Name", "GOLD");
    assert_eq!(rig.error("Name"), NAME_TAKEN);
    assert!(!rig.review_on());
    assert_eq!(rig.fake.explorer_asked().len(), 1, "typing is local");
}

/// The list lands after the name was typed: the name is asked about again.
#[test]
fn the_refresh_checks_the_name_that_stands() {
    let rig = setup(wallet());
    rig.fake.calls().name_check = true;
    rig.open_form();
    rig.fill();
    rig.fake.calls().local_taken = vec!["RLTEST.5".to_owned()];
    let done = rig.fake.calls().held_refreshes.remove(0);
    done();
    rig.tick(2);
    assert_eq!(rig.error("Name"), NAME_TAKEN);
    assert!(!rig.review_on());
}

/// A late answer is for the name that was asked about: after an edit it says
/// nothing and fires nothing — while typing and at Review alike.
#[test]
fn a_late_name_answer_for_an_older_name_is_dropped() {
    let rig = setup(wallet());
    {
        let mut c = rig.fake.calls();
        c.name_check = true;
        c.hold_names = true;
    }
    rig.open_form();
    rig.fill();
    rig.enter("Name", "GOLD");
    rig.enter("Name", "GOLDEN");
    rig.fake.answer_name("GOLD", NameStatus::Taken);
    rig.tick(2);
    assert_eq!(rig.error("Name"), "", "an older name");
    assert!(rig.review_on());

    rig.fake.calls().held_names.clear();
    rig.press("Review");
    rig.tick(1);
    assert!(rig.g().get_in_flight(), "the name is being checked");
    assert!(rig.fake.drafts().is_empty(), "the draft waits for it");
    rig.enter("Name", "GOLDEN2");
    for status in [NameStatus::Free, NameStatus::Taken] {
        // The press's question (asked last, with the explorer).
        let done = {
            let mut c = rig.fake.calls();
            let i = c.held_names.iter().position(|(n, _)| n == "GOLDEN");
            i.map(|i| c.held_names.remove(i).1)
        };
        if let Some(done) = done {
            done(status);
        }
        rig.tick(2);
        assert!(rig.fake.drafts().is_empty(), "{status:?}: no draft");
        assert_eq!(rig.error("Name"), "");
        assert_eq!(rig.g().get_name_note().as_str(), "");
        assert!(rig.review_on());
    }
}

/// Setting off: the explorer is never asked — no refresh, and Review asks
/// the local list only. Core's answer is the Unknown state.
#[test]
fn with_the_setting_off_the_explorer_is_never_asked() {
    let rig = Rig::filled();
    rig.review();
    assert_eq!(rig.route(), Screen::SendReview);
    assert_eq!(rig.fake.calls().refreshes, 0);
    assert!(rig.fake.explorer_asked().is_empty());
    rig.press("Cancel");
    assert!(rig.says(NAME_UNKNOWN));
}

/// Leaving the form and pressing Review both end what still waits for the
/// explorer.
#[test]
fn leaving_the_form_stops_the_explorer() {
    let rig = setup(wallet());
    rig.fake.calls().name_check = true;
    rig.open_form();
    rig.fill();
    let before = rig.fake.calls().stops;
    rig.press("Back");
    assert!(rig.fake.calls().stops > before, "left");
    rig.open_form();
    let before = rig.fake.calls().stops;
    rig.lock();
    assert!(rig.fake.calls().stops > before, "locked");
}

// ── 5. the review sheet ─────────────────────────────────────────────────────

/// The sheet: the spec's rows in order, its note and button, both fees in
/// the total, no send rows, and the fee caveat (it has a row) not repeated.
#[test]
fn the_sheet_shows_the_spec_rows() {
    let rig = Rig::on_sheet();
    assert!(rig.says("Create RLTEST.5"), "the title");
    let want = [
        ("Name", "RLTEST.5"),
        ("Decimals", "2"),
        ("Amount per mint", "1,000"),
        ("Number of mints", "3"),
        ("Maximum supply", "1,000 × 3 mints = 3,000 RLTEST.5"),
        ("Changes later", "Not allowed"),
        ("Owner", FIRST_ROW),
        ("Mint to", "Same as owner"),
        ("Creation fee", "100 RTM"),
        ("Network fee", "0.00001234 RTM"),
    ]
    .map(|(l, v)| (l.to_owned(), v.to_owned()));
    assert_eq!(rig.rows(), want);
    for (l, v) in &want {
        assert!(rig.says(&format!("{l} {v}")), "{l} is on screen");
    }
    assert!(rig.says("Total 100.00001234"), "both fees");
    assert!(
        rig.says("The creation fee is not refundable. The name and decimals can never be changed.")
    );
    assert_eq!(
        rig.button("Create asset").accessible_enabled(),
        Some(false),
        "no password yet"
    );
    assert!(!rig.says("Confirm and send"));
    assert!(!rig.says("Miner fee 0.00001234 RTM"), "the send's fee rows");
    let g = rig.app.global::<rl_gui::SendReview>();
    assert_eq!(g.get_output_rows().row_count(), 0, "no output rows");
    assert_eq!(
        rig.review.lock().unwrap().warnings(),
        ["a warning the user should read"]
    );
}

/// The sheet is Core's draft, never the form's text.
#[test]
fn the_sheet_is_cores_draft_not_the_forms_text() {
    let rig = Rig::filled();
    rig.fake.calls().twist = Some(|d| {
        d.name = "OTHER".to_owned();
        d.decimals = 7;
        d.amount_per_mint = 1_234_567;
        d.max_mints = 9;
        d.updatable = true;
        d.reference_hash = "core-hash".to_owned();
        d.owner = addr(PLAIN);
        d.target = addr(BACKUP);
        d.fee_rtm = 250;
        d.draft.special_fee_sats = Some(25_000_000_000);
    });
    rig.review();
    assert!(rig.says("Create OTHER"));
    let want = [
        ("Name", "OTHER"),
        ("Decimals", "7"),
        ("Amount per mint", "1,234,567"),
        ("Number of mints", "9"),
        ("Maximum supply", "1,234,567 × 9 mints = 11,111,103 OTHER"),
        ("Changes later", "Allowed"),
        ("IPFS hash", "core-hash"),
        ("Owner", PLAIN_ROW),
        ("Mint to", BACKUP_ROW),
        ("Creation fee", "250 RTM"),
        ("Network fee", "0.00001234 RTM"),
    ]
    .map(|(l, v)| (l.to_owned(), v.to_owned()));
    assert_eq!(rig.rows(), want);
    assert!(rig.says("Total 250.00001234"));
}

/// Cancel and Escape drop the draft and the password; the form is as it was,
/// and the next Review is a new draft.
#[test]
fn cancel_and_escape_drop_the_draft_and_keep_the_form() {
    for escape in [false, true] {
        let rig = Rig::filled();
        for n in 1..=2 {
            rig.review();
            assert_eq!(rig.route(), Screen::SendReview);
            rig.password();
            if escape {
                rig.key(Key::Escape);
            } else {
                rig.press("Cancel");
            }
            assert_eq!(rig.route(), Screen::AssetCreate, "escape {escape}");
            rig.assert_sheet_empty("cancelled");
            assert_eq!(rig.value("Name"), "RLTEST.5");
            assert_eq!(rig.value("Number of mints"), "3");
            assert!(rig.review_on());
            assert_eq!(rig.fake.drafts().len(), n);
        }
        assert!(rig.confirms().is_empty(), "nothing confirmed");
    }
}

/// A lock and the strip's Home over the sheet drop the draft and the
/// password, with no confirm.
#[test]
fn a_lock_or_home_over_the_sheet_drops_it() {
    for lock in [false, true] {
        let rig = Rig::on_sheet();
        rig.password();
        if lock {
            rig.lock();
        } else {
            rig.press("Home");
            assert_eq!(rig.route(), Screen::Home);
        }
        rig.tick(2);
        rig.assert_sheet_empty("left");
        assert!(rig.confirms().is_empty());
    }
}

/// A double click on Confirm, and Return after it, create once.
#[test]
fn a_double_click_on_confirm_creates_once() {
    let rig = Rig::on_sheet();
    rig.password();
    let b = rig.button("Create asset");
    click(rig.app.as_ref(), &b);
    b.mock_single_click(PointerEventButton::Left);
    rig.tick(1);
    rig.key(Key::Return);
    assert_eq!(rig.confirms(), [DraftId(1)], "one create");
}

/// With the sending window open the sheet asks for no password, as for a
/// send.
#[test]
fn an_open_sending_window_needs_no_password() {
    let rig = Rig::filled();
    // Unlocked through the lock screen, as a user is.
    rig.lock();
    rig.unlock();
    assert_eq!(rig.route(), Screen::AssetCreate);
    *rig.sheet.status.lock().unwrap() = Some(LockStatus {
        exists: true,
        unlocked: true,
        spend_secs_left: Some(190),
        ..LockStatus::default()
    });
    rig.review();
    assert_eq!(rig.route(), Screen::SendReview);
    rig.press("Create asset");
    assert_eq!(*rig.sheet.unlocked.lock().unwrap(), [DraftId(1)]);
    assert!(rig.confirms().is_empty(), "no password confirm");
}

/// A double click on Confirm with the sending window open (no box) creates
/// once, the send's way (P6-X101, P6-AS9b-R Q5).
#[test]
fn a_double_click_in_the_open_window_creates_once() {
    let rig = Rig::filled();
    // Unlocked through the lock screen, as a user is.
    rig.lock();
    rig.unlock();
    assert_eq!(rig.route(), Screen::AssetCreate);
    *rig.sheet.status.lock().unwrap() = Some(LockStatus {
        exists: true,
        unlocked: true,
        spend_secs_left: Some(190),
        ..LockStatus::default()
    });
    rig.review();
    assert_eq!(rig.route(), Screen::SendReview);
    let b = rig.button("Create asset");
    click(rig.app.as_ref(), &b);
    b.mock_single_click(PointerEventButton::Left);
    rig.tick(1);
    rig.key(Key::Return);
    assert_eq!(
        *rig.sheet.unlocked.lock().unwrap(),
        [DraftId(1)],
        "one create"
    );
    assert!(rig.confirms().is_empty(), "no password confirm");
}

/// After a success the Assets list shows (the new asset as owned, waiting
/// for its first block), the form is empty, and the sheet is free.
#[test]
fn a_created_asset_goes_to_the_list_and_the_form_empties() {
    let rig = Rig::filled();
    rig.enter("IPFS hash (optional)", "ipfs://x");
    rig.pick("Owner address", BACKUP_ROW);
    rig.review();
    let before = rig.vm.lock().unwrap().assets_refreshes();
    rig.confirmed(Ok(Txid::of(&[7])));
    assert_eq!(rig.route(), Screen::Assets, "the list");
    assert!(rig.toast().starts_with("Sent"), "{}", rig.toast());
    assert!(
        rig.vm.lock().unwrap().assets_refreshes() > before,
        "the list is read again"
    );
    rig.assert_sheet_empty("created");
    // What the read answers with.
    rig.vm
        .lock()
        .unwrap()
        .apply_owned_assets(OwnedRow::from_core(
            vec![OwnedAsset {
                asset_id: "ab".repeat(32),
                name: "RLTEST.5".to_owned(),
                decimals: 2,
                updatable: false,
                amount_per_mint: 1_000,
                max_mints: 3,
                mints_confirmed: 0,
                mint_pending: false,
                created_confirmed: false,
                reference_hash: String::new(),
                owner: addr(BACKUP),
                target: addr(BACKUP),
            }],
            &[addr(BACKUP)],
        ));
    rig.vm
        .lock()
        .unwrap()
        .apply_assets(Vec::new(), std::collections::HashMap::new());
    rig.tick(2);
    let rows = rig.app.global::<rl_gui::Assets>().get_rows();
    assert_eq!(rows.row_count(), 1);
    let row = rows.row_data(0).unwrap();
    assert_eq!(row.name.as_str(), "RLTEST.5");
    assert_eq!(row.caption.as_str(), "Waiting for the first block");
    assert!(row.yours, "marked as this wallet's");
    // The form is as it opens.
    rig.open_form();
    for label in [
        "Name",
        "Decimals",
        "Amount per mint",
        "Number of mints",
        "IPFS hash (optional)",
    ] {
        assert_eq!(rig.value(label), "", "{label}");
    }
    assert_eq!(rig.g().get_owner_title().as_str(), "Your first address");
    assert!(!rig.review_on(), "no second create one press away");
}

/// S-E1: the network has the name. Nothing was spent, the fields stay, the
/// name shows as taken (Review off, also when it is typed again), and
/// another name goes through.
#[test]
fn a_taken_name_at_confirm_keeps_the_fields() {
    let rig = Rig::on_sheet();
    rig.confirmed(Err(rejected(TAKEN_BY_NETWORK)));
    assert_eq!(rig.route(), Screen::AssetCreate);
    assert!(rig.says(TAKEN_BY_NETWORK));
    assert_eq!(rig.error("Name"), NAME_TAKEN);
    assert_eq!(rig.value("Name"), "RLTEST.5");
    assert_eq!(rig.value("Decimals"), "2");
    assert_eq!(rig.value("Amount per mint"), "1000");
    assert_eq!(rig.value("Number of mints"), "3");
    assert!(!rig.review_on());
    assert!(rig.toast().is_empty(), "{}", rig.toast());
    rig.assert_sheet_empty("refused");
    rig.enter("Name", "RLTEST.6");
    assert!(!rig.says(TAKEN_BY_NETWORK), "an edit takes it away");
    assert!(rig.review_on());
    rig.enter("Name", "RLTEST.5");
    assert!(!rig.review_on(), "still known as taken");
    rig.enter("Name", "RLTEST.6");
    rig.review();
    assert_eq!(rig.route(), Screen::SendReview);
    rig.confirmed(Ok(Txid::of(&[8])));
    assert_eq!(rig.route(), Screen::Assets);
}

/// S-R4, S-R7 and S-E2 to S-E6 at Confirm: Core's sentence alone, on the
/// form, with the fields; never "Two network peers refused" or "failed", and
/// never a Priority offer or a second draft (C4, C9).
#[test]
fn a_refused_confirm_shows_cores_sentence_on_the_form() {
    let other = |s: &str| (CoreError::Other(s.to_owned()), s.to_owned());
    let reject = |s: &str, fee: bool| {
        (
            CoreError::BroadcastRejected {
                reason: s.to_owned(),
                fee,
            },
            s.to_owned(),
        )
    };
    let cases = [
        other("The asset fee changed while you were reviewing. Nothing was sent. Review again."),
        other("The wallet could not confirm it holds the owner key. Nothing was sent."),
        other("Not enough RTM. You need 101 RTM for the fee."),
        reject(
            "The network's asset fee just changed. Nothing was spent. Try again in a minute.",
            true,
        ),
        reject(
            "The network did not accept the mint. Nothing was spent. Let the wallet finish syncing, then try again.",
            false,
        ),
        reject(
            "All mints of GOLD are already used. Nothing was spent.",
            false,
        ),
        reject(
            "The network doesn't have this asset in a block yet. Nothing was spent. Try again after the next block.",
            false,
        ),
        reject(
            "The network did not accept this. Nothing was spent. (bad-x)",
            true,
        ),
        (
            CoreError::BroadcastRejected {
                reason: "66: insufficient fee".to_owned(),
                fee: true,
            },
            "The network did not accept this. Nothing was spent. (66: insufficient fee)".to_owned(),
        ),
    ];
    for (e, text) in cases {
        let rig = Rig::on_sheet();
        rig.confirmed(Err(e.clone()));
        assert_eq!(rig.route(), Screen::AssetCreate, "{e:?}");
        assert!(rig.says(&text), "{e:?}");
        assert!(rig.toast().is_empty(), "{e:?}: {}", rig.toast());
        assert_eq!(rig.value("Name"), "RLTEST.5", "the fields stay");
        assert!(rig.review_on(), "{e:?}: Review again");
        assert_eq!(*rig.sheet.retries.lock().unwrap(), 0, "{e:?}: no re-draft");
        assert!(
            !rig.send.lock().unwrap().priority_offer_shown(),
            "{e:?}: no Priority"
        );
        rig.assert_sheet_empty("refused");
    }
}

/// A result the wallet does not know never reads as "not sent", and the same
/// create is not one press away: the form is empty and the list shows.
#[test]
fn an_unknown_result_never_invites_a_second_create() {
    for (e, text) in [
        (
            CoreError::Other(format!("Two peers disagreed. {MAY_STILL_GO_THROUGH}.")),
            format!("Two peers disagreed. {MAY_STILL_GO_THROUGH}."),
        ),
        (
            CoreError::Other("the task panicked".to_owned()),
            format!("{MAY_STILL_GO_THROUGH}."),
        ),
    ] {
        let rig = Rig::on_sheet();
        rig.confirmed(Err(e.clone()));
        let toast = rig.toast();
        assert_eq!(toast, text, "{e:?}");
        let low = toast.to_lowercase();
        assert!(
            !low.contains("nothing was s") && !low.contains("failed"),
            "{toast}"
        );
        assert_eq!(rig.route(), Screen::Assets, "{e:?}");
        rig.open_form();
        assert_eq!(rig.value("Name"), "", "{e:?}: the form is empty");
        assert!(!rig.review_on());
        assert_eq!(rig.confirms().len(), 1);
    }
}

/// A wrong password keeps the sheet and its draft; the retry confirms it.
#[test]
fn a_wrong_password_keeps_the_sheet() {
    let rig = Rig::on_sheet();
    rig.confirmed(Err(CoreError::WrongPassword));
    assert_eq!(rig.route(), Screen::SendReview);
    assert!(rig.says("Create RLTEST.5"), "still the create");
    let g = rig.app.global::<rl_gui::SendReview>();
    assert_eq!(g.get_confirm_error().as_str(), "Wrong password");
    rig.confirmed(Ok(Txid::of(&[7])));
    assert_eq!(rig.confirms(), [DraftId(1), DraftId(1)]);
    assert_eq!(rig.route(), Screen::Assets);
}

/// The sheet left while the create is being sent: no second one meanwhile,
/// and its result still reaches the form.
#[test]
fn a_create_that_is_being_sent_holds_the_next_one() {
    for sent in [false, true] {
        let rig = Rig::on_sheet();
        rig.confirm();
        rig.press("Home");
        assert_eq!(rig.route(), Screen::Home);
        rig.rail("Assets", Screen::Assets);
        rig.open_form();
        assert_eq!(rig.value("Name"), "RLTEST.5", "its result is not known");
        click_disabled(rig.app.as_ref(), &rig.button("Review"));
        rig.tick(2);
        assert_eq!(rig.fake.drafts().len(), 1, "no second draft");
        if sent {
            rig.land(DraftId(1), Ok(Txid::of(&[7])));
            assert_eq!(rig.route(), Screen::Assets);
            rig.open_form();
            assert_eq!(rig.value("Name"), "", "created: the form is empty");
        } else {
            rig.land(DraftId(1), Err(rejected(TAKEN_BY_NETWORK)));
            assert_eq!(rig.route(), Screen::AssetCreate);
            assert!(rig.says(TAKEN_BY_NETWORK));
            rig.enter("Name", "RLTEST.6");
            assert!(rig.review_on(), "its result is in: Review again");
        }
    }
}

/// A result that lands over the lock screen does not open the list there.
#[test]
fn a_result_behind_the_lock_shows_nothing_there() {
    let rig = Rig::on_sheet();
    rig.confirm();
    rig.lock();
    rig.land(DraftId(1), Ok(Txid::of(&[7])));
    assert_eq!(rig.route(), Screen::Lock);
    rig.unlock();
    assert_ne!(rig.route(), Screen::SendReview);
    rig.rail("Assets", Screen::Assets);
    rig.open_form();
    assert_eq!(rig.value("Name"), "", "created: the form is empty");
}

/// A `Landed` for another name (an older create whose result comes late)
/// leaves the form the user is filling alone.
#[test]
fn a_late_result_of_another_create_keeps_this_form() {
    let rig = Rig::filled();
    let tx = rig.vm.lock().unwrap().results_sender();
    let _ = tx.send(VmResult::AssetCreate(AssetCreateResult::Landed {
        name: "OLDER".to_owned(),
        outcome: rl_gui::vm::asset_create::CreateOutcome::NotSent,
        message: None,
    }));
    rig.tick(2);
    assert_eq!(rig.value("Name"), "RLTEST.5");
    assert!(rig.review_on());
}

// ── 6. names, keys and the small window ─────────────────────────────────────

/// Every control has its name; Tab reaches the info icons, the pickers and
/// the buttons, and the keyboard alone opens a list and picks from it.
#[test]
fn the_form_works_from_the_keyboard() {
    let rig = Rig::filled();
    for field in [
        "Amount per mint",
        "Number of mints",
        "Owner address",
        "Mint to",
    ] {
        assert!(rig.says(&format!("Info: {field}")), "{field}");
    }
    let owner = rig.get("Owner address", AccessibleRole::Combobox);
    assert_eq!(owner.accessible_expanded(), Some(false));
    rig.tab_to(&owner, "the owner picker");
    rig.key(Key::Return);
    assert!(rig.g().get_owner_open(), "Return opens the list");
    let owner = rig.get("Owner address", AccessibleRole::Combobox);
    assert_eq!(owner.accessible_expanded(), Some(true));
    // P6-X101 (P6-AS9b-R Q5): the keyboard picks a row, not just opens and
    // closes the list — Tab takes the first row, Return its press.
    let row = rig.get(FIRST_ROW, AccessibleRole::ListItem);
    rig.tab_to(&row, "the first row");
    rig.key(Key::Return);
    rig.tick(2);
    assert!(!rig.g().get_owner_open(), "the pick closes the list");
    assert_eq!(
        rig.g().get_owner_title().as_str(),
        "Your first address",
        "the picked row"
    );
    assert_eq!(
        rig.g().get_owner_short().as_str(),
        "R9NVxT…6fjaaZ",
        "the picked row"
    );
    let review = rig.button("Review");
    rig.tab_to(&review, "Review");
    rig.key(Key::Return);
    rig.tick(3);
    assert_eq!(rig.route(), Screen::SendReview, "Return on Review");
}

/// 480x360: the form scrolls to its buttons and the sheet to its Confirm;
/// nothing is wider than the window.
#[test]
fn the_form_and_the_sheet_fit_the_minimum_window() {
    let rig = Rig::filled();
    rig.size(480.0, 360.0);
    rig.tick(2);
    let review = rig.wheel_to("AssetCreateScreen::form-flick", "Review");
    click(rig.app.as_ref(), &review);
    rig.tick(4);
    assert_eq!(rig.route(), Screen::SendReview);
    for (l, v) in rig.rows() {
        let e = rig.wheel_text("SendReviewSheet::flick", &format!("{l} {v}"));
        let (p, s) = (e.absolute_position(), e.size());
        assert!(p.x >= 0.0 && p.x + s.width <= 480.5, "{l}: {p:?} {s:?}");
    }
    rig.wheel_text("SendReviewSheet::flick", NOTE);
    // P6-X101 (P6-AS9b-R Q5): Confirm's bottom edge inside 360 — the sheet's
    // last control sits on the window's bottom edge, never below it.
    let c = rig.button("Create asset");
    let (p, s) = (c.absolute_position(), c.size());
    assert!(
        p.x >= 0.0 && p.x + s.width <= 480.5 && p.y + s.height <= 360.0,
        "{p:?} {s:?}"
    );
}

impl Rig {
    fn wheel(&self, flick: &str, label: &str, role: Option<AccessibleRole>) -> ElementHandle {
        let f = ElementHandle::find_by_element_id(self.app.as_ref(), flick)
            .next()
            .unwrap_or_else(|| panic!("the Flickable {flick}"));
        let (fp, fs) = (f.absolute_position(), f.size());
        for _ in 0..120 {
            let found = ElementHandle::find_by_accessible_label(self.app.as_ref(), label)
                .find(|e| role.is_none() || e.accessible_role() == role);
            if let Some(e) = found {
                let (p, s) = (e.absolute_position(), e.size());
                if s.height > 0.0 && p.y >= fp.y - 0.5 && p.y + s.height <= fp.y + fs.height + 0.5 {
                    return e;
                }
            }
            f.scroll(0.0, -24.0);
            self.tick(1);
        }
        panic!("{label:?} never scrolled into view");
    }
    fn wheel_to(&self, flick: &str, label: &str) -> ElementHandle {
        self.wheel(flick, label, Some(AccessibleRole::Button))
    }
    fn wheel_text(&self, flick: &str, label: &str) -> ElementHandle {
        self.wheel(flick, label, None)
    }
}

// ── 7. the Settings > Services row ──────────────────────────────────────────

const SWITCH: &str = "Check asset names with the Raptoreum explorer";

impl Rig {
    /// Settings, from the rail, with the services card on screen.
    fn settings(&self) {
        self.rail("Settings", Screen::Settings);
    }

    fn switch_on(&self) -> bool {
        self.get(SWITCH, AccessibleRole::Switch)
            .accessible_checked()
            == Some(true)
    }

    fn flip(&self) {
        click(self.app.as_ref(), &self.get(SWITCH, AccessibleRole::Switch));
        self.tick(2);
    }
}

/// The row shows what Core holds (on by default) with its hint, and a click
/// writes the other position at once — its own setting, no Save.
#[test]
fn the_settings_row_shows_and_writes_the_switch() {
    let rig = setup(wallet());
    rig.size(1024.0, 3000.0);
    rig.fake.calls().name_check = true;
    rig.settings();
    assert!(
        rig.says(
            "Only when you create an asset. Sends the name you pick to explorer.raptoreum.com."
        )
    );
    assert!(rig.switch_on());
    rig.flip();
    assert!(!rig.switch_on());
    rig.flip();
    assert!(rig.switch_on());
    assert_eq!(rig.fake.calls().written, [false, true]);
    // What Core holds is read on every visit.
    rig.fake.calls().name_check = false;
    rig.press("Home");
    rig.settings();
    assert!(!rig.switch_on(), "Core's position");
}

/// The default, before Core answered anything: on.
#[test]
fn the_settings_row_is_on_by_default() {
    let rig = setup(wallet());
    assert!(
        rig.app
            .global::<rl_gui::Settings>()
            .get_services_name_check()
    );
}

/// A write that fails shows Core's position again and says so; moves made
/// while one is out are written last, one at a time.
#[test]
fn a_failed_write_reverts_and_the_last_move_wins() {
    let rig = setup(wallet());
    rig.size(1024.0, 3000.0);
    rig.fake.calls().name_check = true;
    rig.settings();
    rig.fake.calls().refuse_write = true;
    rig.flip();
    assert!(rig.switch_on(), "reverted");
    assert!(!rig.toast().is_empty(), "and said");
    {
        let mut c = rig.fake.calls();
        c.refuse_write = false;
        c.hold_writes = true;
        c.written.clear();
    }
    rig.flip();
    rig.flip();
    rig.flip();
    assert!(!rig.switch_on());
    assert_eq!(rig.fake.calls().written, [false], "one at a time");
    {
        let mut c = rig.fake.calls();
        c.hold_writes = false;
        c.name_check = false;
    }
    let done = rig.fake.calls().held_writes.remove(0);
    done(Ok(()));
    rig.tick(2);
    assert_eq!(rig.fake.calls().written, [false, false], "the last one");
    assert!(!rig.switch_on());
}

/// Off holds from the click on: a form opened next asks the explorer nothing,
/// also while the write is still out.
#[test]
fn off_holds_from_the_click_on() {
    let rig = setup(wallet());
    rig.size(1024.0, 3000.0);
    rig.fake.calls().name_check = true;
    rig.settings();
    rig.fake.calls().hold_writes = true;
    let stops = rig.fake.calls().stops;
    rig.flip();
    assert!(rig.fake.calls().stops > stops, "what is out stops");
    rig.rail("Assets", Screen::Assets);
    rig.open_form();
    rig.fill();
    rig.review();
    assert_eq!(rig.route(), Screen::SendReview);
    assert_eq!(rig.fake.calls().refreshes, 0);
    assert!(rig.fake.explorer_asked().is_empty());
}

// ── P6-X105: the asset-name check on the "Outbound services" screen ────────
// The screen's fourth card (between the update card and the IPFS card) reuses
// the Settings > Services door: one read when the screen's settings land, and
// a write at once when the switch moves. These drive that screen with the fake
// door.

/// The Outbound services screen, with the fake door.
fn services_rig() -> Rig {
    setup_at(wallet(), Screen::OnboardingServices)
}

/// The row shows what Core holds (read in for the screen), on and off.
#[test]
fn the_onboarding_services_row_shows_the_stored_value() {
    let rig = setup(wallet());
    // What Core holds: off. A settings entry reads it once; the onboarding
    // card carries the same value.
    rig.fake.calls().name_check = false;
    rig.settings();
    assert!(
        !rig.app
            .global::<rl_gui::OnboardingServices>()
            .get_name_check(),
        "the onboarding card carries Core's off"
    );
    // And on, on the next visit.
    rig.fake.calls().name_check = true;
    rig.rail("Home", Screen::Home);
    rig.settings();
    assert!(
        rig.app
            .global::<rl_gui::OnboardingServices>()
            .get_name_check(),
        "the onboarding card carries Core's on"
    );
}

/// Off writes its position at once — one write — and the toggle keeps it.
#[test]
fn the_onboarding_toggle_off_writes_once_and_holds() {
    let rig = services_rig();
    rig.size(1024.0, 1600.0);
    assert!(rig.switch_on(), "on by default");
    rig.flip();
    assert_eq!(rig.fake.calls().written, [false], "one write");
    assert!(!rig.switch_on(), "and it holds off");
}

/// A refused write shows Core's position again and says so.
#[test]
fn a_refused_onboarding_write_reverts_to_cores_position() {
    let rig = services_rig();
    rig.size(1024.0, 1600.0);
    rig.fake.calls().name_check = true;
    rig.fake.calls().refuse_write = true;
    rig.flip();
    assert!(rig.switch_on(), "reverted to Core's on");
    assert!(!rig.toast().is_empty(), "and it said so");
    assert_eq!(
        rig.fake.calls().written,
        [false],
        "the refused write went out"
    );
}

/// The Done button saves the services screen but not the name check.
#[test]
fn done_does_not_write_the_name_check() {
    let rig = services_rig();
    rig.size(1024.0, 1600.0);
    rig.press("Done");
    assert!(
        rig.fake.calls().written.is_empty(),
        "Done did not touch the name check"
    );
}
