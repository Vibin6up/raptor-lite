//! Send-review sheet UI tests (P5-A3-2, PLAN §7.2): headless, driven through
//! the real app window (`rl_gui::App`) with the router at route 10 (the
//! review) / 11 (the future review), the real view model (`ReviewVm`) wired
//! onto the `SendReview` global by the same `wire_review` production uses
//! (src/vm/send.rs), and the form's Next through `wire_next_review`'s
//! `start_review` (the P5-A3-2 replacement for `wire`'s placeholder
//! handler — the app bootstrap registers both, last registration wins).
//!
//! The `Core` calls go through a fake `ReviewDoor`: it records the
//! requests (the password only as non-empty — closed lane) and the tests
//! deliver the door's results through the SAME functions the
//! `invoke_from_event_loop` callbacks run (`apply_plain_draft`,
//! `apply_draft_result`, `finish_confirm`) — the testing backend never
//! fires those closures (no event loop), so the tests complete the flow
//! the way the UI thread would.
//!
//! Card decisions covered: a plain send shows exactly what Core drafted;
//! a future send shows the warning and special fee; 2 days builds
//! `lock_time 172800`; over a year without the "I understand" ack is
//! refused (no door call); a wrong password keeps the sheet open with the
//! error and a cleared field; double-submit is impossible (busy button +
//! the `can_confirm` guard); cancel drops the draft.
//!
//! One `init_no_event_loop()` per test (the platform is thread-local, so
//! the suite is parallel-safe). The window is given room for the whole
//! sheet — the testing backend reports below-the-fold elements as clipped
//! (P5-A2-3) — mirroring the send-form UI tests' 1024x900 + flush loop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{
    AssetBalance, AssetSendRequest, CoreError, Draft, DraftId, LongLockOverride, ScriptView,
    SecretString, SendAmount, SendRequest,
};
use rl_core::{Address, AssetMeta, AssetTransfer, Chain, MetaSource, Params, Txid};
use rl_gui::vm::send::{self, ReviewDoor, ReviewVm, SendVm};
use rl_gui::vm::{self as vm, AppVm, router::Screen};
use rl_gui::{App, Router, SendForm, SendReview};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::PointerEventButton;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A valid regtest address (the P5-A3-1 form's test address).
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

/// One layout pass (the send-form UI tests' flush).
fn flush() {
    slint::platform::update_timers_and_animations();
}

/// Fake `Core` door (closed lane: the password is recorded ONLY as
/// non-empty — the secret itself never enters the test state).
struct FakeDoor {
    draft_reqs: Arc<Mutex<Vec<SendRequest>>>,
    asset_reqs: Arc<Mutex<Vec<AssetSendRequest>>>,
    confirm_ids: Arc<Mutex<Vec<DraftId>>>,
    confirm_pw_nonempty: Arc<Mutex<Vec<bool>>>,
    /// P6-V06: the refused drafts the Priority re-draft was asked for.
    redraft_ids: Arc<Mutex<Vec<DraftId>>>,
}

impl FakeDoor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            draft_reqs: Arc::new(Mutex::new(Vec::new())),
            asset_reqs: Arc::new(Mutex::new(Vec::new())),
            confirm_ids: Arc::new(Mutex::new(Vec::new())),
            confirm_pw_nonempty: Arc::new(Mutex::new(Vec::new())),
            redraft_ids: Arc::new(Mutex::new(Vec::new())),
        })
    }
    fn redrafts(&self) -> Vec<DraftId> {
        self.redraft_ids.lock().unwrap().clone()
    }
    fn drafts(&self) -> Vec<SendRequest> {
        self.draft_reqs.lock().unwrap().clone()
    }
    fn confirms(&self) -> (Vec<DraftId>, Vec<bool>) {
        (
            self.confirm_ids.lock().unwrap().clone(),
            self.confirm_pw_nonempty.lock().unwrap().clone(),
        )
    }
}

impl ReviewDoor for FakeDoor {
    fn draft_send(
        &self,
        req: SendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.draft_reqs.lock().unwrap().push(req);
    }
    fn draft_asset_send(
        &self,
        req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.asset_reqs.lock().unwrap().push(req);
    }
    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.confirm_ids.lock().unwrap().push(id);
        self.confirm_pw_nonempty
            .lock()
            .unwrap()
            .push(!password.is_empty());
    }
    fn redraft_at_priority(
        &self,
        refused: DraftId,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        self.redraft_ids.lock().unwrap().push(refused);
    }
}

/// A draft the fake Core hands back: one output to `addr`, a fixed 0.0002
/// RTM miner fee, plus the optional special fee and warnings.
fn fake_draft(addr: &str, value_sats: u64, special: Option<u64>, warnings: Vec<String>) -> Draft {
    let address = Address::parse(addr, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
            address: Some(address),
            value_sats: Some(value_sats),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: 20_000,
        special_fee_sats: special,
        size_bytes: 226,
        warnings,
        // P5-FX-008: the single payment output is not change.
        change_index: None,
        asset_change_index: None,
    }
}

/// The app on the review screen (route 10) with a COMPLETED form behind it
/// (regtest, 2 RTM, wallet-default fee). `wire_next_review` registers the
/// real `next-pressed` (the app bootstrap additionally runs `wire` for the
/// form's field handlers — last registration wins, so Next is
/// `start_review` either way).
type Setup = (
    Rc<App>,
    Arc<Mutex<SendVm>>,
    Arc<Mutex<ReviewVm>>,
    Arc<FakeDoor>,
);

fn setup() -> Setup {
    // The sheet is ~765 logical px tall at the cap — give the window room
    // so every element stays above the fold (default test window: 480x693).
    setup_sized(1024.0, 900.0)
}

/// `setup` at a given window size (P6-V07: the real sizes, 480x360 and
/// 1024x700, for the "is it seen" geometry checks).
fn setup_sized(width: f32, height: f32) -> Setup {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<Router>().set_route(10); // Screen::SendReview
    for _ in 0..3 {
        flush();
    }

    let mut send_vm = SendVm::new(Chain::Regtest);
    send_vm.set_spendable(500_000_000); // 5 RTM
    send_vm.set_address(REGTEST_ADDR);
    send_vm.set_amount("2");
    let send_vm = Arc::new(Mutex::new(send_vm));
    let req = send_vm.lock().unwrap().build_request().expect("request");
    let review = Arc::new(Mutex::new(ReviewVm::new(req, Chain::Regtest)));
    let door = FakeDoor::new();
    let door_dyn: Arc<dyn ReviewDoor> = door.clone(); // upcast for the wiring

    // The app bootstrap registers the review global's handlers
    // (`wire_review`), then the real Next handler (last registration
    // wins over `wire`'s placeholder).
    send::wire_review(&app, &review, &send_vm, &door_dyn, None);
    send::wire_next_review(&app, &send_vm, &review, &door_dyn, None);
    // P6-V05 (Fable 005): Next reads the amount back from the box, so the
    // box holds what the user typed (the form is off-route here — route
    // 10 — so the value is set, not typed).
    app.global::<SendForm>().set_amount_value("2".into());
    (app, send_vm, review, door)
}

fn find(app: &App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
}

/// By element id — for controls whose accessible label is also carried by
/// an inert sibling (the sheet's Cancel chip: the label Text is declared
/// first and `accessible_enabled()` on it is `None`).
fn find_id(app: &App, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(app, id)
        .next()
        .unwrap_or_else(|| panic!("element with id {id:?}"))
}

/// Absent: an element no longer findable (the testing backend only yields
/// visible elements).
fn absent(app: &App, label: &str) {
    assert!(
        ElementHandle::find_by_accessible_label(app, label)
            .next()
            .is_none(),
        "element with accessible label {label:?} should not be reachable"
    );
}

/// The plain draft the fake Core returns for the completed form.
fn plain_draft() -> Draft {
    fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new())
}

/// Open the sheet on route 10 the way `start_review`'s result does (the
/// door fired; this is the `invoke_from_event_loop` body, which the
/// headless backend never fires — the tests deliver the result through
/// the same function the UI thread would run).
fn open_with_plain(app: &Rc<App>, send: &Arc<Mutex<SendVm>>, review: &Arc<Mutex<ReviewVm>>) {
    let mut sg = send.lock().unwrap();
    let mut rg = review.lock().unwrap();
    send::apply_plain_draft(app, &mut sg, &mut rg, Ok(plain_draft()), false);
}

/// A second valid regtest address (a different key hash — verified by
/// `Address::parse`; the same one the VM tests use as "ours").
const OURS_REGTEST_ADDR: &str = "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns";

/// P5-FX-008 (finding 008): pay 1 RTM to the payee, the 4 RTM change sits
/// at `change_index` (the draft says so — never the position), 226-sat
/// miner fee.
fn fake_change_draft() -> Draft {
    let to = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    let ours = Address::parse(OURS_REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![
            ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                address: Some(to),
                value_sats: Some(100_000_000),
                is_ours: false,
                asset: None,
            },
            ScriptView {
                script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
                address: Some(ours),
                value_sats: Some(400_000_000),
                is_ours: true,
                asset: None,
            },
        ],
        miner_fee_sats: 226,
        special_fee_sats: None,
        size_bytes: 226,
        warnings: Vec::new(),
        change_index: Some(1),
        asset_change_index: None,
    }
}

/// P5-FX-008: a send TO THE WALLET'S OWN ADDRESS — one output, `is_ours`,
/// NOT marked change (no `change_index`).
fn fake_self_draft() -> Draft {
    let to = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
            address: Some(to),
            value_sats: Some(100_000_000),
            is_ours: true,
            asset: None,
        }],
        miner_fee_sats: 226,
        special_fee_sats: None,
        size_bytes: 226,
        warnings: Vec::new(),
        change_index: None,
        asset_change_index: None,
    }
}

/// Deliver a draft through the same `apply_plain_draft` the production
/// `invoke_from_event_loop` callback runs (the headless backend never
/// fires it).
fn open_with(
    app: &Rc<App>,
    send: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    draft: Draft,
) {
    let mut sg = send.lock().unwrap();
    let mut rg = review.lock().unwrap();
    send::apply_plain_draft(app, &mut sg, &mut rg, Ok(draft), false);
}

/// P5-FX-008 (finding 008): a 1-RTM payment funded by a 5-RTM coin — the
/// sheet shows ONE recipient row and the change row LABELLED "Change —
/// back to your wallet" (its address smaller beneath, still checkable),
/// and the total says what LEAVES the wallet — payment + fee, not the
/// change (the old sheet said `Total 5.00000226`).
#[test]
fn change_row_is_labelled_and_the_total_leaves() {
    let (app, send, review, _door) = setup();
    open_with(&app, &send, &review, fake_change_draft());
    flush();
    // The payee row keeps the address as its text.
    assert!(find(&app, format!("{REGTEST_ADDR} 1 RTM").as_str()).is_valid());
    // The change row: the label leads, the address still shows.
    assert!(
        find(
            &app,
            format!("Change — back to your wallet, {OURS_REGTEST_ADDR} 4 RTM").as_str()
        )
        .is_valid(),
        "the change row is labelled"
    );
    // The total leaving the wallet: 1 RTM + 226 sats.
    assert!(find(&app, "Total leaving your wallet 1.00000226").is_valid());
}

/// P5-FX-008: a send to one of the wallet's own addresses (not change)
/// rows as "To your own wallet", and the total leaving is just the fee.
#[test]
fn send_to_self_rows_own_wallet_and_only_the_fee_leaves() {
    let (app, send, review, _door) = setup();
    open_with(&app, &send, &review, fake_self_draft());
    flush();
    assert!(
        find(
            &app,
            format!("To your own wallet, {REGTEST_ADDR} 1 RTM").as_str()
        )
        .is_valid(),
        "the self row is labelled"
    );
    assert!(find(&app, "Total leaving your wallet 0.00000226").is_valid());
}

/// Next fires the real `Core::draft_send` (the form's completed request
/// lands on the door), and the in-flight guard makes a second Next a
/// no-op (the double-send guard — decision 4's sibling).
#[test]
fn next_fires_the_draft_send_and_stays_guarded() {
    let (app, send, _review, door) = setup();

    app.global::<SendForm>().invoke_next_pressed();
    assert_eq!(door.drafts().len(), 1, "the door got the request");
    let req = &door.drafts()[0];
    assert_eq!(
        req.to,
        Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address")
    );
    assert_eq!(req.amount, SendAmount::Sats(200_000_000));
    assert_eq!(
        req.fee_rate_sats_per_vb, None,
        "the Minimum preset (P6-V06)"
    );
    assert!(send.lock().unwrap().draft_in_flight());

    // The result lands: the sheet opens on route 10 showing EXACTLY what
    // Core drafted (decision 1 — nothing recomputed).
    open_with_plain(&app, &send, &_review);
    flush();
    assert_eq!(app.global::<Router>().get_route(), 10);
    assert!(find(&app, "Review send").is_valid(), "the sheet title");
    assert!(
        find(&app, format!("{REGTEST_ADDR} 2 RTM").as_str()).is_valid(),
        "the output row (address + amount in RTM)"
    );
    assert!(find(&app, "Miner fee 0.0002").is_valid());
    assert_eq!(app.global::<SendReview>().get_special_fee().as_str(), "");
    assert_eq!(app.global::<SendReview>().get_warnings().row_count(), 0);
    // P5-FX-008: the total says what LEAVES the wallet.
    assert!(find(&app, "Total leaving your wallet 2.0002").is_valid());
    assert!(
        !find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "no password yet → Confirm off"
    );
    // The Cancel chip is present in the visible sheet (the testing
    // backend reports no `accessible-enabled` for a raw TouchArea —
    // `None` — so its behaviour is covered by the cancel test).
    assert!(
        find_id(&app, "SendReviewSheet::cancel").is_valid(),
        "Cancel chip is reachable while nothing is in flight"
    );
    assert!(
        !find(&app, "Make this a Future")
            .accessible_checked()
            .unwrap_or(false)
    );
    assert!(_review.lock().unwrap().has_draft());

    // Double-send guard: with the form in flight, Next is a no-op.
    app.global::<SendForm>().invoke_next_pressed();
    assert_eq!(door.drafts().len(), 1, "still one request");
}

