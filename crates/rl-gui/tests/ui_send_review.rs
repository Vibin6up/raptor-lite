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
    CoreError, Draft, DraftId, LongLockOverride, ScriptView, SecretString, SendAmount, SendRequest,
};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::vm::send::{self, ReviewDoor, ReviewVm, SendVm};
use rl_gui::{App, Router, SendForm, SendReview};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::PointerEventButton;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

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
    confirm_ids: Arc<Mutex<Vec<DraftId>>>,
    confirm_pw_nonempty: Arc<Mutex<Vec<bool>>>,
}

impl FakeDoor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            draft_reqs: Arc::new(Mutex::new(Vec::new())),
            confirm_ids: Arc::new(Mutex::new(Vec::new())),
            confirm_pw_nonempty: Arc::new(Mutex::new(Vec::new())),
        })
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
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    // The sheet is ~765 logical px tall at the cap — give the window room
    // so every element stays above the fold (default test window: 480x693).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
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
    send::wire_review(&app, &review, &send_vm, &door_dyn);
    send::wire_next_review(&app, &send_vm, &review, &door_dyn);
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
    send::apply_plain_draft(app, &mut sg, &mut rg, Ok(plain_draft()));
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
    assert_eq!(req.fee_rate_sats_per_vb, None, "the Normal preset");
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
    assert!(find(&app, "Total 2.0002").is_valid());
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
        send::apply_draft_result(&app, &mut rg, Ok(draft));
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
    find(&app, "Make this a Future").mock_single_click(PointerEventButton::Left);
    flush();
    assert!(
        find(&app, "Make this a Future")
            .accessible_checked()
            .unwrap_or(false)
    );
    assert!(find(&app, "Unlock after (blocks)").is_valid());
    assert!(find(&app, "Days").is_valid());

    // Type 2 days (the two-way binding) and report it the way Enter would.
    find(&app, "Days").set_accessible_value("2");
    app.global::<SendReview>().invoke_days_edited("2".into());
    flush();
    assert!(
        find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "a trigger set → Build on"
    );

    // Build: the door gets the request — with `lock_time 172800`.
    find(&app, "Build future send").mock_single_click(PointerEventButton::Left);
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
        send::apply_draft_result(&app, &mut rg, Ok(draft));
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

    find(&app, "Make this a Future").mock_single_click(PointerEventButton::Left);
    flush();
    find(&app, "Unlock after (blocks)").set_accessible_value("262801"); // one block over a year
    app.global::<SendReview>()
        .invoke_blocks_edited("262801".into());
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

    // Pressing Build (directly — the disabled button ignores clicks) is
    // refused: no door call, the sheet stays on the draft.
    app.global::<SendReview>().invoke_build_future_pressed();
    assert_eq!(door.drafts().len(), 0, "refused → no door call");
    assert_eq!(app.global::<Router>().get_route(), 10);
    assert!(find(&app, "Over one year — tick \"I understand\" to continue").is_valid());

    // Tick the ack (a real click): the error clears, Build enables, and the
    // request carries the tier.
    find(&app, "I understand — locked over one year").mock_single_click(PointerEventButton::Left);
    flush();
    absent(&app, "Over one year — tick \"I understand\" to continue");
    assert!(
        find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "the ack un-refuses the expander"
    );
    find(&app, "Build future send").mock_single_click(PointerEventButton::Left);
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
        send::finish_confirm(&app, &mut rg, Err(CoreError::WrongPassword));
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

/// A correct password: the txid rides the toast, the sheet navigates home
/// (route 5) and the form un-busies behind it.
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
        send::finish_confirm(&app, &mut rg, Ok(txid));
    }
    flush();

    assert_eq!(app.global::<Router>().get_route(), 5, "Screen::Home");
    let toast = app.get_toast_message().to_string();
    assert_eq!(toast, format!("Sent {}", txid));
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

    find_id(&app, "SendReviewSheet::cancel").mock_single_click(PointerEventButton::Left);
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