/// A future draft (the rebuild result) shows its warning, its special fee
/// and the pre-filled expander — on route 11 under the future title.
#[test]
fn future_draft_shows_the_warning_and_special_fee() {
    let (app, _send, review, _door) = setup();

    // Fire the rebuild (100 blocks) and deliver its result — the
    // `invoke_from_event_loop` body the headless backend never runs.
    {
        let mut rg = review.lock().unwrap();
        rg.set_now(1_700_000_000); // 2023-11-14 (deterministic lock line)
        rg.set_blocks("100");
        rg.begin_future_build();
    }
    let warnings =
        vec!["This send creates a future that locks the coins until the unlock time".to_owned()];
    let draft = fake_draft(REGTEST_ADDR, 200_000_000, Some(30_000), warnings);
    {
        let mut rg = review.lock().unwrap();
        send::apply_draft_result(&app, &mut rg, Ok(draft), false);
    }
    flush();

    assert_eq!(app.global::<Router>().get_route(), 11);
    assert!(
        find(&app, "Review future send").is_valid(),
        "the future title"
    );
    assert!(
        find(&app, "Special (future) fee 0.0003").is_valid(),
        "the special fee row"
    );
    assert!(
        find(
            &app,
            "Warning: This send creates a future that locks the coins until the unlock time"
        )
        .is_valid(),
        "every Draft.warnings line, verbatim"
    );
    let g = app.global::<SendReview>();
    assert!(g.get_has_future());
    assert_eq!(
        g.get_blocks_text().as_str(),
        "100",
        "expander pre-filled from the params"
    );
    assert_eq!(g.get_days_text().as_str(), "");
    let lock_line = g.get_lock_line().to_string();
    assert!(
        lock_line.starts_with("Locked until 100 blocks after the transaction confirms"),
        "{lock_line}"
    );
    assert!(
        lock_line.contains("(about Nov 15, 2023 if confirmed now)"),
        "{lock_line}"
    );
    assert!(lock_line.ends_with("Can't be spent before."), "{lock_line}");
}

/// The card's exact number: typing 2 days and pressing Build sends a
/// rebuild request with `lock_time 172800` (the result then opens route 11
/// with the expander pre-filled to "2" days).
#[test]
fn two_days_builds_a_172800_lock_time() {
    let (app, _send, review, door) = setup();
    open_with_plain(&app, &_send, &review);
    flush();

    // Open the expander (a real click — the toggle is enabled).
    click(app.as_ref(), &find(&app, "Make this a Future"));
    flush();
    assert!(
        find(&app, "Make this a Future")
            .accessible_checked()
            .unwrap_or(false)
    );
    assert!(find(&app, "Unlock after (blocks)").is_valid());
    assert!(find(&app, "Days").is_valid());

    // Type 2 days: the box reports every edit itself (P6-V01, Fable 006).
    type_into(app.as_ref(), &find(&app, "Days"), "2");
    flush();
    assert!(
        find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "a trigger set → Build on"
    );

    // Build: the door gets the request — with `lock_time 172800`.
    click(app.as_ref(), &find(&app, "Build future send"));
    assert_eq!(door.drafts().len(), 1);
    let req = &door.drafts()[0];
    let p = req.future.expect("the rebuild carries FutureParams");
    assert_eq!(p.lock_time, Some(172_800), "2 days = 172,800 s");
    assert_eq!(p.maturity, None);
    assert_eq!(p.long_lock, LongLockOverride::None);
    assert!(!p.updatable_by_destination);
    assert!(review.lock().unwrap().building());
    flush();
    assert!(find(&app, "Building…").is_valid(), "Build stays busy");
    absent(&app, "Build future send");

    // The rebuild's result: the future sheet with the expander pre-filled.
    let draft = fake_draft(REGTEST_ADDR, 200_000_000, Some(30_000), Vec::new());
    {
        let mut rg = review.lock().unwrap();
        rg.set_now(1_700_000_000);
        send::apply_draft_result(&app, &mut rg, Ok(draft), false);
    }
    flush();
    assert_eq!(app.global::<Router>().get_route(), 11);
    let g = app.global::<SendReview>();
    assert_eq!(g.get_days_text().as_str(), "2");
    assert_eq!(g.get_blocks_text().as_str(), "");
    let lock_line = g.get_lock_line().to_string();
    assert!(
        lock_line.starts_with("Locked until 2 days after the transaction confirms"),
        "{lock_line}"
    );
    assert!(
        lock_line.contains("(about Nov 16, 2023 if confirmed now)"),
        "{lock_line}"
    );
}

/// Over a year needs the "I understand" ack (P4F-1 `OverOneYear`):
/// unchecked, the expander is refused in the form — NO door call — and the
/// ack's tick enables Build with the tier in the request.
#[test]
fn over_a_year_without_the_ack_is_refused() {
    let (app, _send, review, door) = setup();
    open_with_plain(&app, &_send, &review);
    flush();

    click(app.as_ref(), &find(&app, "Make this a Future"));
    flush();
    type_into(app.as_ref(), &find(&app, "Unlock after (blocks)"), "262801"); // one block over a year
    flush();

    // The error line, the ack box, and a disabled Build.
    assert!(
        find(&app, "Over one year — tick \"I understand\" to continue").is_valid(),
        "the error line"
    );
    assert!(
        find(&app, "I understand — locked over one year").is_valid(),
        "the ack box"
    );
    assert!(
        !find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "Build stays off without the ack"
    );

    // A user's click on the disabled Build is refused: no door call, the
    // sheet stays on the draft.
    click_disabled(app.as_ref(), &find(&app, "Build future send"));
    assert_eq!(door.drafts().len(), 0, "refused → no door call");
    assert_eq!(app.global::<Router>().get_route(), 10);
    assert!(find(&app, "Over one year — tick \"I understand\" to continue").is_valid());

    // Tick the ack (a real click): the error clears, Build enables, and the
    // request carries the tier.
    click(
        app.as_ref(),
        &find(&app, "I understand — locked over one year"),
    );
    flush();
    absent(&app, "Over one year — tick \"I understand\" to continue");
    assert!(
        find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "the ack un-refuses the expander"
    );
    click(app.as_ref(), &find(&app, "Build future send"));
    let p = door
        .drafts()
        .pop()
        .expect("the door got the rebuild")
        .future
        .expect("FutureParams");
    assert_eq!(p.maturity, Some(262_801));
    assert_eq!(p.long_lock, LongLockOverride::OverOneYear);
}

/// A wrong password keeps the sheet OPEN with the error line and a CLEARED
/// field (decision 3); while confirming, the button is the double-submit
/// guard (decision 4) — a second press is a no-op on the door.
#[test]
fn wrong_password_keeps_the_sheet_open_with_the_error() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();

    find(&app, "Password").set_accessible_value("s3cret-test-only");
    assert!(
        find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "a draft + a password → Confirm on"
    );
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    let (ids, pw) = door.confirms();
    assert_eq!(ids, [DraftId(7)]);
    assert_eq!(pw, [true], "the password crossed the door non-empty");
    assert_eq!(
        app.global::<SendReview>().get_password().as_str(),
        "",
        "the field is cleared at the call (closed lane)"
    );
    assert!(review.lock().unwrap().confirming());
    flush();
    assert!(find(&app, "Sending…").is_valid(), "the button is busy");
    assert!(
        !find(&app, "Sending…").accessible_enabled().unwrap_or(false),
        "decision 4: busy while confirming"
    );

    // Double-submit: a second press is refused by the VM's gate.
    app.global::<SendReview>().invoke_confirm_pressed();
    assert_eq!(door.confirms().0.len(), 1, "still one confirm");

    // The door says wrong password: the sheet stays open, the error shows,
    // the field is empty (re-entry required), the draft is kept.
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Err(CoreError::WrongPassword), false);
    }
    flush();
    assert_eq!(
        app.global::<Router>().get_route(),
        10,
        "the sheet stays open"
    );
    assert!(find(&app, "Wrong password").is_valid(), "the error line");
    assert_eq!(app.global::<SendReview>().get_password().as_str(), "");
    let v = review.lock().unwrap();
    assert!(!v.confirming());
    assert_eq!(v.confirm_error(), "Wrong password");
    assert!(v.has_draft());
    assert!(v.can_confirm(), "retry is possible once re-entered");
    assert!(
        !find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "but the field must be filled again first"
    );
}

/// A correct password: the shortened txid rides the toast (P5-FX-010:
/// first 8…last 8), the sheet navigates home (route 5) and the form
/// un-busies behind it.
#[test]
fn confirm_success_toasts_the_txid_and_goes_home() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();

    find(&app, "Password").set_accessible_value("s3cret-test-only");
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    assert_eq!(door.confirms().0, [DraftId(7)]);

    let txid = Txid::of(&[7]);
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Ok(txid), false);
    }
    flush();

    assert_eq!(app.global::<Router>().get_route(), 5, "Screen::Home");
    let toast = app.get_toast_message().to_string();
    assert_eq!(
        toast,
        send::sent_toast_message(txid),
        "first 8…last 8 of the txid (the full id stays in the txid line)"
    );
    let v = review.lock().unwrap();
    assert_eq!(v.txid_text(), txid.to_string());
    assert!(!v.can_confirm(), "a result is in — Confirm stays off");
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies"
    );
}

/// Cancel drops the draft (decision 3): everything resets, the route goes
/// back to the form (route 9) and the form un-busies (Next usable again).
#[test]
fn cancel_drops_the_draft_and_returns_to_the_form() {
    let (app, send, review, _door) = setup();
    open_with_plain(&app, &send, &review);
    flush();

    click(app.as_ref(), &find_id(&app, "SendReviewSheet::cancel"));
    flush();

    assert_eq!(app.global::<Router>().get_route(), 9, "back to the form");
    let v = review.lock().unwrap();
    assert!(!v.has_draft());
    assert!(!v.can_confirm());
    assert!(!v.future_open());
    assert!(!app.global::<SendReview>().get_sheet_open());
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies — Next works again"
    );
    absent(&app, "Review send");
}

/// P6-V41b (finding 069 item 7): every key typed in the future fields
/// re-syncs the sheet; its outputs and warnings models are updated IN
/// PLACE — the SAME model objects stay on the global (no rebuild per key)
/// and still show the draft's rows and warning.
#[test]
fn typing_in_the_future_fields_keeps_the_row_models() {
    let (app, send, review, _door) = setup();
    let warning = "Fee is high for this send".to_owned();
    open_with(
        &app,
        &send,
        &review,
        fake_draft(REGTEST_ADDR, 200_000_000, None, vec![warning.clone()]),
    );
    flush();
    click(app.as_ref(), &find(&app, "Make this a Future"));
    flush();

    let g = app.global::<SendReview>();
    let rows0 = g.get_output_rows();
    let warns0 = g.get_warnings();
    assert!(rows0.row_count() >= 1, "the draft's output rows show");
    assert_eq!(warns0.row_count(), 1, "the draft's warning shows");
    let first_row = rows0.row_data(0);

    let days = find(&app, "Days");
    crate::support::input::type_append(app.as_ref(), &days, "123");
    flush();
    assert_eq!(
        g.get_days_text().as_str(),
        "123",
        "the keys reached the box"
    );

    assert!(
        g.get_output_rows() == rows0,
        "the outputs model is the same object"
    );
    assert!(
        g.get_warnings() == warns0,
        "the warnings model is the same object"
    );
    assert_eq!(g.get_output_rows().row_data(0), first_row, "rows unchanged");
    assert_eq!(
        g.get_warnings().row_data(0).map(|s| s.to_string()),
        Some(warning),
        "the warning still shows"
    );
}

// ── P5-A3-2-F2: measure the sheet, don't eyeball it ─────────────────────────
//
// F1's shot showed the fee/total values sliced at the window's right edge at
// 480x360 and ~125 px of dead space above the title at 1024x700. These tests
// pin both: every value Text's right edge stays inside `window − Theme.s4`
// at the minimum size, and the title sits a normal Theme gap (s4) below the
// sheet's top edge at the default size. Geometry comes from the testing
// backend (`ElementHandle::absolute_position`/`size`), never a screenshot.

/// Populate the `SendReview` global with the PLAIN draft the `send-review`
/// shot renders (two outputs, miner fee, total, no warnings, no future).
fn plain_fixture(app: &App) {
    let g = app.global::<SendReview>();
    g.set_sheet_open(true);
    g.set_has_future(false);
    let rows = vec![
        rl_gui::OutputRow {
            address: "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe".into(),
            amount: "2".into(),
            unit: "RTM".into(),
            kind: "recipient".into(),
            kind_label: "".into(),
        },
        // P5-FX-008: the second output is the CHANGE — labelled and muted,
        // and out of the total leaving the wallet (2 RTM + fee, not 2.5).
        rl_gui::OutputRow {
            address: "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu".into(),
            amount: "0.5".into(),
            unit: "RTM".into(),
            kind: "change".into(),
            kind_label: "Change — back to your wallet".into(),
        },
    ];
    use slint::{ModelRc, VecModel};
    g.set_output_rows(ModelRc::new(VecModel::from(rows)));
    g.set_miner_fee("0.0002".into());
    g.set_special_fee("".into());
    g.set_total("2.0002".into());
    g.set_warnings(ModelRc::new(VecModel::from(
        Vec::<slint::SharedString>::new(),
    )));
    g.set_lock_line("".into());
    g.set_future_open(false);
}

/// Populate the `SendReview` global with the FUTURE draft the
/// `send-review-future` shot renders (one locked output, special fee, the
/// Core warning, the lock line, the expander open with the durations).
fn future_fixture(app: &App) {
    let g = app.global::<SendReview>();
    g.set_sheet_open(true);
    g.set_has_future(true);
    let rows = vec![rl_gui::OutputRow {
        address: "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe".into(),
        amount: "2".into(),
        unit: "RTM".into(),
        kind: "recipient".into(),
        kind_label: "".into(),
    }];
    use slint::{ModelRc, VecModel};
    g.set_output_rows(ModelRc::new(VecModel::from(rows)));
    g.set_miner_fee("0.0002".into());
    g.set_special_fee("0.0003".into());
    g.set_total("2.0005".into());
    g.set_warnings(ModelRc::new(VecModel::from(vec![
        "Future output: locked until 100 blocks after the transaction confirms.".into(),
    ])));
    g.set_lock_line(
        "Locked until 100 blocks after the transaction confirms (about Nov 15, 2023 if confirmed now). Can't be spent before."
            .into(),
    );
    g.set_future_open(true);
    g.set_blocks_text("100".into());
    g.set_days_text("".into());
    g.set_hours_text("".into());
    g.set_minutes_text("".into());
    g.set_future_ready(true);
    g.set_building(false);
    g.set_future_error("".into());
}

/// Dump the sheet's key elements at the current window size (debug aid).
fn dump_geometry(app: &App, tag: &str) {
    for id in [
        "SendReviewSheet::panel",
        "SendReviewSheet::flick",
        "SendReviewSheet::content-col",
    ] {
        match ElementHandle::find_by_element_id(app, id).next() {
            Some(el) => {
                let p = el.absolute_position();
                let s = el.size();
                eprintln!(
                    "{tag} GEO {id}: x={:.1} y={:.1} w={:.1} h={:.1}",
                    p.x, p.y, s.width, s.height
                );
            }
            None => eprintln!("{tag} GEO {id}: NOT FOUND"),
        }
    }
    for t in ElementHandle::find_by_element_type_name(app, "Text") {
        let p = t.absolute_position();
        let s = t.size();
        let label = t
            .accessible_label()
            .map(|l| l.to_string())
            .unwrap_or_default();
        let id = t.id().map(|i| i.to_string()).unwrap_or_default();
        eprintln!(
            "{tag} GEO Text [id={id}] [{label}] x={:.1} y={:.1} w={:.1} h={:.1} right={:.1}",
            p.x,
            p.y,
            s.width,
            s.height,
            p.x + s.width
        );
    }
}

/// The app on one review route at one size, the sheet open with the given
/// fixture, laid out (several flushes — the send-form tests' pattern).
fn sheet_at(route: i32, width: f32, height: f32, future: bool) -> Rc<App> {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<Router>().set_route(route);
    if future {
        future_fixture(&app);
    } else {
        plain_fixture(&app);
    }
    for _ in 0..10 {
        flush();
    }
    app
}

/// Every VALUE text (the output amounts, the fees, the total) keeps its
/// right edge inside the window minus one Theme padding — the F1 clip was
/// the values sliced exactly at the window's right edge. Looked up by
/// element id: the texts are `accessible-role: none` (the row Rectangle
/// carries the combined reading), so a label search can't see them.
fn assert_values_fit(app: &App, window_w: f32, ids: &[&str]) {
    let limit = window_w - 16.0; // Theme.s4
    for id in ids {
        let found = ElementHandle::find_by_element_id(app, id);
        let mut any = false;
        for el in found {
            any = true;
            let p = el.absolute_position();
            let s = el.size();
            let right = p.x + s.width;
            assert!(
                right <= limit + 0.5,
                "value [{id}] right edge {:.1} exceeds the window minus Theme.s4 ({:.0})",
                right,
                limit
            );
            assert!(
                p.x >= 15.5,
                "value [{id}] left edge {:.1} clipped inside the window padding",
                p.x
            );
        }
        assert!(any, "value [{id}] not found");
    }
}

#[test]
fn review_sheet_values_fit_at_minimum_size() {
    // P6-UI1: at 360 px the body above the fixed footer scrolls, so rows below its fold are
    // clipped and the testing backend cannot see them; horizontal fit is a width question,
    // so check it at the minimum width with room for every row.
    let app = sheet_at(10, 480.0, 700.0, false);
    dump_geometry(&app, "[plain 480x700]");
    assert_values_fit(
        &app,
        480.0,
        &[
            "SendReviewSheet::amount-t",
            "SendReviewSheet::miner-val",
            "SendReviewSheet::total-val",
        ],
    );
}

#[test]
fn future_review_sheet_values_fit_at_minimum_size() {
    let app = sheet_at(11, 480.0, 900.0, true);
    dump_geometry(&app, "[future 480x900]");
    assert_values_fit(
        &app,
        480.0,
        &[
            "SendReviewSheet::amount-t",
            "SendReviewSheet::miner-val",
            "SendReviewSheet::special-val",
            "SendReviewSheet::total-val",
        ],
    );
    // The banner grows to its wrapped text (no fixed height): its Text is
    // fully inside the banner's Rectangle (not centred-past it).
    let warn = find(
        &app,
        "Warning: Future output: locked until 100 blocks after the transaction confirms.",
    );
    let wp = warn.absolute_position();
    let ws = warn.size();
    let row = find(
        &app,
        "Warning: Future output: locked until 100 blocks after the transaction confirms.",
    )
    .query_descendants()
    .match_type_name("Text")
    .find_first()
    .expect("banner text");
    let tp = row.absolute_position();
    let ts = row.size();
    assert!(
        tp.y >= wp.y - 0.5 && tp.y + ts.height <= wp.y + ws.height + 0.5,
        "banner text (y={:.1}..{:.1}) escapes the banner (y={:.1}..{:.1}) — fixed height again",
        tp.y,
        tp.y + ts.height,
        wp.y,
        wp.y + ws.height
    );
}

#[test]
fn review_sheet_title_sits_a_theme_gap_below_the_top() {
    // At 1024x700 the panel is min(700*0.85, 820) = 595 px tall, so its top
    // edge is at y = 105. The title must sit one Theme gap (s4 = 16) below
    // it — F1 left ~125 px of dead space there.
    let app = sheet_at(10, 1024.0, 700.0, false);
    dump_geometry(&app, "[plain 1024x700]");
    let title = find(&app, "Review send");
    let y = title.absolute_position().y;
    // P6-V10: the permanent top strip (finding 016) takes 40 px (Theme.s7) off the screen area: the sheet's screen starts
    // below it, so the panel is min(660*0.85, 820) = 561 px and its top is at
    // 700 - 561 = 139.
    let screen_h = 700.0f32 - 40.0;
    let panel_top = 700.0f32 - (screen_h * 0.85).min(820.0f32);
    assert!(
        y >= panel_top + 15.0 && y <= panel_top + 16.0 + 40.0 - 8.0,
        "title top {y:.1} is not a Theme gap below the sheet top {panel_top:.0} (F1 dead space)"
    );
}

// ── P5-FX-010: the send flow navigates and toasts through the app VM ───
//
// The sheet's navigation and toasts no longer ride direct writes from the
// send closures: they post `VmResult` markers on the app VM's result
// channel (the closures are `Send` — they cannot hold the `Rc<AppVm>`),
// and `pump_results` applies them — the ROUTER pushes / pops / resets the
// stack and the toast QUEUE holds the toasts (a direct write could be
// hidden early by a later `sync_all`).
//
// These tests build the app VM in the bootstrap shape (one `wire_send`
// with `Some(&app_vm)` — the same call `main` makes) and drive the flow
// the way the established headless pattern does: the testing backend
// never fires the `invoke_from_event_loop` bodies, so the test applies
// the result through the same functions (`apply_plain_draft` /
// `finish_confirm`) AND posts the markers the production closures post
// (`ui_assets_live`'s `apply_confirm_res` posts `ReviewSheetClosed` the
// same way).

/// P5-FX-010 setup: the production wiring WITH the app VM — `wire_send`
/// binds the form VM onto it, wires the real Next + review handlers
/// through it, and their result channel is the app VM's. The app VM
/// starts on Home (a wallet's production start lands on the lock screen;
/// Home keeps the tests focused on the send flow).
type AppVmSetup = (
    Rc<App>,
    Arc<Mutex<SendVm>>,
    Arc<Mutex<ReviewVm>>,
    Arc<FakeDoor>,
    Rc<Mutex<AppVm>>,
);

fn setup_app_vm() -> AppVmSetup {
    init_no_event_loop(); // per thread (P5-FX-012: BEFORE the first App)
    let app = Rc::new(App::new().unwrap_or_else(|e| panic!("app: {e}")));
    app.show().unwrap_or_else(|e| panic!("app shows: {e}"));
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    let door = FakeDoor::new();
    let door_dyn: Arc<dyn ReviewDoor> = door.clone();
    let app_vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None, // node-less: the door's results are driven by the test
        Duration::ZERO,
        Screen::Home,
    )));
    app_vm.lock().unwrap().start();
    let (send_vm, review) = vm::wire_send(&app, Chain::Regtest, door_dyn, Some(&app_vm));
    // The shared review VM also binds for the pump-side applies (the
    // bootstrap does this after `wire_send`).
    app_vm.lock().unwrap().set_asset_review(review.clone());
    // A completed form (the same values `setup` uses).
    {
        let mut sv = send_vm.lock().unwrap();
        sv.set_spendable(500_000_000); // 5 RTM
        sv.set_address(REGTEST_ADDR);
        sv.set_amount("2");
    }
    // P6-V05 (Fable 005): Next reads the amount back from the box.
    app.global::<SendForm>().set_amount_value("2".into());
    (app, send_vm, review, door, app_vm)
}

/// Open the sheet the way production does (P5-FX-010): Next fires the
/// real handler (the door drafts), the production closure posts
/// `SendSheetOpen`, the result applies through `apply_plain_draft` (the
/// event-loop body the testing backend never fires — the established
/// headless pattern), and the pump pushes the sheet route onto the
/// router's stack.
fn open_sheet_via_vm(
    app: &Rc<App>,
    send: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    door: &Arc<FakeDoor>,
    app_vm: &Rc<Mutex<AppVm>>,
) {
    app.global::<SendForm>().invoke_next_pressed();
    assert_eq!(door.drafts().len(), 1, "the door fired");
    let draft = plain_draft();
    // The production closure posts the sheet-open marker (it may not
    // hold the Rc — it posts).
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: false });
    {
        let mut sg = send.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(app, &mut sg, &mut rg, Ok(draft), true);
    }
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the posted result pumped"
    );
    flush();
}

/// P5-FX-010: send confirmed → route Home, stack `[Home]` — the
/// completed flow leaves the form's route behind; then ANY `VmResult`
/// through `pump_results` still writes Home (finding 010's repro: the
/// old stack still held Send, so the next pump moved the user from Home
/// back to the form).
#[test]
fn confirmed_send_resets_the_stack_to_home() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send); // [Home, Send]
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "the form");
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        2,
        "before Next: [Home, Send]"
    );

    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        3,
        "[Home, Send, SendReview]"
    );

    find(&app, "Password").set_accessible_value("s3cret-test-only");
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    assert_eq!(door.confirms().0, [DraftId(7)]);

    let txid = Txid::of(&[7]);
    // The production closure posts the confirm marker (it may not hold
    // the Rc — it posts).
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendConfirmed { txid });
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Ok(txid), true);
    }
    {
        let mut sg = send.lock().unwrap();
        sg.end_draft(); // the closure's body un-busies the form
    }
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the posted result pumped"
    );
    flush();

    assert_eq!(app.global::<Router>().get_route(), 5, "route Home");
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        1,
        "the stack is [Home]"
    );
    let toast = app.get_toast_message().to_string();
    assert_eq!(
        toast,
        send::sent_toast_message(txid),
        "the queued \"Sent …\" toast (first 8…last 8)"
    );

    // Then any `VmResult` through `pump_results` → still Home (the
    // finding's repro: a pump writing the route from the old stack would
    // have written the form's route 9 here).
    let _ = tx.send(vm::VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply::off(),
    });
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the posted result pumped"
    );
    flush();
    assert_eq!(
        app.global::<Router>().get_route(),
        5,
        "any later result still writes Home"
    );
    assert_eq!(app_vm.lock().unwrap().route_depth(), 1, "still [Home]");
}

/// P5-FX-010: Escape on the sheet → back on the form with the stack
/// depth it had before Next — and the form keeps its values behind the
/// sheet (double-submit stays impossible: the draft and the in-flight
/// guard drop with the sheet).
#[test]
fn escape_on_the_sheet_returns_to_the_form_at_its_depth() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    let depth_before_next = app_vm.lock().unwrap().route_depth(); // 2

    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");
    assert!(
        app_vm.lock().unwrap().route_depth() > depth_before_next,
        "the sheet pushed its route on the stack"
    );

    app_vm.lock().unwrap().escape();
    flush();

    assert_eq!(app.global::<Router>().get_route(), 9, "back on the form");
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        depth_before_next,
        "the stack depth it had before Next"
    );
    let v = review.lock().unwrap();
    assert!(!v.has_draft(), "the sheet's draft dropped");
    assert!(!v.can_confirm());
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies — Next works again"
    );
    // The form kept its values behind the sheet.
    let sv = send.lock().unwrap();
    assert_eq!(sv.address(), REGTEST_ADDR, "the address stays");
    assert_eq!(sv.amount(), "2", "the amount stays");
    absent(&app, "Review send");
}

/// P6-V10 (finding 016): the top strip's Home on the review sheet cancels the
/// draft FIRST (the Cancel path, `send_sheet_cancelled` exactly once) and then
/// lands on Home with no back step — no draft is ever left open behind Home.
#[test]
fn home_on_the_sheet_cancels_the_draft_once() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");
    assert!(review.lock().unwrap().has_draft(), "a draft is open");
    let cancels_before = app_vm.lock().unwrap().sheet_cancel_count();
    // The app-level wiring (the strip's Home → the app VM), as the bootstrap
    // runs it; after the sheet opened, so the form's real Next stays the one
    // `wire_send` registered for the open above.
    vm::wire(&app, &app_vm);

    let home = ElementHandle::find_by_accessible_label(app.as_ref(), "Home")
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button))
        .expect("the strip's Home button on the sheet");
    click(app.as_ref(), &home);
    flush();

    assert_eq!(app.global::<Router>().get_route(), 5, "route Home");
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        1,
        "the stack is [Home]"
    );
    assert_eq!(
        app_vm.lock().unwrap().sheet_cancel_count() - cancels_before,
        1,
        "send_sheet_cancelled ran once"
    );
    let v = review.lock().unwrap();
    assert!(!v.has_draft(), "the sheet's draft dropped");
    assert!(!v.can_confirm());
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies"
    );
    assert!(door.confirms().0.is_empty(), "nothing was confirmed");
}

/// P5-FX-010: a broadcast failure after signing gets its OWN message and
/// closes the sheet — never "the draft expired" (that answer belongs to
/// a re-draft, which the confirm path never takes).
#[test]
fn a_broadcast_failure_closes_the_sheet_with_its_own_message() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    let depth_before_next = app_vm.lock().unwrap().route_depth();

    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");

    find(&app, "Password").set_accessible_value("s3cret-test-only");
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    assert_eq!(door.confirms().0, [DraftId(7)]);

    let err = CoreError::BroadcastRejected {
        reason: "insufficient fee".to_owned(),
        fee: false,
    };
    // The production closure posts the closed + error-toast markers (it
    // may not hold the Rc — it posts).
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetClosed);
    let _ = tx.send(vm::VmResult::SendErrorToast(send::confirm_error_message(
        &err,
    )));
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Err(err), true);
    }
    {
        let mut sg = send.lock().unwrap();
        sg.end_draft();
    }
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the posted result pumped"
    );
    flush();

    assert_eq!(
        app.global::<Router>().get_route(),
        9,
        "the sheet closed — back on the form"
    );
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        depth_before_next,
        "the pre-Next stack depth"
    );
    let toast = app.get_toast_message().to_string();
    assert_eq!(
        toast,
        "Two network peers refused the send (insufficient fee). Nothing was recorded; \
         you can send again",
        "its own message — never \"the draft expired\" (P6-X28, the owner, 11-25: \
         two peers refused it, nothing was recorded)"
    );
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies"
    );
}

/// P6-V06: Core's Priority re-draft of `plain_draft` — a new id, the same
/// recipient and amount, twice the 226-sat fee (the fake keeps the size).
fn priority_draft() -> Draft {
    Draft {
        id: DraftId(8),
        miner_fee_sats: 452,
        ..fake_draft(REGTEST_ADDR, 200_000_000, None, Vec::new())
    }
}

/// The toast after a fee refusal (P6-V06 text; P6-X28, the owner, 11-25: two
/// peers refused it and nothing was recorded — the Priority offer stays).
const FEE_TOO_LOW_TOAST: &str = "Two network peers refused the send: its fee was too low. \
     Nothing was recorded; you can send again";

/// P6-V06 (finding 004, the owner, 11-22): the network refuses a plain send
/// for its fee → the sheet closes with the fee-too-low text, the form asks
/// Core for the Priority re-draft of THAT draft, and once it lands ONE
/// button "Send again at Priority (2 sat/vB)" shows; pressing it opens the
/// review on the re-draft — nothing is sent. Driven through the real
/// Confirm button and the real Priority button; the door's results arrive
/// through the functions the event-loop bodies run (the confirm closure's
/// `priority_retry_request` + `request_priority_redraft`, then
/// `apply_priority_redraft`).
#[test]
fn a_fee_refusal_offers_send_again_at_priority() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    find(&app, "Password").set_accessible_value("s3cret-test-only");
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    assert_eq!(door.confirms().0, [DraftId(7)]);

    // Core's refusal (rl-spv's "{message}: {reason}" for REJECT_INSUFFICIENTFEE).
    let res: Result<Txid, CoreError> = Err(CoreError::BroadcastRejected {
        reason: "tx: min relay fee not met".to_owned(),
        fee: true,
    });
    let request = send::priority_retry_request(&review.lock().unwrap(), &res)
        .expect("a fee refusal of a plain send asks for the re-draft");
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetClosed);
    if let Err(e) = &res {
        let _ = tx.send(vm::VmResult::SendErrorToast(send::confirm_error_message(e)));
    }
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, res, true);
    }
    send.lock().unwrap().end_draft();
    let door_dyn: Arc<dyn ReviewDoor> = door.clone();
    send::request_priority_redraft(&app, &send, &door_dyn, DraftId(7), request.clone());
    assert_eq!(
        door.redrafts(),
        [DraftId(7)],
        "the refused draft's re-draft"
    );
    assert!(app_vm.lock().unwrap().pump_results(), "the markers pumped");
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "back on the form");
    assert_eq!(app.get_toast_message().to_string(), FEE_TOO_LOW_TOAST);
    absent(&app, "Send again at Priority (2 sat/vB)");

    // Core's re-draft lands: the offer line and its ONE button.
    {
        let mut sg = send.lock().unwrap();
        send::apply_priority_redraft(&app, &mut sg, request, Ok(priority_draft()));
    }
    flush();
    assert!(
        find(
            &app,
            "Sending again at Priority spends the same coins, so only one of the two can ever go through."
        )
        .is_valid()
    );
    find(&app, "Send again at Priority (2 sat/vB)").mock_single_click(PointerEventButton::Left);
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the sheet-open marker"
    );
    flush();
    assert_eq!(app.global::<Router>().get_route(), 10, "the review opens");
    {
        let rg = review.lock().unwrap();
        assert_eq!(rg.draft_id(), Some(DraftId(8)), "on Core's re-draft");
        let req = rg.request().expect("the base request");
        assert_eq!(req.fee_rate_sats_per_vb, Some(2), "at Priority");
        assert_eq!(req.amount, SendAmount::Sats(200_000_000), "the same amount");
    }
    assert!(find(&app, "Total leaving your wallet 2.00000452").is_valid());
    assert_eq!(
        door.confirms().0,
        [DraftId(7)],
        "nothing sent: review first"
    );
    assert_eq!(door.drafts().len(), 1, "no new coin selection (draft_send)");
    assert!(!send.lock().unwrap().priority_offer_shown(), "single use");
}

/// P6-V06: no other confirm outcome asks for a re-draft (another refusal
/// reason, a wrong password, a success), and a re-draft Core refuses (the
/// coins are not all available any more) shows no button.
#[test]
fn no_priority_button_without_a_fee_refusal_and_a_landed_redraft() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    let request = {
        let rg = review.lock().unwrap();
        for res in [
            Err(CoreError::BroadcastRejected {
                reason: "bad-txns-inputs-missingorspent".to_owned(),
                fee: false,
            }),
            Err(CoreError::BroadcastRejected {
                reason: "insufficient fee".to_owned(),
                fee: false,
            }),
            Err(CoreError::WrongPassword),
            Ok(Txid::of(&[7])),
        ] {
            assert!(
                send::priority_retry_request(&rg, &res).is_none(),
                "no re-draft for {res:?}"
            );
        }
        let fee: Result<Txid, CoreError> = Err(CoreError::BroadcastRejected {
            reason: "tx: mempool min fee not met".to_owned(),
            fee: true,
        });
        send::priority_retry_request(&rg, &fee).expect("a fee refusal")
    };
    {
        let mut sg = send.lock().unwrap();
        send::apply_priority_redraft(
            &app,
            &mut sg,
            request,
            Err(CoreError::Other("coins gone".to_owned())),
        );
        assert!(!sg.priority_offer_shown());
    }
    assert!(!app.global::<SendForm>().get_priority_offer());
    assert!(door.redrafts().is_empty());
}

/// The Priority button's label (P6-V06).
const PRIORITY_BUTTON: &str = "Send again at Priority (2 sat/vB)";

/// P6-V06-F1: the form after a fee refusal, with Core's Priority re-draft
/// landed and its button shown — the steps of
/// `a_fee_refusal_offers_send_again_at_priority` (the real Confirm button;
/// the door's results through the functions the event-loop bodies run).
fn land_priority_offer(
    app: &Rc<App>,
    send: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    door: &Arc<FakeDoor>,
    app_vm: &Rc<Mutex<AppVm>>,
) {
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_via_vm(app, send, review, door, app_vm);
    find(app, "Password").set_accessible_value("s3cret-test-only");
    find(app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    let res: Result<Txid, CoreError> = Err(CoreError::BroadcastRejected {
        reason: "tx: min relay fee not met".to_owned(),
        fee: true,
    });
    let request = send::priority_retry_request(&review.lock().unwrap(), &res)
        .expect("a fee refusal of a plain send asks for the re-draft");
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetClosed);
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(app, &mut rg, res, true);
    }
    send.lock().unwrap().end_draft();
    assert!(app_vm.lock().unwrap().pump_results(), "the sheet closed");
    {
        let mut sg = send.lock().unwrap();
        send::apply_priority_redraft(app, &mut sg, request, Ok(priority_draft()));
    }
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "on the form");
    assert!(find(app, PRIORITY_BUTTON).is_valid(), "the offer shows");
}

/// P6-V06-F1 (money): the review opened by "Send again at Priority" stays a
/// same-coins plain send — "Make this a Future" is not on the sheet (a
/// future rebuild is a fresh `draft_send` with a free coin selection, which
/// could pay twice if the refused send still goes through), and the door
/// sees no `draft_send`. Cancel, then the real Next: a plain review offers
/// the future again (Next clears the mark). Red: without `!same-coins` on
/// the toggle (send-review.slint) "Make this a Future" is on the sheet.
#[test]
fn the_priority_review_offers_no_future() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    land_priority_offer(&app, &send, &review, &door, &app_vm);
    find(&app, PRIORITY_BUTTON).mock_single_click(PointerEventButton::Left);
    assert!(app_vm.lock().unwrap().pump_results(), "the sheet opens");
    flush();
    assert_eq!(app.global::<Router>().get_route(), 10, "the review");
    assert_eq!(review.lock().unwrap().draft_id(), Some(DraftId(8)));
    assert!(app.global::<SendReview>().get_same_coins());
    absent(&app, "Make this a Future");
    assert_eq!(door.drafts().len(), 1, "no draft_send: the same coins");

    // Cancel (the real chip), then the real Next: a new plain send.
    find_id(&app, "SendReviewSheet::cancel").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "back on the form");
    assert!(!review.lock().unwrap().is_same_coins_redraft());
    find(&app, "Next").mock_single_click(PointerEventButton::Left);
    assert_eq!(door.drafts().len(), 2, "Next drafts afresh");
    let _ = app_vm
        .lock()
        .unwrap()
        .results_sender()
        .send(vm::VmResult::SendSheetOpen { future: false });
    {
        let mut sg = send.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(plain_draft()), true);
    }
    assert!(app_vm.lock().unwrap().pump_results());
    flush();
    assert!(!app.global::<SendReview>().get_same_coins());
    assert!(
        find(&app, "Make this a Future").is_valid(),
        "a plain review offers the future"
    );
}

/// P6-V06-F1: a lock drops the "Send again at Priority" offer — after the
/// unlock the form shows no Priority button (Core forgot the refused send
/// and its re-draft on lock). Driven through the strip's real lock button
/// and the lock screen's Unlock. Red: without `on_lock` in `show_lock` the
/// button is back after the unlock.
#[test]
fn a_lock_drops_the_priority_button() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    land_priority_offer(&app, &send, &review, &door, &app_vm);
    // The app-level wiring (the strip's lock button), as the bootstrap
    // runs it.
    vm::wire(&app, &app_vm);
    use i_slint_backend_testing::AccessibleRole;
    let shown = |label: &str, role: AccessibleRole| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .find(|e| e.accessible_role() == Some(role))
    };
    let with_role = |label: &str, role: AccessibleRole| {
        shown(label, role).unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
    };
    // The strip's padlock (its name follows the lock state it shows).
    shown("Lock wallet", AccessibleRole::Button)
        .or_else(|| shown("Wallet locked", AccessibleRole::Button))
        .expect("the strip's lock button")
        .mock_single_click(PointerEventButton::Left);
    // An unlocked wallet posts Core's `VmResult::Lock`; this node-less one
    // shows the lock screen at once — both end in `show_lock`.
    let _ = app_vm.lock().unwrap().pump_results();
    flush();
    assert_eq!(app_vm.lock().unwrap().route(), Screen::Lock);
    with_role("Password", AccessibleRole::TextInput).set_accessible_value("pw-test-only-1");
    with_role("Unlock", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    {
        let mut v = app_vm.lock().unwrap();
        let _ = v.pump_results();
        let _ = v.results_sender().send(vm::VmResult::Unlock(Ok(())));
        let _ = v.pump_results();
    }
    flush();
    assert_eq!(
        app_vm.lock().unwrap().route(),
        Screen::Send,
        "back on the form"
    );
    absent(&app, PRIORITY_BUTTON);
    assert!(!send.lock().unwrap().priority_offer_shown());
    assert!(!app.global::<SendForm>().get_priority_offer());
}

/// Fix-check a2 Gemini F1 (money): a "Send again at Priority" offer never
/// opens a sheet while another send is out. Core's re-draft of the refused
/// send lands late, after the user's own Next and Confirm; the strip's
/// Home leaves that send's sheet. Back on the form the Priority button is
/// hidden and its callback opens nothing, so no second Confirm sits beside
/// the send Core still holds. Red before P6-X31: the button showed, and
/// pressing it opened a confirmable review on the refused send's coins.
#[test]
fn the_priority_button_waits_while_a_send_is_out() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    find(&app, "Password").set_accessible_value("s3cret-test-only");
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    let res: Result<Txid, CoreError> = Err(CoreError::BroadcastRejected {
        reason: "tx: min relay fee not met".to_owned(),
        fee: true,
    });
    let request = send::priority_retry_request(&review.lock().unwrap(), &res)
        .expect("a fee refusal of a plain send asks for the re-draft");
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetClosed);
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, res, true);
    }
    send.lock().unwrap().end_draft();
    assert!(app_vm.lock().unwrap().pump_results(), "the sheet closed");
    flush();

    // The user sends again by hand before Core's re-draft is back.
    find(&app, "Next").mock_single_click(PointerEventButton::Left);
    assert_eq!(door.drafts().len(), 2, "Next drafts afresh");
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: false });
    {
        let mut sg = send.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(&app, &mut sg, &mut rg, Ok(plain_draft()), true);
    }
    assert!(app_vm.lock().unwrap().pump_results());
    flush();
    find(&app, "Password").set_accessible_value("s3cret-test-only");
    find(&app, "Confirm and send").mock_single_click(PointerEventButton::Left);
    let sent = door.confirms().0.len();
    assert_eq!(sent, 2, "the second send went out");
    {
        let mut sg = send.lock().unwrap();
        send::apply_priority_redraft(&app, &mut sg, request, Ok(priority_draft()));
    }
    app_vm.lock().unwrap().home_pressed();
    let _ = app_vm.lock().unwrap().pump_results();
    flush();
    app_vm.lock().unwrap().navigate(Screen::Send);
    let _ = app_vm.lock().unwrap().pump_results();
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "on the form");
    assert!(send.lock().unwrap().draft_in_flight(), "the form is frozen");
    absent(&app, PRIORITY_BUTTON);
    assert!(!app.global::<SendForm>().get_priority_offer());

    // The belt behind the hidden button: the function its press runs.
    assert!(
        !send::start_priority_review(&app, &send, &review, Some(&tx)),
        "no review while the send is out"
    );
    let _ = app_vm.lock().unwrap().pump_results();
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "no review opens");
    assert_ne!(
        review.lock().unwrap().draft_id(),
        Some(DraftId(8)),
        "the re-draft stays off the sheet"
    );
    assert_eq!(door.confirms().0.len(), sent, "nothing else was sent");
}

/// P5-FX-010: a DRAFT failure rides the app VM's toast queue — the sheet
/// stays closed, the route never moves, the form un-busies (retry is
/// possible).
#[test]
fn a_draft_failure_toasts_through_the_queue_and_never_opens() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    let depth_before = app_vm.lock().unwrap().route_depth();

    app.global::<SendForm>().invoke_next_pressed();
    assert_eq!(door.drafts().len(), 1, "the door fired");

    let err = CoreError::InsufficientFunds {
        required_sats: 200_000_000,
        available_sats: 100_000_000,
    };
    // The production closure posts the failure tagged with its Next's send
    // count (it may not hold the Rc — it posts; the pump checks the count,
    // P6-X47), then its event-loop body lands it (the testing backend
    // never runs the hop).
    let asked = send.lock().unwrap().send_epoch();
    let tx = app_vm.lock().unwrap().results_sender();
    send::post_draft_failure(&tx, asked, &err);
    assert!(
        !send::land_plain_draft(&app, &send, &review, Some(&tx), asked, Err(err)),
        "a failed draft is never on the sheet"
    );
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the posted result pumped"
    );
    flush();

    assert_eq!(
        app.global::<Router>().get_route(),
        9,
        "the sheet never opened"
    );
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        depth_before,
        "the stack never moved"
    );
    let toast = app.get_toast_message().to_string();
    assert!(
        toast.starts_with("Not enough funds"),
        "the draft error rides the queue: {toast}"
    );
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies"
    );
    assert!(
        !review.lock().unwrap().has_draft(),
        "no draft — retry from Next"
    );
}

// ── P6-H2: Cancel with the app VM wired (the production wiring) ──────────────
//
// The real bootstrap wires the send flow WITH the app VM (`wire_send(...,
// Some(&app_vm))`), and `wire_send` binds the same `Arc<Mutex<SendVm>>` onto
// that app VM. With the wiring, the Cancel handler used to hold the SendVm
// guard across `AppVm::send_sheet_cancelled`, which re-locks the SAME
// `std::sync::Mutex` on the UI thread — a deadlock (the ui-shots wedge
// behind this card: the run froze at "send: step cancel"). These tests run
// that exact path — an app-VM-wired sheet, the door's results through the
// pump, a real click on the Cancel chip — and a watchdog thread exits the
// test process if a click hangs, so a regression fails the suite instead of
// freezing it.

/// The door completion closure (the `on_done` shape `ReviewDoor` uses).
type DraftCbk = Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>;

/// A door that records the asset request and captures its completion
/// closure (the production closure posts `VmResult::AssetDraft` on the app
/// VM's result channel from inside it — the test invokes it as the command
/// thread would).
#[derive(Default)]
struct AssetDraftDoor {
    reqs: Mutex<Vec<AssetSendRequest>>,
    done: Mutex<Option<DraftCbk>>,
}

impl ReviewDoor for AssetDraftDoor {
    fn draft_send(&self, _req: SendRequest, _on_done: DraftCbk) {}
    fn draft_asset_send(&self, req: AssetSendRequest, on_done: DraftCbk) {
        self.reqs.lock().unwrap().push(req);
        *self.done.lock().unwrap() = Some(on_done);
    }
    fn confirm(
        &self,
        _id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
    }
}

/// A display-hex asset id (the creating NewAsset txid) padded to 64 chars.
fn aid(prefix: &str) -> String {
    format!("{prefix:0<64}")
}

/// A draft `Core::draft_asset_send` would hand back: one output carrying
/// the asset transfer (the asset output pays 0 RTM; the fees are on the
/// draft).
fn asset_draft_fixture(asset_id: &str) -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00], // P2PKH prefix (display only)
            address: Some(address),
            value_sats: Some(0),
            is_ours: false,
            asset: Some(AssetTransfer {
                asset_id: asset_id.to_owned(),
                is_unique: false,
                unique_id: None,
                amount: 200_000_000,
            }),
        }],
        miner_fee_sats: 20_000,
        special_fee_sats: Some(30_000),
        size_bytes: 150,
        warnings: Vec::new(),
        change_index: None,
        asset_change_index: None,
    }
}

/// P6-H2: the card's required watchdog — run `f` on this thread; a second
/// thread exits the test process with code 77 after ~20 s if `f` has not
/// returned (a re-locked `std::sync::Mutex` would otherwise freeze the
/// whole suite). A panic inside `f` is re-raised after the watchdog is
/// told off.
#[allow(clippy::disallowed_methods)] // P6-H2: the card mandates killing the process — a hung thread has no caller to return a Result to
fn with_deadlock_watchdog(what: &str, f: impl FnOnce()) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let what = what.to_owned();
    let w = std::thread::Builder::new()
        .name("p6-h2-watchdog".to_owned())
        .spawn(move || {
            for _ in 0..100 {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            if !flag.load(Ordering::SeqCst) {
                eprintln!(
                    "P6-H2 WATCHDOG: {what} hung >20 s — the SendVm lock is held \
                     across the app-VM call and re-locks the same Mutex on the \
                     UI thread (deadlock)"
                );
                std::process::exit(77);
            }
        })
        .expect("the watchdog spawns");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    done.store(true, Ordering::SeqCst);
    let _ = w.join();
    if let Err(e) = outcome {
        std::panic::resume_unwind(e);
    }
}

/// P6-H2: with the app VM wired the production way, clicking Cancel on the
/// PLAIN review sheet returns to the form (route 9) — the old handler held
/// the SendVm guard across `AppVm::send_sheet_cancelled` (which re-locks
/// the same Mutex on the UI thread) and froze the wallet; the watchdog
/// above turns that freeze into a failing test.
#[test]
fn cancel_with_app_vm_returns_to_the_form_without_deadlocking() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send); // [Home, Send]
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "the form");

    open_sheet_via_vm(&app, &send, &review, &door, &app_vm);
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");

    with_deadlock_watchdog("the Cancel click", || {
        click(app.as_ref(), &find_id(&app, "SendReviewSheet::cancel"));
    });
    flush();

    assert_eq!(app.global::<Router>().get_route(), 9, "back on the form");
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        2,
        "[Home, Send] — the sheet popped off the stack"
    );
    {
        let v = review.lock().unwrap();
        assert!(!v.has_draft(), "the draft dropped");
        assert!(!v.can_confirm());
    }
    assert!(!app.global::<SendReview>().get_sheet_open());
    assert!(
        !send.lock().unwrap().draft_in_flight(),
        "the form un-busies"
    );
    absent(&app, "Review send");

    // Next works again: the door gets a fresh request.
    app.global::<SendForm>().invoke_next_pressed();
    assert_eq!(door.drafts().len(), 2, "Next fires the door again");
}

/// P6-H2: the ASSET sheet's Cancel takes the SAME handler with the app VM
/// wired: it pops back to the asset detail (route 13) — not the send form —
/// and the detail keeps the form as the user left it. The support opens the
/// sheet through the full production wiring: `apply_assets` →
/// `open_asset_detail` → the detail's Send (the door fires) → the captured
/// completion posts `VmResult::AssetDraft` → the pump opens the sheet.
#[test]
fn cancel_with_app_vm_on_an_asset_sheet_returns_to_the_detail() {
    init_no_event_loop();
    let app = Rc::new(App::new().unwrap_or_else(|e| panic!("app: {e}")));
    app.show().unwrap_or_else(|e| panic!("app shows: {e}"));
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    let gam = aid("gam");
    let fake = Arc::new(AssetDraftDoor::default());
    let door: Arc<dyn ReviewDoor> = fake.clone();
    let app_vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None, // node-less: the door's results are driven by the test
        Duration::ZERO,
        Screen::Home,
    )));
    app_vm.lock().unwrap().start();
    {
        let mut v = app_vm.lock().unwrap();
        v.set_gui_settings(Chain::Regtest, false);
        v.apply_assets(
            vec![AssetBalance {
                asset_id: gam.clone(),
                meta: Some(AssetMeta {
                    name: "GAMMA".to_owned(),
                    decimals: 8,
                    unique: false,
                }),
                balance: 1_250_000_000,
                unique_ids: Vec::new(),
            }],
            HashMap::from([(gam.clone(), MetaSource::Verified)]),
        );
    }
    let (_send, review) = vm::wire_send(&app, Chain::Regtest, door.clone(), Some(&app_vm));
    app_vm.lock().unwrap().set_asset_review(review.clone());
    vm::assets::wire_asset_send(&app, &app_vm, &review, &door);
    app_vm.lock().unwrap().open_asset_detail(gam.clone());
    flush();
    assert_eq!(app.global::<Router>().get_route(), 13, "the asset detail");
    let depth_before_send = app_vm.lock().unwrap().route_depth();

    // The detail's form is filled through the UI and its Send pressed.
    type_into(app.as_ref(), &find(&app, "Address"), REGTEST_ADDR);
    type_into(app.as_ref(), &find(&app, "Amount (GAMMA)"), "2");
    flush();
    click(app.as_ref(), &find(&app, "Send"));
    flush();
    assert_eq!(
        fake.reqs.lock().unwrap().len(),
        1,
        "the door got the asset request"
    );

    // The command-thread result lands on the result channel (the closure
    // the door captured) and the pump opens the sheet (route 10).
    fake.done
        .lock()
        .unwrap()
        .take()
        .expect("the door captured on_done")(Ok(asset_draft_fixture(&gam)));
    assert!(
        app_vm.lock().unwrap().pump_results(),
        "the draft result was applied"
    );
    flush();
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");
    assert!(
        app.global::<SendReview>().get_is_asset(),
        "the sheet knows it is an asset draft"
    );

    with_deadlock_watchdog("the asset-sheet Cancel click", || {
        click(app.as_ref(), &find_id(&app, "SendReviewSheet::cancel"));
    });
    flush();

    assert_eq!(
        app.global::<Router>().get_route(),
        13,
        "back on the asset detail (not the send form)"
    );
    assert_eq!(
        app_vm.lock().unwrap().route_depth(),
        depth_before_send,
        "the sheet popped off the stack"
    );
    {
        let v = review.lock().unwrap();
        assert!(!v.has_draft(), "the sheet's draft dropped");
        assert!(!v.is_asset(), "the asset context cleared");
    }
    assert!(!app.global::<SendReview>().get_sheet_open());
    assert!(
        find(&app, "Send").accessible_enabled().unwrap_or(false),
        "the detail's form kept its values — Send is enabled again"
    );
}

/// P6-UI1 (Fable P6 019 item 1): the password field and "Confirm and send" are always on screen
/// because they live in a fixed footer; only the body above them scrolls. One sheet per test
/// (the testing platform initialises once per test thread).
fn assert_confirm_on_screen(route: i32, future: bool, w: f32, h: f32) {
    let app = sheet_at(route, w, h, future);
    for id in [
        "SendReviewSheet::password-field",
        "SendReviewSheet::confirm-btn",
    ] {
        let el = ElementHandle::find_by_element_id(&*app, id)
            .next()
            .unwrap_or_else(|| panic!("{id} not visible at {w}x{h} (future: {future})"));
        let bottom = el.absolute_position().y + el.size().height;
        assert!(
            bottom <= h + 0.5,
            "{id} bottom {bottom:.1} is below the {w}x{h} window (future: {future})"
        );
    }
}

#[test]
fn review_confirm_on_screen_plain_minimum() {
    assert_confirm_on_screen(10, false, 480.0, 360.0);
}

#[test]
fn review_confirm_on_screen_future_minimum() {
    assert_confirm_on_screen(11, true, 480.0, 360.0);
}

#[test]
fn review_confirm_on_screen_plain_default() {
    assert_confirm_on_screen(10, false, 1024.0, 700.0);
}

#[test]
fn review_confirm_on_screen_future_default() {
    assert_confirm_on_screen(11, true, 1024.0, 700.0);
}

/// P6-M4c (FINDINGS M4): a Fee included draft — the typed 2 RTM is the total
/// and the 0.0002 fee came out of the payment. The sheet shows "Recipient
/// gets 1.9998", "Fee 0.0002" and "Total sent 2" (not "Miner fee" / "Total
/// leaving your wallet"), Core's raw sat line is replaced by those rows, and
/// the future expander hides (Core refuses a future on a fee-included total).
#[test]
fn fee_included_draft_shows_recipient_fee_and_total_sent() {
    let (app, send, review, _door) = setup();
    {
        let mut s = send.lock().unwrap();
        s.set_fee_included(true);
        let req = s.build_request().expect("request");
        assert_eq!(req.amount, SendAmount::FeeIncluded(200_000_000));
        review.lock().unwrap().set_request(req);
    }
    let core_line = "fee included: total 200000000 sat = recipient 199980000 sat + fee 20000 sat (the fee comes out of the recipient's output)";
    open_with(
        &app,
        &send,
        &review,
        fake_draft(
            REGTEST_ADDR,
            200_000_000 - 20_000,
            None,
            vec![core_line.to_owned()],
        ),
    );
    for _ in 0..3 {
        flush();
    }
    assert!(find(&app, "Recipient gets 1.9998").is_valid());
    assert!(find(&app, "Fee 0.0002").is_valid());
    assert!(find(&app, "Total sent 2").is_valid());
    absent(&app, "Miner fee 0.0002");
    absent(&app, "Total leaving your wallet 2");
    absent(&app, format!("Warning: {core_line}").as_str());
    absent(&app, "Make this a Future");
}

// ── P6-V01 (Fable 006 / 008 / 009): the sheet through its real controls ──
//
// Typed through the window (`support::type_into` / `type_append` — key events
// into the focused box), clicked through `support::click` (which fails on a
// hidden or disabled element). No `invoke_*` on the global, no VM setter: the
// old tests reported the typing themselves (`invoke_days_edited`) and pressed
// the disabled Build through the global, which is how MF-7 got through.

use crate::support::input::{click, click_disabled, type_append, type_into, type_keys_focused};

/// Open the expander with a real click.
fn open_expander(app: &Rc<App>) {
    click(app.as_ref(), &find(app, "Make this a Future"));
    flush();
    assert!(
        find(app, "Make this a Future")
            .accessible_checked()
            .unwrap_or(false)
    );
}

/// The future params of the last rebuild the door received.
fn last_future(door: &FakeDoor) -> rl_core::api::FutureParams {
    door.drafts()
        .pop()
        .expect("the door got the rebuild")
        .future
        .expect("FutureParams")
}

/// MF-7 (Fable 006): type 5 into "Unlock after (blocks)" — Build enables
/// with no Enter, and a click on the ELEMENT sends maturity 5.
#[test]
fn typed_blocks_enable_build_and_the_click_sends_the_future() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    open_expander(&app);

    type_into(app.as_ref(), &find(&app, "Unlock after (blocks)"), "5");
    flush();
    assert!(
        find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "typing alone enables Build (MF-7)"
    );
    assert_eq!(
        review.lock().unwrap().blocks_text(),
        "5",
        "the VM saw the keystroke"
    );
    assert!(
        app.global::<SendReview>()
            .get_lock_line()
            .starts_with("Locked until 5 blocks after the transaction confirms"),
        "the lock sentence shows while typing"
    );
    click(app.as_ref(), &find(&app, "Build future send"));
    let p = last_future(&door);
    assert_eq!(p.maturity, Some(5));
    assert_eq!(p.lock_time, None);
}

/// P6-X07 (finding 105): Confirm is off while a future rebuild is in flight
/// (the sheet would show the new terms while the old draft is still the
/// one Confirm sends), and it comes back only with the rebuilt draft shown:
/// the click then confirms the NEW draft. Main kept Confirm enabled through
/// the rebuild.
#[test]
fn confirm_is_off_while_a_future_rebuild_is_pending() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    type_into(app.as_ref(), &find(&app, "Password"), "s3cret-test-only");
    flush();
    assert!(
        find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "the plain review is armed"
    );

    open_expander(&app);
    type_into(app.as_ref(), &find(&app, "Unlock after (blocks)"), "5");
    flush();
    click(app.as_ref(), &find(&app, "Build future send"));
    flush();
    assert_eq!(last_future(&door).maturity, Some(5), "the rebuild fired");
    assert!(review.lock().unwrap().building(), "the rebuild is pending");
    assert_eq!(
        find(&app, "Confirm and send").accessible_enabled(),
        Some(false),
        "Confirm is off while the future rebuilds"
    );
    assert!(!review.lock().unwrap().can_confirm());

    // The rebuilt draft lands (the `invoke_from_event_loop` body): the
    // future review shows it, and Confirm sends THAT draft.
    let mut rebuilt = fake_draft(
        REGTEST_ADDR,
        200_000_000,
        Some(30_000),
        vec!["This send creates a future that locks the coins until the unlock time".to_owned()],
    );
    rebuilt.id = DraftId(8);
    {
        let mut rg = review.lock().unwrap();
        send::apply_draft_result(&app, &mut rg, Ok(rebuilt), false);
    }
    flush();
    assert_eq!(app.global::<Router>().get_route(), 11, "the future review");
    assert!(app.global::<SendReview>().get_has_future());
    type_into(app.as_ref(), &find(&app, "Password"), "s3cret-test-only");
    flush();
    assert!(
        find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "Confirm is back with the rebuilt draft shown"
    );
    click(app.as_ref(), &find(&app, "Confirm and send"));
    assert_eq!(
        door.confirms().0,
        [DraftId(8)],
        "the click confirmed the rebuilt draft"
    );
}

/// The days / hours / minutes fields report each keystroke too: 1 d 2 h 3 min
/// typed, Build clicked → lock_time 93,780 s.
#[test]
fn typed_days_hours_minutes_enable_build() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    open_expander(&app);

    type_into(app.as_ref(), &find(&app, "Days"), "1");
    type_into(app.as_ref(), &find(&app, "Hours"), "2");
    type_into(app.as_ref(), &find(&app, "Minutes"), "3");
    flush();
    click(app.as_ref(), &find(&app, "Build future send"));
    let p = last_future(&door);
    assert_eq!(p.lock_time, Some(86_400 + 2 * 3_600 + 3 * 60));
    assert_eq!(p.maturity, None);
}

/// P6-V10: the permanent top strip (finding 016) takes 40 px off the sheet's
/// screen, so a long sheet body (the expander with both long-lock ack rows)
/// overflows the 1024x900 test window and its lower controls sit below the
/// body's fold. The body SCROLLS there — nothing is hidden or clipped: when
/// `label` is not fully inside the body's viewport, the kit bar must show,
/// and a pointer scroll on the body's Flickable (small steps; a negative delta
/// scrolls down in 1.18, toward an element still below the fold) brings it
/// fully into view. Returns the element, in view.
fn sheet_find(app: &App, label: &str) -> ElementHandle {
    let flick = ElementHandle::find_by_element_id(app, "SendReviewSheet::flick")
        .next()
        .expect("the review sheet's Flickable");
    let (fp, fs) = (flick.absolute_position(), flick.size());
    for _ in 0..80 {
        let mut dy = -24.0;
        if let Some(e) = ElementHandle::find_by_accessible_label(app, label).next() {
            let (p, s) = (e.absolute_position(), e.size());
            if s.height > 0.0 && p.y >= fp.y - 0.5 && p.y + s.height <= fp.y + fs.height + 0.5 {
                return e;
            }
            if p.y < fp.y - 0.5 {
                dy = 24.0; // above the viewport: scroll back up
            }
        }
        assert!(
            ElementHandle::find_by_element_id(app, "SendReviewSheet::scroll-bar")
                .next()
                .is_some(),
            "{label:?} is out of the sheet body's view, so the bar shows (the body scrolls)"
        );
        flick.scroll(0.0, dy);
        flush();
    }
    panic!("{label:?} never scrolled fully into the sheet body's viewport");
}

/// Over ten years: the ack switches are clicked (elements), Build stays
/// disabled until every needed ack is on, then the click sends the tier.
#[test]
fn typed_long_locks_need_the_acks_clicked() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    open_expander(&app);

    // One block over ten years: both acks.
    type_into(
        app.as_ref(),
        &find(&app, "Unlock after (blocks)"),
        "2628001",
    );
    flush();
    // P6-V10: with both ack rows up the sheet body overflows under the top
    // strip — each control is scrolled into the body's viewport first.
    assert!(
        !sheet_find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "no ack yet: Build off"
    );
    click(
        app.as_ref(),
        &sheet_find(&app, "I understand — locked over one year"),
    );
    flush();
    assert!(
        !sheet_find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "one ack of two: Build off"
    );
    click(
        app.as_ref(),
        &sheet_find(&app, "I understand — locked over ten years"),
    );
    flush();
    click(app.as_ref(), &sheet_find(&app, "Build future send"));
    let p = last_future(&door);
    assert_eq!(p.maturity, Some(2_628_001));
    assert_eq!(p.long_lock, LongLockOverride::OverTenYears);
}

/// Over one year only: one ack clicked, Build clicked → the tier.
#[test]
fn typed_one_year_lock_needs_its_ack_clicked() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    open_expander(&app);
    type_into(app.as_ref(), &find(&app, "Unlock after (blocks)"), "262801");
    flush();
    click(
        app.as_ref(),
        &find(&app, "I understand — locked over one year"),
    );
    flush();
    click(app.as_ref(), &find(&app, "Build future send"));
    let p = last_future(&door);
    assert_eq!(p.long_lock, LongLockOverride::OverOneYear);
}

/// Enter in an expander field presses Build once it is ready (and does
/// nothing before).
#[test]
fn enter_in_an_expander_field_builds_when_ready() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    open_expander(&app);
    let blocks = find(&app, "Unlock after (blocks)");
    click(app.as_ref(), &blocks);
    crate::support::input::press_key(app.as_ref(), slint::platform::Key::Return);
    assert_eq!(
        door.drafts().len(),
        0,
        "nothing typed: Enter builds nothing"
    );
    type_into(app.as_ref(), &blocks, "7");
    crate::support::input::press_key(app.as_ref(), slint::platform::Key::Return);
    assert_eq!(last_future(&door).maturity, Some(7), "Enter built it");
}

/// MF-9 (Fable 008): after a confirmed send, the next sheet's password box
/// is EMPTY (not the old dots) and Confirm is disabled until a password is
/// typed again. Proven through the box itself: a key appended to it yields
/// exactly that key (a box still holding the old password would yield
/// old + key).
#[test]
fn second_send_starts_with_an_empty_password_box() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();

    type_into(app.as_ref(), &find(&app, "Password"), "s3cret-test-only");
    click(app.as_ref(), &find(&app, "Confirm and send"));
    assert_eq!(door.confirms().1, [true]);
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Ok(Txid::of(&[7])), false);
    }
    flush();
    assert_eq!(app.global::<Router>().get_route(), 5, "home after the send");

    // The second send's sheet.
    open_with_plain(&app, &send, &review);
    flush();
    assert_eq!(app.global::<Router>().get_route(), 10);
    assert!(
        !find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "no password yet: Confirm off"
    );
    type_append(app.as_ref(), &find(&app, "Password"), "x");
    assert_eq!(
        app.global::<SendReview>().get_password().as_str(),
        "x",
        "the box was empty: nothing of the first password is left in it"
    );
    assert!(
        find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "typed again: Confirm on"
    );
}

/// A wrong password (Fable 008): the error shows, the box is empty and holds
/// the focus — the next keys land in it with no click.
#[test]
fn wrong_password_empties_the_box_and_keeps_the_focus() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();

    type_into(app.as_ref(), &find(&app, "Password"), "definitely-wrong");
    click(app.as_ref(), &find(&app, "Confirm and send"));
    assert_eq!(door.confirms().0.len(), 1);
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Err(CoreError::WrongPassword), false);
    }
    for _ in 0..3 {
        flush();
    }
    assert!(find(&app, "Wrong password").is_valid(), "the error line");
    type_keys_focused(app.as_ref(), "y");
    assert_eq!(
        app.global::<SendReview>().get_password().as_str(),
        "y",
        "the focus is back in the (empty) password box"
    );
}

/// Cancel with a typed password (Fable 008/009): the reopened sheet's box
/// is empty.
#[test]
fn cancel_empties_the_password_box() {
    let (app, send, review, _door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    type_into(
        app.as_ref(),
        &find(&app, "Password"),
        "typed-then-cancelled",
    );
    click(app.as_ref(), &find_id(&app, "SendReviewSheet::cancel"));
    flush();
    assert_eq!(app.global::<Router>().get_route(), 9, "back to the form");
    assert_eq!(app.global::<SendReview>().get_password().as_str(), "");

    open_with_plain(&app, &send, &review);
    flush();
    type_append(app.as_ref(), &find(&app, "Password"), "x");
    assert_eq!(
        app.global::<SendReview>().get_password().as_str(),
        "x",
        "the reopened box was empty"
    );
}

// ── P6-V07 (Fable 034 / 061 / 062 item 5 / 070 item 3c): the sheet is SEEN
// at the real sizes ──
//
// The scrollbar tests prove the body's rows can be reached; these prove the
// money is on screen whenever Confirm is: the total, the recipient row with
// its full address, and the expander's Build button after the toggle. The
// sheet opens through the product's `apply_plain_draft`, the toggle is
// clicked for real, and the window sizes are the real ones (480x360 is the
// minimum: under P6-V10's 40 px top strip the sheet gets 320 px of it).

/// `(x, y, width, height)` of the first visible element with this id.
fn rect_id(app: &App, id: &str) -> (f32, f32, f32, f32) {
    let el = find_id(app, id);
    let p = el.absolute_position();
    let s = el.size();
    (p.x, p.y, s.width, s.height)
}

/// The largest valid amount (the 21M supply less one sat) to the regtest
/// address: the widest amount text a recipient row can carry.
const LONG_AMOUNT_SATS: u64 = 2_099_999_999_999_999;

fn assert_money_seen_with_confirm(w: f32, h: f32) {
    let (app, send, review, _door) = setup_sized(w, h);
    open_with(
        &app,
        &send,
        &review,
        fake_draft(REGTEST_ADDR, LONG_AMOUNT_SATS, None, Vec::new()),
    );
    for _ in 0..5 {
        flush();
    }
    dump_geometry(&app, &format!("[money {w}x{h}]"));
    let at = format!("at {w}x{h}");

    // Confirm is on screen …
    let (_, cy, _, ch) = rect_id(&app, "SendReviewSheet::confirm-btn");
    assert!(cy + ch <= h + 0.5, "Confirm is inside the window {at}");
    let (_, fly, _, _) = rect_id(&app, "SendReviewSheet::flick");
    let (_, footer_top, _, _) = rect_id(&app, "SendReviewSheet::footer-rule");
    let (_, pwy, _, _) = rect_id(&app, "SendReviewSheet::password-field");

    // … so the total is too: inside the window, above the password box, and
    // never half under the footer's edge.
    let (_, ty, _, th) = rect_id(&app, "SendReviewSheet::fee-total");
    assert!(
        ty >= fly - 0.5,
        "the total's top {ty:.1} is inside the sheet {at}"
    );
    assert!(
        ty + th <= pwy + 0.5,
        "the total's bottom {:.1} is above the password box {pwy:.1} {at}",
        ty + th
    );
    assert!(
        !(ty < footer_top - 0.5 && ty + th > footer_top + 0.5),
        "the total straddles the footer edge {footer_top:.1} {at}"
    );

    // The recipient row: fully above the footer.
    // P6-V05 (Fable 033a): the sheet's amounts group thousands.
    let row_label = format!("{REGTEST_ADDR} 20,999,999.99999999 RTM");
    let row = find(&app, &row_label);
    let (rx, ry) = (row.absolute_position().x, row.absolute_position().y);
    let (rw, rh) = (row.size().width, row.size().height);
    assert!(
        ry >= fly - 0.5,
        "the recipient row's top {ry:.1} is in the body {at}"
    );
    assert!(
        ry + rh <= footer_top + 0.5,
        "the recipient row's bottom {:.1} is above the footer {footer_top:.1} {at}",
        ry + rh
    );

    // Its full address: on its own line under the amount, the whole row
    // width (minus the row's s3 paddings), inside the row — not sharing a
    // line with the amount, which is what made it elide (Fable 061).
    let (ax, ay, aw, ah) = rect_id(&app, "SendReviewSheet::addr-t");
    let (mx, my, mw, mh) = rect_id(&app, "SendReviewSheet::amount-t");
    assert!(
        ay >= my + mh - 0.5,
        "the address (y={ay:.1}) sits below the amount line (bottom {:.1}) {at}",
        my + mh
    );
    assert!(
        aw >= rw - 2.0 * 12.0 - 1.0,
        "the address gets the whole row width ({aw:.1} of {rw:.1}) {at}"
    );
    assert!(
        ax >= rx - 0.5 && ay + ah <= ry + rh + 0.5,
        "the address stays inside its row {at}"
    );
    assert!(
        mx + mw <= rx + rw + 0.5,
        "the amount never leaves the row (right {:.1} vs {:.1}) {at}",
        mx + mw,
        rx + rw
    );
}

#[test]
fn total_and_recipient_are_seen_with_confirm_at_the_minimum_window() {
    assert_money_seen_with_confirm(480.0, 360.0);
}

#[test]
fn total_and_recipient_are_seen_with_confirm_at_the_default_window() {
    assert_money_seen_with_confirm(1024.0, 700.0);
}

/// Opening "Make this a Future" with a real click (scrolled into view with
/// real wheel events first) leaves the Build button inside the body's
/// viewport — it used to open under the fixed footer.
fn assert_build_seen_after_the_toggle(w: f32, h: f32) {
    let (app, send, review, _door) = setup_sized(w, h);
    open_with_plain(&app, &send, &review);
    for _ in 0..5 {
        flush();
    }
    let at = format!("at {w}x{h}");
    let flick = find_id(&app, "SendReviewSheet::flick");
    let (_, footer_top, _, _) = rect_id(&app, "SendReviewSheet::footer-rule");
    let toggle_seen = |app: &App| {
        ElementHandle::find_by_accessible_label(app, "Make this a Future")
            .next()
            .is_some_and(|t| t.absolute_position().y + t.size().height <= footer_top + 0.5)
    };
    for _ in 0..20 {
        if toggle_seen(&app) {
            break;
        }
        flick.scroll(0.0, -40.0);
        flush();
    }
    assert!(toggle_seen(&app), "the toggle scrolls into view {at}");
    click(app.as_ref(), &find(&app, "Make this a Future"));
    for _ in 0..5 {
        flush();
    }
    // The expander opened (at the minimum window the body then scrolls the
    // toggle itself out of view to show Build, so read the state).
    assert!(
        app.global::<SendReview>().get_future_open(),
        "the expander opened {at}"
    );
    let (_, fy, _, fh) = rect_id(&app, "SendReviewSheet::flick");
    let (_, by, _, bh) = rect_id(&app, "SendReviewSheet::build-btn");
    assert!(
        by >= fy - 0.5 && by + bh <= fy + fh + 0.5,
        "Build (y={by:.1}..{:.1}) is inside the body's viewport ({fy:.1}..{:.1}) {at}",
        by + bh,
        fy + fh
    );
}

#[test]
fn build_is_seen_after_the_toggle_at_the_minimum_window() {
    assert_build_seen_after_the_toggle(480.0, 360.0);
}

#[test]
fn build_is_seen_after_the_toggle_at_the_default_window() {
    assert_build_seen_after_the_toggle(1024.0, 700.0);
}

/// Fable 062 item 5: a wrong password is printed ONCE (the line under the
/// field), not also by the field's own error line.
#[test]
fn a_wrong_password_is_printed_once() {
    let (app, send, review, _door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    type_into(app.as_ref(), &find(&app, "Password"), "definitely-wrong");
    click(app.as_ref(), &find(&app, "Confirm and send"));
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Err(CoreError::WrongPassword), false);
    }
    for _ in 0..3 {
        flush();
    }
    assert!(find(&app, "Wrong password").is_valid(), "the error line");
    let field_copies = find_id(&app, "SendReviewSheet::password-field")
        .query_descendants()
        .match_id("KitField::error-t")
        .find_all()
        .len();
    assert_eq!(field_copies, 0, "the field's own error line stays off");
}

// ── P6-V40b (finding 040b): what a rejected or partly sent send tells the user ──
//
// Through the real controls: Next and "Confirm and send" are clicked (they
// must be visible and enabled), the password is typed, and the toasts run out
// their own dwell (time steps). The door's result reaches the screens through
// the same hooks the send-result tests above use (the production closure's
// posts + `finish_confirm`), and rl-core's own warnings for the send
// (`send_warnings`, emitted on the bus before `confirm` returns) arrive
// through the pump's flush.

/// Let the on-screen toast run out its 4 s dwell, one 200 ms tick at a time
/// (the testing backend's time step fires the toast's Timer), until the
/// queue shows the next toast or none.
fn wait_out_toast(app: &App) {
    let before = app.get_toast_message();
    for _ in 0..60 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
        flush();
        if !app.get_toast_visible() || app.get_toast_message() != before {
            return;
        }
    }
    panic!("the toast {before:?} stayed past its dwell");
}

/// Open the sheet with a real click on the form's Next; the production
/// closure's posts are the test's, as in [`open_sheet_via_vm`].
fn open_sheet_by_click(
    app: &Rc<App>,
    send: &Arc<Mutex<SendVm>>,
    review: &Arc<Mutex<ReviewVm>>,
    door: &Arc<FakeDoor>,
    app_vm: &Rc<Mutex<AppVm>>,
) {
    click(app.as_ref(), &find(app, "Next"));
    assert_eq!(door.drafts().len(), 1, "the click drafted");
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetOpen { future: false });
    {
        let mut sg = send.lock().unwrap();
        let mut rg = review.lock().unwrap();
        send::apply_plain_draft(app, &mut sg, &mut rg, Ok(plain_draft()), true);
    }
    assert!(app_vm.lock().unwrap().pump_results());
    flush();
    assert_eq!(app.global::<Router>().get_route(), 10, "the sheet is open");
}

/// Type the password and click "Confirm and send".
fn confirm_by_hand(app: &Rc<App>, door: &FakeDoor) {
    type_into(app.as_ref(), &find(app, "Password"), "s3cret-test-only");
    click(app.as_ref(), &find(app, "Confirm and send"));
    assert_eq!(door.confirms().0, [DraftId(7)], "the click confirmed");
}

/// P6-X28 (the owner, 11-25, Q1 = A): after "rejected" (written senders on two
/// /16s refused it) the wallet has undone the record and freed the coins,
/// so the text says so: two network peers refused it (reason), nothing was
/// recorded, you can send again — and NOT V40b's "may still go through".
/// The text is on screen as the sheet closes back to the form — where Next
/// could send again.
#[test]
fn a_rejected_send_says_two_peers_refused_it_and_nothing_was_recorded() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_by_click(&app, &send, &review, &door, &app_vm);
    confirm_by_hand(&app, &door);

    let err = CoreError::BroadcastRejected {
        reason: "tx: bad-txns".to_owned(),
        fee: false,
    };
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetClosed);
    let _ = tx.send(vm::VmResult::SendErrorToast(send::confirm_error_message(
        &err,
    )));
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Err(err), true);
    }
    send.lock().unwrap().end_draft();
    assert!(app_vm.lock().unwrap().pump_results());
    flush();

    assert_eq!(app.global::<Router>().get_route(), 9, "back on the form");
    assert!(app.get_toast_visible(), "the message is on screen");
    let toast = app.get_toast_message().to_string();
    assert_eq!(
        toast,
        "Two network peers refused the send (tx: bad-txns). Nothing was recorded; you \
         can send again"
    );
    assert!(
        !toast.contains(rl_core::broadcast::MAY_STILL_GO_THROUGH),
        "the record is gone: no \"may still go through\": {toast}"
    );
    assert!(
        find(&app, "Next").accessible_enabled().unwrap_or(false),
        "the form could send again, and the text is already showing"
    );
}

/// P6-X53 (review C1): two peers refused the send but the record was KEPT
/// (a third peer relayed it back, or the undo failed): Core answers with
/// its own two sentences in a `CoreError::Other`. The form shows exactly
/// that text (no "Send failed:" in front of "may still go through"), the
/// toast stays until the user dismisses it (a re-send could pay twice), and
/// there is no Priority offer. Red before: "Send failed: …", gone after 4 s.
#[test]
fn x53_a_refusal_with_the_record_kept_stays_on_screen_as_cores_own_text() {
    const KEPT: &str = "Two network peers refused the send (tx: bad-txns). This payment \
                        may still go through; check Activity before sending again.";
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_by_click(&app, &send, &review, &door, &app_vm);
    vm::wire(&app, &app_vm);
    confirm_by_hand(&app, &door);

    // The text as rl-core builds it (spv.rs, `RecordingBroadcaster`).
    let res: Result<Txid, CoreError> = Err(CoreError::Other(format!(
        "{} (tx: bad-txns). {}.",
        rl_core::broadcast::REFUSED_BY_TWO_PEERS,
        rl_core::broadcast::MAY_STILL_GO_THROUGH
    )));
    assert!(
        send::priority_retry_request(&review.lock().unwrap(), &res).is_none(),
        "no Priority re-draft: the first send may still go through"
    );
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendSheetClosed);
    if let Err(e) = &res {
        let _ = tx.send(vm::VmResult::SendErrorToast(send::confirm_error_message(e)));
    }
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, res, true);
    }
    send.lock().unwrap().end_draft();
    assert!(app_vm.lock().unwrap().pump_results());
    flush();

    assert_eq!(app.global::<Router>().get_route(), 9, "back on the form");
    assert!(app.get_toast_visible(), "the message is on screen");
    assert_eq!(app.get_toast_message().to_string(), KEPT);
    // Sticky: it outlives the 4 s dwell and goes on Escape.
    for _ in 0..30 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
        flush();
    }
    assert!(app.get_toast_visible(), "it stays past 4 s");
    assert_eq!(app.get_toast_message().to_string(), KEPT, "it stays");
    assert!(!app.global::<SendForm>().get_priority_offer());
    assert!(!send.lock().unwrap().priority_offer_shown());
    absent(&app, PRIORITY_BUTTON);
    assert!(door.redrafts().is_empty(), "no Priority re-draft asked");
    crate::support::input::press_key(app.as_ref(), slint::platform::Key::Escape);
    flush();
    assert!(!app.get_toast_visible(), "Escape dismisses it");
    assert_eq!(door.drafts().len(), 1, "no other send started meanwhile");
}

/// P6-V40b item 3: a send written to one peer only, never echoed, with one
/// sender's reject: `confirm` returns Ok (the send went out — Home, recorded
/// like a success, never the failure path), and the warnings show one after
/// the other before the user can start another send: the reason with "may
/// still go through", then "Sent to one peer only", then "Sent …".
///
/// P6-X24 (the owner, 11-25, Q1 = A): the two caveats stay until the user
/// dismisses them (a 4 s wait leaves each on screen); only "Sent …" dwells
/// its 4 s. Red before: each caveat went after 4 s.
#[test]
fn an_unconfirmed_send_shows_the_reject_reason_and_the_one_peer_warning() {
    let (app, send, review, door, app_vm) = setup_app_vm();
    app_vm.lock().unwrap().navigate(Screen::Send);
    flush();
    open_sheet_by_click(&app, &send, &review, &door, &app_vm);
    // The app-level wiring (a toast's dismissal → the queue's next), as the
    // bootstrap runs it.
    vm::wire(&app, &app_vm);
    confirm_by_hand(&app, &door);

    let txid = Txid::of(&[7]);
    let notes = rl_core::broadcast::SendNotes {
        unconfirmed: true,
        one_peer: true,
        reject_reason: Some("tx: bad-txns".into()),
    };
    app_vm
        .lock()
        .unwrap()
        .handle_flush(&rl_gui::events::UiFlush {
            warnings: rl_core::broadcast::send_warnings(&notes),
            ..Default::default()
        });
    let tx = app_vm.lock().unwrap().results_sender();
    let _ = tx.send(vm::VmResult::SendConfirmed { txid });
    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Ok(txid), true);
    }
    send.lock().unwrap().end_draft();
    assert!(app_vm.lock().unwrap().pump_results());
    flush();
    assert_eq!(app.global::<Router>().get_route(), 5, "sent: Home");

    // What the user sees: each caveat outlives a 4 s wait and goes on
    // Escape (a real key press); then "Sent …" dwells its 4 s.
    let mut seen = Vec::new();
    for _ in 0..2 {
        assert!(app.get_toast_visible(), "a caveat shows (seen {seen:?})");
        let caveat = app.get_toast_message().to_string();
        for _ in 0..30 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
            flush();
        }
        assert!(app.get_toast_visible(), "{caveat:?} stays past 4 s");
        assert_eq!(app.get_toast_message().to_string(), caveat, "it stays");
        seen.push(caveat);
        crate::support::input::press_key(app.as_ref(), slint::platform::Key::Escape);
        flush();
    }
    assert!(app.get_toast_visible(), "the Sent toast shows");
    seen.push(app.get_toast_message().to_string());
    wait_out_toast(&app);
    assert!(!app.get_toast_visible(), "nothing else waits");
    assert_eq!(
        app.global::<Router>().get_route(),
        5,
        "Escape only dismissed toasts"
    );
    assert_eq!(
        seen,
        [
            "Sent — waiting for the network to confirm it. A peer rejected it \
             (tx: bad-txns). This payment may still go through; check Activity \
             before sending again. The coins stay reserved until it confirms (up \
             to 48 h)"
                .to_owned(),
            "Sent to one peer only — the second peer did not take it".to_owned(),
            send::sent_toast_message(txid),
        ]
    );
    assert_eq!(door.drafts().len(), 1, "no other send started meanwhile");
}

// ── P6-X53 (fix-check T6a): the future switch and the boxes while confirming ──

/// P6-X53 (a5 Fable F1, v1-blocking): "Make this a Future" switched off over
/// a BUILT future reads as a plain send, but the held draft is still the
/// future. Confirm stays off and a click starts no Core confirm; the lock line
/// keeps the future's own terms and says why. The switch back on arms the
/// future again. Red before P6-X53: Confirm was enabled with the switch off,
/// and its click confirmed the future (locked coins, the future fee).
#[test]
fn x53_the_switch_off_over_a_built_future_keeps_confirm_off() {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    flush();
    review.lock().unwrap().set_now(1_700_000_000);
    open_expander(&app);
    type_into(app.as_ref(), &find(&app, "Unlock after (blocks)"), "100");
    flush();
    click(app.as_ref(), &find(&app, "Build future send"));
    flush();
    assert_eq!(last_future(&door).maturity, Some(100), "the rebuild fired");
    let mut built = fake_draft(REGTEST_ADDR, 200_000_000, Some(30_000), Vec::new());
    built.id = DraftId(8);
    {
        let mut rg = review.lock().unwrap();
        send::apply_draft_result(&app, &mut rg, Ok(built), false);
    }
    flush();
    assert_eq!(app.global::<Router>().get_route(), 11, "the future review");
    let terms = app.global::<SendReview>().get_lock_line().to_string();
    assert!(
        terms.starts_with("Locked until 100 blocks after the transaction confirms"),
        "{terms}"
    );
    type_into(app.as_ref(), &find(&app, "Password"), "s3cret-test-only");
    flush();
    assert!(
        find(&app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "the built future is armed"
    );

    // The switch off (a real click): the held draft is still the future.
    click(app.as_ref(), &find(&app, "Make this a Future"));
    flush();
    assert_eq!(
        find(&app, "Make this a Future").accessible_checked(),
        Some(false),
        "the switch is off"
    );
    let line = format!("{terms} {}", ReviewVm::FUTURE_SWITCH_OFF_NOTE);
    assert_eq!(
        app.global::<SendReview>().get_lock_line().as_str(),
        line,
        "the future's own terms stay, the note says why Confirm is off"
    );
    assert!(find(&app, &line).is_valid(), "the line is on the sheet");
    click_disabled(app.as_ref(), &find(&app, "Confirm and send"));
    assert!(door.confirms().0.is_empty(), "the click started no confirm");
    // Belt: the gate the Confirm handler checks first (behind every way to
    // press) refuses too.
    assert!(
        !review.lock().unwrap().can_confirm(),
        "the VM gate refuses the switch-off future"
    );

    // The switch back on: the future's own terms, Confirm armed again.
    click(app.as_ref(), &find(&app, "Make this a Future"));
    flush();
    assert_eq!(app.global::<SendReview>().get_lock_line().as_str(), terms);
    type_into(app.as_ref(), &find(&app, "Password"), "s3cret-test-only");
    flush();
    click(app.as_ref(), &find(&app, "Confirm and send"));
    assert_eq!(
        door.confirms().0,
        [DraftId(8)],
        "with the switch on, Confirm sends the future the sheet shows"
    );
}

/// P6-X53: at the minimum width the lock line with the switch-off note runs
/// to about four lines. The line grows to hold them (it was fixed at two
/// lines' height, `Theme.s7`, so the note was drawn over the "Make this a
/// Future" switch below it), and the switch sits under the whole line. Red
/// with the fixed height: the line stays 40 px tall.
#[test]
fn x53_the_switch_off_note_fits_its_line_at_the_minimum_width() {
    let (app, _send, review, _door) = setup_sized(480.0, 900.0);
    {
        let mut rg = review.lock().unwrap();
        rg.set_now(1_700_000_000);
        rg.set_blocks("100");
        rg.begin_future_build();
        let draft = fake_draft(REGTEST_ADDR, 200_000_000, Some(30_000), Vec::new());
        send::apply_draft_result(&app, &mut rg, Ok(draft), false);
    }
    for _ in 0..3 {
        flush();
    }
    click(app.as_ref(), &find(&app, "Make this a Future"));
    for _ in 0..3 {
        flush();
    }
    let text = app.global::<SendReview>().get_lock_line().to_string();
    assert!(
        text.ends_with(ReviewVm::FUTURE_SWITCH_OFF_NOTE),
        "the note is on the line: {text}"
    );
    let line = find(&app, &text);
    let toggle = find(&app, "Make this a Future");
    let (ly, lh) = (line.absolute_position().y, line.size().height);
    assert!(
        lh > 40.0,
        "the line grows past two lines' height for its ~4 lines (h={lh})"
    );
    assert!(
        toggle.absolute_position().y >= ly + lh,
        "the switch sits under the whole line (line y={ly} h={lh}, switch y={})",
        toggle.absolute_position().y
    );
}

/// P6-X53 (a1 Gemini F5): while the confirm is out, the sheet's box is shut
/// (keys typed then go nowhere: the result wipes the box, so they were lost),
/// and a refusal that keeps the sheet gives the box back, empty, with the
/// focus in it for the retry. The same rule P6-X24 gave the Tools sheet.
/// Red before P6-X53: the box stayed enabled and took the keys.
fn x53_the_box_is_shut_while_confirming(
    label: &str,
    code: bool,
    refusal: CoreError,
    typed: fn(&App) -> String,
) {
    let (app, send, review, door) = setup();
    open_with_plain(&app, &send, &review);
    if code {
        // Core's lock status, as the app VM hands it: two-step unlock on and
        // the sending window shut, so the sheet asks for the code.
        let mut rg = review.lock().unwrap();
        rg.set_auth(rl_gui::vm::spend_window::SheetAuth::Code, true);
        send::sync_review(&app, &mut rg);
    }
    flush();
    type_into(app.as_ref(), &find(&app, label), "123456");
    flush();
    click(app.as_ref(), &find(&app, "Confirm and send"));
    flush();
    assert!(review.lock().unwrap().confirming(), "{label}: confirming");
    assert!(door.drafts().is_empty(), "{label}: no other draft");
    assert_eq!(
        find(&app, label).accessible_enabled(),
        Some(false),
        "{label}: the box is shut while confirming"
    );
    type_keys_focused(app.as_ref(), "99");
    assert_eq!(typed(&app), "", "{label}: the keys went nowhere");

    {
        let mut rg = review.lock().unwrap();
        send::finish_confirm(&app, &mut rg, Err(refusal), false);
    }
    flush();
    assert_eq!(
        app.global::<Router>().get_route(),
        10,
        "{label}: the sheet stays"
    );
    assert_ne!(
        find(&app, label).accessible_enabled(),
        Some(false),
        "{label}: the box is back"
    );
    assert_eq!(typed(&app), "", "{label}: the box is empty");
    type_keys_focused(app.as_ref(), "42");
    assert_eq!(
        typed(&app),
        "42",
        "{label}: the focus is back in the box for the retry"
    );
}

#[test]
fn x53_the_password_box_is_shut_while_confirming() {
    x53_the_box_is_shut_while_confirming("Password", false, CoreError::WrongPassword, |app| {
        app.global::<SendReview>().get_password().to_string()
    });
}

#[test]
fn x53_the_code_box_is_shut_while_confirming() {
    x53_the_box_is_shut_while_confirming("Code", true, CoreError::SecondFactorWrong, |app| {
        app.global::<SendReview>().get_code().to_string()
    });
}
