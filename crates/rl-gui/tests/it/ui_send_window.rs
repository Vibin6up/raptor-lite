//! P6-V19b: the review sheet and the top strip follow the spending window
//! (lock-2fa spec §5 V19; findings 011 cards 4-6, 066 card 5).
//!
//! The sheet's mode comes from Core's `LockStatus` only (read through the
//! review door): the window open, or "Ask again before sending" off — the
//! row "Unlocked m:ss · Lock now" and Confirm calls `confirm_unlocked`; the
//! window shut — the code box (2FA) or the password box (no 2FA). The lock
//! tooltip's line (`TopStrip.lock-detail`) has the spec's four texts and is
//! written once a second only while the tooltip (or the row) shows.
//!
//! The door is a fake whose `lock_status` answers at once with the status
//! the test sets (the production door asks Core on the command thread);
//! its confirms only record what they were asked (the testing backend never
//! fires `invoke_from_event_loop`, so a test delivers a confirm's result
//! through `send::land_confirm`, the body the event loop would run). Times
//! go through the app VM's clock seams (`set_last_activity_at`,
//! `on_auto_lock_tick_at`) — never sleeps. Every press and every typed box
//! goes through `support::input` (a user click, real key events); no global
//! is written directly.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::support::input;
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetSendRequest, CoreError, Draft, DraftId, IpfsPreviews, LockStatus, ScriptView,
    SecretString, SendRequest, ServicesSettings, Settings,
};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::vm::send::{self, ReviewDoor, ReviewVm, SendVm};
use rl_gui::vm::{self as vm, AppVm, VmResult, router::Screen};
use rl_gui::{App, Router, SendForm, SendReview, TopStrip};
use slint::ComponentHandle;
use slint::LogicalPosition;
use slint::platform::{Key, WindowEvent};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// A valid regtest address (the send tests' payee).
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
/// A test-only password / code (never a real secret).
const PW: &str = "Kp4!zW9#mQ2x";
const CODE: &str = "123456";
/// The idle limit the countdown tests use (15 minutes).
const AUTO_LOCK: Duration = Duration::from_secs(900);

fn flush() {
    slint::platform::update_timers_and_animations();
}

thread_local! {
    /// The testing platform is set once per thread (a test that builds
    /// several apps — one per state or size — must not set it twice).
    static PLATFORM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn init_platform() {
    if !PLATFORM.with(|p| p.replace(true)) {
        init_no_event_loop();
    }
}

/// What the fake door was asked (secrets recorded only as non-empty).
#[derive(Default)]
struct Calls {
    status_reads: usize,
    drafts: usize,
    /// P6-X47: the amount each `draft_send` asked for.
    draft_amounts: Vec<rl_core::api::SendAmount>,
    /// P6-X76a: the future terms each `draft_send` carried (`None` = plain).
    draft_futures: Vec<Option<rl_core::api::FutureParams>>,
    confirm: Vec<(DraftId, bool)>,
    unlocked: Vec<DraftId>,
    with_code: Vec<(DraftId, bool)>,
}

/// A `draft_send` callback the fake door keeps (P6-W36: a test answers a
/// future rebuild late, after the sheet went).
type DraftDone = Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>;

/// The fake Core door: `lock_status` answers at once with `status`.
struct FakeDoor {
    status: Mutex<LockStatus>,
    calls: Mutex<Calls>,
    draft_done: Mutex<Option<DraftDone>>,
}

impl FakeDoor {
    fn set_status(&self, st: LockStatus) {
        *self.status.lock().unwrap() = st;
    }
    fn calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.calls.lock().unwrap()
    }
}

impl ReviewDoor for FakeDoor {
    fn draft_send(&self, req: SendRequest, on_done: DraftDone) {
        let mut calls = self.calls();
        calls.drafts += 1;
        calls.draft_amounts.push(req.amount);
        calls.draft_futures.push(req.future);
        drop(calls);
        *self.draft_done.lock().unwrap() = Some(on_done);
    }
    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
    }
    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.calls().confirm.push((id, !password.is_empty()));
    }
    fn lock_status(
        &self,
        on_done: Box<dyn FnOnce(Result<LockStatus, CoreError>) + Send + 'static>,
    ) {
        self.calls().status_reads += 1;
        let st = *self.status.lock().unwrap();
        on_done(Ok(st));
    }
    fn confirm_unlocked(
        &self,
        id: DraftId,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.calls().unlocked.push(id);
    }
    fn confirm_with_code(
        &self,
        id: DraftId,
        code: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        self.calls().with_code.push((id, !code.is_empty()));
    }
}

/// Core's status for an unlocked wallet.
fn status(second_factor: bool, ask_again: bool, window_secs: Option<u32>) -> LockStatus {
    LockStatus {
        exists: true,
        unlocked: true,
        second_factor,
        ask_again,
        spend_secs_left: window_secs,
        ..LockStatus::default()
    }
}

struct Setup {
    app: Rc<App>,
    send: Arc<Mutex<SendVm>>,
    review: Arc<Mutex<ReviewVm>>,
    door: Arc<FakeDoor>,
    door_dyn: Arc<dyn ReviewDoor>,
    vm: Rc<Mutex<AppVm>>,
}

impl Setup {
    fn pump(&self) {
        let _ = self.vm.lock().unwrap().pump_results();
        flush();
    }
    fn tx(&self) -> std::sync::mpsc::Sender<VmResult> {
        self.vm.lock().unwrap().results_sender()
    }
    fn route(&self) -> i32 {
        self.app.global::<Router>().get_route()
    }
    fn tick(&self, now: Instant, wall: SystemTime) {
        self.vm.lock().unwrap().on_auto_lock_tick_at(now, wall);
    }
}

/// The production wiring (the bootstrap's `wire` then `wire_send`) on an
/// unlocked wallet at Home, the door answering `st`.
fn setup_sized(st: LockStatus, width: f32, height: f32) -> Setup {
    init_platform();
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
    let door = Arc::new(FakeDoor {
        status: Mutex::new(st),
        calls: Mutex::new(Calls::default()),
        draft_done: Mutex::new(None),
    });
    let door_dyn: Arc<dyn ReviewDoor> = door.clone();
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        AUTO_LOCK,
        Screen::Home,
    )));
    vm.lock().unwrap().start();
    vm::wire(&app, &vm);
    let (send, review) = vm::wire_send(&app, Chain::Regtest, door_dyn.clone(), Some(&vm));
    vm.lock().unwrap().set_asset_review(review.clone());
    let s = Setup {
        app,
        send,
        review,
        door,
        door_dyn,
        vm,
    };
    // Unlocked (Core's unlock result, as the lock screen's Unlock posts it).
    let _ = s.tx().send(VmResult::Unlock(Ok(())));
    s.pump();
    assert_eq!(s.route(), 5, "unlocked, at Home");
    s
}

fn setup(st: LockStatus) -> Setup {
    setup_sized(st, 1024.0, 900.0)
}

/// The draft the fake Core hands back (one 2 RTM output).
fn draft() -> Draft {
    let address = Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("address");
    Draft {
        id: DraftId(7),
        inputs: Vec::new(),
        outputs: vec![ScriptView {
            script: vec![0x76, 0xa9, 0x14, 0x00],
            address: Some(address),
            value_sats: Some(200_000_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: 20_000,
        special_fee_sats: None,
        size_bytes: 226,
        warnings: Vec::new(),
        change_index: None,
        asset_change_index: None,
    }
}

/// Open the sheet the way a landed draft does: the production closure
/// posts `SendSheetOpen` and applies the draft (the event-loop body the
/// testing backend never fires); the pump pushes the sheet route.
fn open_sheet(s: &Setup) {
    // P6-X54 (T6b): a plain sheet opens only over its form (route 9), as in
    // production; a test that starts at Home goes to the form first.
    if s.route() != 9 {
        go_to_send(s);
    }
    let _ = s.tx().send(VmResult::SendSheetOpen { future: false });
    {
        let mut sg = s.send.lock().unwrap();
        let mut rg = s.review.lock().unwrap();
        send::apply_plain_draft(&s.app, &mut sg, &mut rg, Ok(draft()), true);
    }
    s.pump();
    flush();
    assert_eq!(s.route(), 10, "the review sheet is open");
}

/// Deliver a confirm's result the way the event loop would.
fn land(s: &Setup, res: Result<Txid, CoreError>) {
    let tx = s.tx();
    send::land_confirm(
        &s.app,
        &s.review,
        &s.send,
        &s.door_dyn,
        Some(&tx),
        DraftId(7),
        res,
    );
    s.pump();
    flush();
}

fn find(app: &App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
}

fn shown(app: &App, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .is_some()
}

fn id_shown(app: &App, id: &str) -> bool {
    ElementHandle::find_by_element_id(app, id).next().is_some()
}

/// A user click (P6-V02: asserts the control is visible and enabled).
fn click(app: &App, label: &str) {
    input::click(app, &find(app, label));
    flush();
}

/// A user typing into the box with this label (real key events).
fn type_in(app: &App, label: &str, text: &str) {
    input::type_into(app, &find(app, label), text);
    flush();
}

const PASSWORD_BOX: &str = "SendReviewSheet::password-field";
const CODE_BOX: &str = "SendReviewSheet::code-field";

/// Which footer the sheet shows.
fn mode(app: &App) -> (&'static str, bool, bool, bool) {
    (
        "row/code/password",
        shown(app, "Lock now"),
        id_shown(app, CODE_BOX),
        id_shown(app, PASSWORD_BOX),
    )
}

/// Both clocks now — the base every countdown test pins its readings to.
fn clocks() -> (Instant, SystemTime) {
    (Instant::now(), SystemTime::now())
}

/// Both clocks `secs` before `base`.
fn before(base: (Instant, SystemTime), secs: u64) -> (Instant, SystemTime) {
    let d = Duration::from_secs(secs);
    (base.0.checked_sub(d).expect("uptime"), base.1 - d)
}

/// Window open: the row shows (window time) and Confirm sends with no
/// password through Core's `confirm_unlocked`.
#[test]
fn window_open_shows_the_row_and_confirm_sends_without_a_password() {
    let s = setup(status(false, true, Some(190)));
    open_sheet(&s);
    assert_eq!(
        mode(&s.app),
        ("row/code/password", true, false, false),
        "the row, no box"
    );
    assert!(shown(&s.app, "Unlocked 3:10"), "the window time");
    assert!(shown(&s.app, "Lock now"));
    click(&s.app, "Confirm and send");
    assert_eq!(
        s.door.calls().unlocked,
        [DraftId(7)],
        "confirm_unlocked, no password"
    );
    assert!(s.door.calls().confirm.is_empty(), "no password confirm");
    assert!(s.door.calls().with_code.is_empty());
}

/// Window closed, 2FA on: the code box (no password box, no row); Confirm
/// opens the window with the code and sends.
#[test]
fn window_closed_with_2fa_shows_the_code_box() {
    let s = setup(status(true, true, None));
    open_sheet(&s);
    assert_eq!(
        mode(&s.app),
        ("row/code/password", false, true, false),
        "the code box"
    );
    assert!(!shown(&s.app, "Lock now"));
    type_in(&s.app, "Code", CODE);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().with_code, [(DraftId(7), true)]);
    assert!(s.door.calls().unlocked.is_empty() && s.door.calls().confirm.is_empty());
    // 008/009: the box empties at the press.
    assert_eq!(s.app.global::<SendReview>().get_code(), "");
}

/// P6-X54 gate fix (ui_send_live red on main + X54): the toast chip sits at
/// the bottom centre, over the sheet's "Confirm and send" at 1024x900, and
/// since X54 a click on the chip closes it and goes nowhere else. A click
/// aimed at Confirm while a toast covers it closes the toast and sends
/// nothing (no send through a chip the user can see); the next click sends.
/// Red before X54: the chip had no TouchArea and the first click sent.
#[test]
fn a_toast_over_confirm_takes_the_click_and_nothing_is_sent() {
    let s = setup(status(false, true, None));
    open_sheet(&s);
    type_in(&s.app, "Password", PW);
    s.vm.lock().unwrap().push_toast(vm::Toast {
        kind: vm::ToastKind::Warning,
        message: "Few peers connected (2)".to_owned(),
        sticky: false,
    });
    flush();
    assert!(s.app.get_toast_visible(), "the toast shows");
    let confirm = find(&s.app, "Confirm and send");
    let chip = ElementHandle::find_by_accessible_label(&*s.app, "Few peers connected (2)")
        .find(|e| e.accessible_role() == Some(AccessibleRole::ContentInfo))
        .expect("the toast chip");
    let (p, z) = (confirm.absolute_position(), confirm.size());
    let (cx, cy) = (p.x + z.width / 2.0, p.y + z.height / 2.0);
    let (cp, cz) = (chip.absolute_position(), chip.size());
    assert!(
        cx >= cp.x && cx <= cp.x + cz.width && cy >= cp.y && cy <= cp.y + cz.height,
        "the chip ({cp:?} {cz:?}) covers Confirm's centre ({cx}, {cy})"
    );
    // A user click at Confirm's spot (visible and enabled): the pointer
    // lands on the chip.
    input::click(&*s.app, &confirm);
    flush();
    assert!(!s.app.get_toast_visible(), "the click closed the toast");
    assert!(s.door.calls().confirm.is_empty(), "nothing was sent");
    assert!(
        !s.app.global::<SendReview>().get_confirming(),
        "no send in flight"
    );
    click(&s.app, "Confirm and send");
    assert_eq!(
        s.door.calls().confirm,
        [(DraftId(7), true)],
        "the next click sends"
    );
}

/// Window closed, no 2FA: the password box, as today (the legacy confirm).
#[test]
fn window_closed_without_2fa_shows_the_password_box() {
    let s = setup(status(false, true, None));
    open_sheet(&s);
    assert_eq!(
        mode(&s.app),
        ("row/code/password", false, false, true),
        "the password box"
    );
    type_in(&s.app, "Password", PW);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().confirm, [(DraftId(7), true)]);
    assert_eq!(s.app.global::<SendReview>().get_password(), "");
}

/// `SpendingWindowClosed` at Confirm: the status is read again, the box
/// shows (here the code box, 2FA on) and the draft survives — the next
/// Confirm sends the SAME draft with the code.
#[test]
fn window_closed_at_confirm_brings_the_box_back_and_keeps_the_draft() {
    let s = setup(status(true, true, Some(4)));
    open_sheet(&s);
    assert!(shown(&s.app, "Lock now"), "the window was open");
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().unlocked, [DraftId(7)]);
    let reads = s.door.calls().status_reads;
    // The window shut before Core checked it.
    s.door.set_status(status(true, true, None));
    land(&s, Err(CoreError::SpendingWindowClosed));
    assert!(
        s.door.calls().status_reads > reads,
        "the status is read again"
    );
    assert_eq!(s.route(), 10, "the sheet stays");
    assert_eq!(
        mode(&s.app),
        ("row/code/password", false, true, false),
        "the code box"
    );
    assert!(
        shown(&s.app, "The sending window closed."),
        "the reason shows"
    );
    assert_eq!(
        s.review.lock().unwrap().draft_id(),
        Some(DraftId(7)),
        "the draft stays"
    );
    type_in(&s.app, "Code", CODE);
    click(&s.app, "Confirm and send");
    assert_eq!(
        s.door.calls().with_code,
        [(DraftId(7), true)],
        "the same draft"
    );
}

/// P6-W31 (the focus join): Core's spend status lands after the sheet
/// opened, so its box changes after the arrival ask. Here the window is open:
/// the password box the sheet opened with gives way to the row and the root
/// takes the focus, so Escape works (before, the focus went with the box).
/// Then a fresh status says the window shut: the password box that appears
/// takes the focus (it got none before).
#[test]
fn a_box_that_appears_after_arrival_takes_the_focus() {
    let s = setup(status(false, true, Some(60)));
    open_sheet(&s);
    assert!(shown(&s.app, "Lock now"), "the window was open: the row");
    assert!(
        s.app.get_root_focused(),
        "no box on arrival: the root holds the focus"
    );
    s.door.set_status(status(false, true, None));
    let _ = s
        .tx()
        .send(VmResult::SpendStatus(Ok(status(false, true, None))));
    s.pump();
    flush();
    assert_eq!(
        mode(&s.app),
        ("row/code/password", false, false, true),
        "the password box"
    );
    let ring = crate::ui_focus::one_ring(&s.app, "the box that appeared");
    assert!(
        ring.marks(&crate::ui_focus::Bx::of(&find(&s.app, "Password"))),
        "the password box takes the focus (ring {ring:?})"
    );
}

/// P6-W36: Core's status says the sending window shut (the password box
/// comes), then the next key is typed.
fn shut_window_then_type(s: &Setup, key: &str) {
    s.door.set_status(status(false, true, None));
    let _ = s
        .tx()
        .send(VmResult::SpendStatus(Ok(status(false, true, None))));
    s.pump();
    flush();
    assert_eq!(
        mode(&s.app),
        ("row/code/password", false, false, true),
        "the window shut: the password box"
    );
    input::type_keys_focused(s.app.as_ref(), key);
    flush();
}

/// P6-W36 (delta review a5 F9): the sending window runs out while the user
/// types the future's blocks on the sheet (route 10, "Make this a Future"
/// open). The password box that comes leaves the focus where it is: the
/// next key still lands in the blocks field, none in the password box.
/// Red: the box's `init` (and app.slint's join) focused it whatever held
/// the focus, so the "5" went into the password box.
#[test]
fn a_box_that_appears_while_the_user_types_leaves_the_focus() {
    let s = setup(status(false, true, Some(60)));
    open_sheet(&s);
    assert!(shown(&s.app, "Lock now"), "the window is open: the row");
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "10");
    shut_window_then_type(&s, "5");
    let g = s.app.global::<SendReview>();
    assert_eq!(
        g.get_blocks_text(),
        "105",
        "the key went to the blocks field"
    );
    assert_eq!(g.get_password(), "", "no key in the password box");
}

/// P6-W36 (delta review a5 F9): the same on the future review (route 11,
/// a landed rebuild): the window runs out while the user edits its blocks
/// field, and the next key still lands there. Red: as above.
#[test]
fn a_box_that_appears_on_the_future_review_leaves_the_focus() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let done = start_future_rebuild(&s);
    land_rebuild(&s, done);
    assert_eq!(s.route(), 11, "the future review");
    assert!(shown(&s.app, "Lock now"), "the window is open: the row");
    type_in(&s.app, "Unlock after (blocks)", "12");
    shut_window_then_type(&s, "0");
    let g = s.app.global::<SendReview>();
    assert_eq!(
        g.get_blocks_text(),
        "120",
        "the key went to the blocks field"
    );
    assert_eq!(g.get_password(), "", "no key in the password box");
}

/// The switch off ("Ask again before sending"): the row shows the idle
/// time left and Confirm sends with nothing typed.
#[test]
fn switch_off_shows_the_idle_time_and_confirm_sends() {
    let s = setup(status(true, false, None));
    open_sheet(&s);
    assert!(shown(&s.app, "Lock now"), "the row");
    let base = clocks();
    let (t0, w0) = before(base, 60);
    s.vm.lock().unwrap().set_last_activity_at(t0, w0);
    let d = Duration::from_secs(80);
    s.tick(base.0 + d, base.1 + d);
    flush();
    // 900 s limit, 140 s idle: 760 s left.
    assert!(shown(&s.app, "Unlocked 12:40"), "the idle time left");
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().unlocked, [DraftId(7)]);
    assert!(s.door.calls().confirm.is_empty() && s.door.calls().with_code.is_empty());
}

/// "Lock now" cancels the sheet (back to the form, the draft dropped) and
/// locks the wallet.
#[test]
fn lock_now_cancels_the_sheet_and_locks() {
    let s = setup(status(false, true, Some(200)));
    open_sheet(&s);
    let before = s.vm.lock().unwrap().sheet_cancel_count();
    click(&s.app, "Lock now");
    s.pump();
    assert_eq!(
        s.vm.lock().unwrap().sheet_cancel_count(),
        before + 1,
        "the sheet cancelled"
    );
    assert_eq!(
        s.review.lock().unwrap().draft_id(),
        None,
        "the draft dropped"
    );
    assert_eq!(s.route(), 0, "the lock screen");
    assert!(s.door.calls().unlocked.is_empty(), "nothing sent");
}

/// The idle auto-lock cancels an open sheet too, and its boxes empty
/// (008/009): a typed password does not outlive the sheet.
#[test]
fn auto_lock_cancels_the_sheet_and_empties_the_boxes() {
    let s = setup(status(false, true, None));
    open_sheet(&s);
    type_in(&s.app, "Password", PW);
    let before = s.vm.lock().unwrap().sheet_cancel_count();
    let (t0, w0) = clocks();
    s.vm.lock().unwrap().set_last_activity_at(t0, w0);
    // Past the 15-minute limit: the timer asks Core to lock; the next tick
    // pumps the lock.
    let later = Duration::from_secs(901);
    s.tick(t0 + later, w0 + later);
    s.tick(t0 + later, w0 + later);
    flush();
    assert_eq!(s.route(), 0, "the lock screen");
    assert_eq!(
        s.vm.lock().unwrap().sheet_cancel_count(),
        before + 1,
        "the sheet cancelled"
    );
    assert_eq!(
        s.review.lock().unwrap().draft_id(),
        None,
        "the draft dropped"
    );
    assert_eq!(s.app.global::<SendReview>().get_password(), "");
    assert_eq!(s.app.global::<SendReview>().get_code(), "");
    assert!(s.door.calls().confirm.is_empty(), "nothing sent");
}

// ── P6-X21 (delta review a2 F1): a sheet left while its send broadcasts ──

/// Fill the Send form (a valid address, 1 RTM of a 10 RTM balance), click
/// Next and land the draft: the sheet is open on a filled form, which stays
/// busy (Next off) behind it.
fn filled_form_sheet(s: &Setup) {
    go_to_send(s);
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000);
        send::sync(&s.app, &mut sg);
    }
    type_in(&s.app, "Address", REGTEST_ADDR);
    type_in(&s.app, "Amount (RTM)", "1");
    click(&s.app, "Next");
    assert!(
        s.send.lock().unwrap().draft_in_flight(),
        "the draft started"
    );
    open_sheet(s);
}

/// Home's Send button, clicked (a real control, not `vm.navigate`): the
/// Send form shows.
fn go_to_send(s: &Setup) {
    let button = ElementHandle::find_by_accessible_label(s.app.as_ref(), "Send")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("Home's Send button");
    input::click(s.app.as_ref(), &button);
    flush();
    let _ = s.tx().send(VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply::off(),
    });
    s.pump();
    assert_eq!(s.route(), 9, "the Send form");
}

fn next_enabled(s: &Setup) -> bool {
    find(&s.app, "Next").accessible_enabled().unwrap_or(false)
}

/// a2 F1: Confirm, lock, unlock again before the broadcast answers. Core
/// still holds the first send (its inputs are recorded spent), so the form
/// the unlock returns to must not offer Next: a second Confirm would pick
/// other coins and pay twice. A note says the payment is still being sent;
/// the result then lands on Home with the "Sent …" toast and the form works
/// again. Red before P6-X21: the lock's sheet cancel cleared the form's
/// in-flight guard, so Next was back on the filled form.
#[test]
fn a_lock_while_the_send_broadcasts_keeps_next_off_until_it_lands() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().unlocked, [DraftId(7)], "the send went out");
    assert!(s.review.lock().unwrap().confirming(), "the broadcast runs");

    // The top strip's lock, then a quick unlock (the result still out).
    s.vm.lock().unwrap().lock_pressed();
    s.pump();
    assert_eq!(s.route(), 0, "the lock screen");
    let _ = s.tx().send(VmResult::Unlock(Ok(())));
    s.pump();
    assert_eq!(s.route(), 9, "back on the Send form");
    assert!(
        !next_enabled(&s),
        "Next stays off while the first payment is still being sent"
    );
    assert!(s.send.lock().unwrap().draft_in_flight());
    assert_eq!(
        s.app.get_toast_message().as_str(),
        vm::SEND_STILL_RUNNING,
        "the unlock says the payment is still being sent"
    );
    assert!(s.door.calls().unlocked.len() == 1, "nothing else was sent");

    // The broadcast answers: Home, the "Sent …" toast (queued behind the
    // note), and the form works again.
    let txid = Txid::of(&[9]);
    land(&s, Ok(txid));
    assert_eq!(s.route(), 5, "the send lands on Home");
    s.vm.lock().unwrap().on_toast_dismissed();
    assert_eq!(
        s.app.get_toast_message().to_string(),
        send::sent_toast_message(txid)
    );
    assert!(
        !s.send.lock().unwrap().draft_in_flight(),
        "the form is free"
    );
}

// ── P6-X47 (P6-X31-d2 tests): a Next draft out when the wallet locks ──

/// Next A is out (filled form, a real click) when the top strip's lock is
/// pressed. A lands behind the lock screen with `late`, the way the event
/// loop would deliver it: the door's callback (the production closure),
/// then its event-loop body (`land_plain_draft` with the send count A's
/// Next read). The lock moved the count on (`show_lock` → `on_lock`), so A
/// is stale. After the unlock, back on the Send form: no sheet, nothing on
/// it, no toast and no "Open Input Consolidation" for A (P6-X31-d2 C2), Next
/// is on, and a new Next drafts.
fn a_next_draft_out_at_a_lock(late: &Result<Draft, CoreError>) {
    let s = setup(status(false, true, Some(190)));
    go_to_send(&s);
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000);
        send::sync(&s.app, &mut sg);
    }
    type_in(&s.app, "Address", REGTEST_ADDR);
    type_in(&s.app, "Amount (RTM)", "1");
    click(&s.app, "Next");
    let asked = {
        let sg = s.send.lock().unwrap();
        assert!(sg.draft_in_flight(), "draft A is out");
        sg.send_epoch()
    };
    assert_eq!(s.door.calls().drafts, 1, "one draft asked for");

    s.vm.lock().unwrap().lock_pressed();
    s.pump();
    assert_eq!(s.route(), 0, "the lock screen");

    let done = s
        .door
        .draft_done
        .lock()
        .unwrap()
        .take()
        .expect("A's callback");
    done(late.clone());
    let tx = s.tx();
    assert!(
        !send::land_plain_draft(&s.app, &s.send, &s.review, Some(&tx), asked, late.clone()),
        "A is stale after the lock: dropped"
    );
    s.pump();
    assert_eq!(s.route(), 0, "still the lock screen");

    let _ = s.tx().send(VmResult::Unlock(Ok(())));
    s.pump();
    assert_eq!(s.route(), 9, "back on the Send form, no sheet");
    assert!(
        !s.review.lock().unwrap().has_draft(),
        "nothing on the sheet"
    );
    assert!(
        !s.app.get_toast_visible(),
        "no message for A: {:?}",
        s.app.get_toast_message()
    );
    assert!(
        !s.send.lock().unwrap().offer_consolidation(),
        "no consolidation offer for A"
    );
    assert!(next_enabled(&s), "Next is on");
    click(&s.app, "Next");
    assert_eq!(s.door.calls().drafts, 2, "a new Next drafts");
    assert!(
        s.send.lock().unwrap().draft_in_flight(),
        "the new draft is out"
    );
}

/// A's draft is ready behind the lock screen: it never opens the sheet.
#[test]
fn a_next_draft_that_lands_behind_the_lock_screen_opens_nothing() {
    a_next_draft_out_at_a_lock(&Ok(draft()));
}

/// A comes back `WalletLocked` (Core dropped it at the lock): no "wallet
/// is locked" toast after the unlock. Red before P6-X47: the closure posted
/// the toast on the command thread, before the count check.
#[test]
fn a_next_draft_refused_behind_the_lock_screen_shows_no_message() {
    a_next_draft_out_at_a_lock(&Err(CoreError::WalletLocked));
}

/// A comes back too large: no toast and no consolidation offer for a
/// request the lock ended. Red before P6-X47 (as above, and
/// `SendTooManyCoins` was posted too).
#[test]
fn a_too_large_next_draft_behind_the_lock_screen_offers_nothing() {
    a_next_draft_out_at_a_lock(&Err(CoreError::TxTooLarge { coins: 3_000 }));
}

// ── P6-X47 (P6-X39-d1 C2, money): the Fiat switch turned off by hand ──

/// "250" typed in Fiat mode at $100 per RTM, then the Fiat switch clicked
/// off: the box (now "Amount (RTM)") holds 2.5, the RTM amount $250 stood
/// for, never "250", and the request Next builds is 2.5 RTM. Red before
/// P6-X47: "250" stayed in the box under "Amount (RTM)", read as 250 RTM.
#[test]
fn fiat_off_by_hand_puts_the_rtm_figure_in_the_box() {
    let s = setup(status(false, true, Some(190)));
    go_to_send(&s);
    let _ = s.tx().send(VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply {
            known: true,
            lookups_on: true,
            price: Some(rl_core::api::FiatPrice {
                price: 100.0,
                currency: "usd".into(),
            }),
        },
    });
    s.pump();
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000);
        send::sync(&s.app, &mut sg);
    }
    flush();
    let form = s.app.global::<rl_gui::SendForm>();
    assert!(form.get_fiat_available(), "a price: Fiat is on offer");
    type_in(&s.app, "Address", REGTEST_ADDR);
    click(&s.app, "Fiat");
    assert!(form.get_fiat_mode(), "Fiat mode");
    type_in(&s.app, "Amount (fiat)", "250");
    assert_eq!(s.send.lock().unwrap().amount(), "250", "$250 typed");

    click(&s.app, "Fiat");
    assert!(!form.get_fiat_mode(), "the switch is off: RTM");
    let in_box = find(&s.app, "Amount (RTM)")
        .accessible_value()
        .map(|v| v.to_string())
        .unwrap_or_default();
    assert_ne!(in_box, "250", "the fiat number is never an RTM amount");
    assert_eq!(in_box, "2.5", "the box holds the RTM amount $250 stood for");
    assert_eq!(form.get_amount_value().as_str(), "2.5");
    assert!(next_enabled(&s), "2.5 of 10 RTM: Next is on");
    click(&s.app, "Next");
    assert_eq!(
        s.door.calls().draft_amounts,
        [rl_core::api::SendAmount::Sats(250_000_000)],
        "Next asks Core for 2.5 RTM"
    );
}

/// P6-X47 review C1 (money): "250" typed as RTM at $100 per RTM, then the
/// Fiat switch clicked on and off. The RTM number is never read as $250 and
/// never comes back as "2.5": Fiat on empties the box, so Fiat off leaves it
/// empty and Next stays off. Red before: the box read "2.5" with Next on.
#[test]
fn an_rtm_amount_is_never_rewritten_by_fiat_on_and_off() {
    let s = setup(status(false, true, Some(190)));
    go_to_send(&s);
    let _ = s.tx().send(VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply {
            known: true,
            lookups_on: true,
            price: Some(rl_core::api::FiatPrice {
                price: 100.0,
                currency: "usd".into(),
            }),
        },
    });
    s.pump();
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000);
        send::sync(&s.app, &mut sg);
    }
    flush();
    let form = s.app.global::<rl_gui::SendForm>();
    type_in(&s.app, "Address", REGTEST_ADDR);
    type_in(&s.app, "Amount (RTM)", "250");
    assert_eq!(s.send.lock().unwrap().amount(), "250", "250 RTM typed");

    click(&s.app, "Fiat");
    assert!(form.get_fiat_mode(), "Fiat mode");
    assert_eq!(
        form.get_amount_value().as_str(),
        "",
        "the RTM number is not read as fiat"
    );
    click(&s.app, "Fiat");
    assert!(!form.get_fiat_mode(), "the switch is off: RTM");
    let in_box = find(&s.app, "Amount (RTM)")
        .accessible_value()
        .map(|v| v.to_string())
        .unwrap_or_default();
    assert_eq!(
        in_box, "",
        "never 2.5: nothing came back as a different number"
    );
    assert_eq!(form.get_amount_value().as_str(), "");
    assert!(!next_enabled(&s), "no amount: Next is off");
}

/// The same hole without a lock (found by P6-X21): the top strip's Home
/// on the sheet while the send broadcasts cancelled the sheet through the
/// same path and freed the form, and the Send form came back with Next on.
/// A failure that closes the sheet frees the form with its own message.
#[test]
fn home_while_the_send_broadcasts_keeps_next_off_until_it_fails() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Confirm and send");
    s.vm.lock().unwrap().home_pressed();
    s.pump();
    assert_eq!(s.route(), 5, "Home");
    go_to_send(&s);
    assert!(!next_enabled(&s), "Next stays off while the send runs");

    let refused = CoreError::BroadcastRejected {
        reason: "bad-txns-inputs-missingorspent".into(),
        fee: false,
    };
    land(&s, Err(refused.clone()));
    assert_eq!(s.route(), 9, "still the form");
    assert!(next_enabled(&s), "the failure frees the form");
    assert_eq!(
        s.app.get_toast_message().to_string(),
        send::confirm_error_message(&refused),
        "the failure's own message"
    );
}

/// P6-X54 (a5 Gemini F1): Confirm, leave the sheet, reveal the recovery
/// words on Settings > Security, then the broadcast succeeds. The jump to
/// Home stays (P5-FX-010), and the words go with the page: the VM copy and
/// the Security global's model are wiped by the route change itself. Red
/// before: the reset to Home skipped the words (only navigate, escape and
/// the lock cleared them), so the hidden page kept all of them.
#[test]
fn a_send_that_lands_on_the_security_page_wipes_the_shown_words() {
    use slint::Model;
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Confirm and send");
    s.vm.lock().unwrap().home_pressed();
    s.pump();
    assert_eq!(s.route(), 5, "Home");
    // The user's path: the rail's Settings row, then its Security row.
    for row in ["Settings", "Security"] {
        let item = ElementHandle::find_by_accessible_label(s.app.as_ref(), row)
            .find(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
            .unwrap_or_else(|| panic!("no list item labelled {row:?}"));
        input::click(s.app.as_ref(), &item);
        flush();
        s.pump();
    }
    assert_eq!(
        s.route(),
        Screen::SettingsSecurity.discriminant(),
        "Settings > Security"
    );
    // The words land (public BIP39 vector words, the export's result arm).
    let words: Vec<String> = ["abandon"; 11]
        .iter()
        .map(|w| (*w).to_owned())
        .chain(std::iter::once("about".to_owned()))
        .collect();
    let _ = s
        .tx()
        .send(VmResult::WordsExport(Ok(zeroize::Zeroizing::new(words))));
    s.pump();
    let sec = || s.app.global::<rl_gui::Security>();
    assert!(sec().get_has_words(), "the words are shown");
    assert_eq!(sec().get_words().row_count(), 12);

    let txid = Txid::of(&[9]);
    land(&s, Ok(txid));
    assert_eq!(s.route(), 5, "the send lands on Home (P5-FX-010)");
    assert_eq!(
        s.app.get_toast_message().to_string(),
        send::sent_toast_message(txid),
        "the \"Sent …\" toast"
    );
    assert!(
        !s.vm.lock().unwrap().security().has_words(),
        "the VM copy is wiped"
    );
    assert!(!sec().get_has_words(), "has-words is false");
    assert_eq!(sec().get_words().row_count(), 0, "the words model is empty");
}

/// P6-X21-R (money): while the send broadcasts, "Build future send" stays
/// off. A rebuild would land as a fresh sheet with Confirm on beside the
/// send Core still holds, and that Confirm pays twice. A refusal the sheet
/// keeps gives Build back. Red without the review fix: Build is enabled
/// with the terms typed.
#[test]
fn build_stays_off_while_the_send_broadcasts() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let drafts = s.door.calls().drafts;
    click(&s.app, "Confirm and send");
    assert!(s.review.lock().unwrap().confirming(), "the broadcast runs");

    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "100");
    assert!(
        s.review.lock().unwrap().future_ready(),
        "the typed terms are valid"
    );
    assert!(
        !find(&s.app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "Build stays off while the payment is being sent"
    );
    assert_eq!(s.door.calls().drafts, drafts, "no second draft");
    assert!(s.review.lock().unwrap().confirming());

    // A refusal the sheet keeps: Build works again.
    land(&s, Err(CoreError::WrongPassword));
    assert_eq!(s.route(), 10, "the sheet stays");
    assert!(
        find(&s.app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false),
        "Build is back after the refusal"
    );
}

// ── P6-X31 (fix-check a2): late future builds, invalid terms, the lock ──────

/// "Make this a Future", 100 blocks, then Build: the rebuild is out (the
/// fake door keeps it). Returns the press's ticket, which the production
/// closure hands back with the result.
fn start_build(s: &Setup) -> u64 {
    let drafts = s.door.calls().drafts;
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "100");
    click(&s.app, "Build future send");
    assert_eq!(s.door.calls().drafts, drafts + 1, "the rebuild went out");
    let r = s.review.lock().unwrap();
    assert!(r.building(), "the sheet waits for the rebuild");
    r.build_ticket()
}

/// Deliver a rebuild's result the way the event loop would (the body of the
/// Build closure's hop), then pump. Returns whether it was applied.
fn land_build(s: &Setup, ticket: u64, res: Result<Draft, CoreError>) -> bool {
    let tx = s.tx();
    let applied = send::land_future_build(&s.app, &s.review, Some(&tx), ticket, res);
    s.pump();
    flush();
    applied
}

/// Fix-check a2 Fable F1: a rebuild still out when the sheet is left by
/// Cancel or Escape lands stale. It opens nothing (no sheet with a Confirm
/// for a draft the user cancelled), and a failure shows no line. Red before
/// P6-X31: the closure posted `SendSheetOpen { future: true }` and applied
/// the draft whatever the sheet had done, so route 11 came back with
/// Confirm on.
#[test]
fn a_future_build_that_lands_after_cancel_or_escape_opens_nothing() {
    for leave in ["Cancel", "Escape"] {
        let s = setup(status(false, true, Some(190)));
        filled_form_sheet(&s);
        let ticket = start_build(&s);
        if leave == "Cancel" {
            click(&s.app, "Cancel");
        } else {
            input::press_key(s.app.as_ref(), Key::Escape);
            flush();
        }
        s.pump();
        assert_eq!(s.route(), 9, "{leave}: back on the Send form");

        assert!(
            !land_build(&s, ticket, Ok(draft())),
            "{leave}: the late rebuild is dropped"
        );
        assert_eq!(s.route(), 9, "{leave}: no sheet reopens");
        assert!(
            !s.review.lock().unwrap().has_draft(),
            "{leave}: no draft waits"
        );
        assert!(next_enabled(&s), "{leave}: the form is free");

        assert!(!land_build(
            &s,
            ticket,
            Err(CoreError::Other("late".into()))
        ));
        assert_eq!(s.route(), 9, "{leave}: a late failure opens nothing");
        assert!(
            s.review.lock().unwrap().future_error().is_empty(),
            "{leave}: and shows no line"
        );
    }
}

/// Fix-check a2 Fable F1, the money case: a rebuild left by Cancel lands
/// while the next sheet's Confirm is out. The send stays busy (Confirm off,
/// the sheet up) until its own result lands. Red before P6-X31: the stale
/// draft replaced the sheet's draft and cleared `confirming`, so Confirm
/// was back on beside the send Core still held.
#[test]
fn a_future_build_that_lands_during_a_later_confirm_keeps_it_busy() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let ticket = start_build(&s);
    click(&s.app, "Cancel");
    s.pump();
    assert_eq!(s.route(), 9, "back on the Send form");

    click(&s.app, "Next");
    open_sheet(&s);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().unlocked, [DraftId(7)], "the send went out");

    assert!(
        !land_build(&s, ticket, Ok(draft())),
        "the stale rebuild is dropped"
    );
    assert_eq!(s.route(), 10, "the sending sheet stays");
    assert!(
        s.review.lock().unwrap().confirming(),
        "the send is still busy"
    );
    assert!(
        s.app.global::<SendReview>().get_confirming(),
        "Confirm still shows Sending…"
    );

    let txid = Txid::of(&[4]);
    land(&s, Ok(txid));
    assert_eq!(s.route(), 5, "the send lands on Home");
    assert_eq!(s.door.calls().unlocked.len(), 1, "one payment");
}

/// The belt for the pump: a rebuild that landed on its sheet, then the top
/// strip's Home before the pump ran (a sheet click cannot get in between
/// here: the testing backend runs the app's pump timer before it delivers
/// the click). The queued `SendSheetOpen { future: true }` finds no future
/// draft and opens nothing. Red without the check in the pump: route 11
/// opened over Home on an empty sheet.
#[test]
fn a_cancel_between_a_landed_build_and_the_pump_opens_nothing() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let ticket = start_build(&s);
    let tx = s.tx();
    assert!(
        send::land_future_build(&s.app, &s.review, Some(&tx), ticket, Ok(draft())),
        "the rebuild lands on the sheet that asked"
    );
    s.vm.lock().unwrap().home_pressed();
    s.pump();
    flush();
    assert_eq!(s.route(), 5, "the queued open finds the sheet gone");
    assert_eq!(s.vm.lock().unwrap().route(), Screen::Home);
    assert!(!s.review.lock().unwrap().has_draft(), "no draft waits");
    assert!(
        !s.send.lock().unwrap().draft_in_flight(),
        "the form is free"
    );
}

/// P6-X31-R (C4): the pump's second half. `SendSheetOpen { future: true }`
/// reaches the pump while a sheet route is on top, but the sheet holds no
/// future draft (the rebuilt draft is gone again by then). The future route
/// stays closed: route 11 would show a plain draft as a future send with no
/// lock line. The state is made directly on the result channel; no click
/// can get between a landed build and the pump on the testing backend. Red
/// without `review_holds_future_draft()` in the pump (the `sheet_on_top`
/// half alone passes it): route 11 opened.
#[test]
fn a_future_open_over_a_plain_draft_opens_nothing() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    assert!(!s.review.lock().unwrap().is_future(), "a plain draft");
    let depth = s.vm.lock().unwrap().route_depth();
    let _ = s.tx().send(VmResult::SendSheetOpen { future: true });
    s.pump();
    flush();
    assert_eq!(s.route(), 10, "the plain sheet stays");
    assert_eq!(s.vm.lock().unwrap().route(), Screen::SendReview);
    assert_eq!(s.vm.lock().unwrap().route_depth(), depth);
}

/// P6-X31-R (C3): "0" in the blocks box, the switch off, the switch on
/// again. The line that says why Confirm and Build are off is back. Red
/// without the fix: closing cleared the line and reopening did not judge
/// the text again, so both buttons were off with no reason shown.
#[test]
fn reopening_the_future_switch_shows_the_error_line_again() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let line = "Blocks: Must be more than zero";
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "0");
    assert!(shown(&s.app, line), "the line shows");
    click(&s.app, "Make this a Future");
    assert!(!shown(&s.app, line), "switched off: no line");
    click(&s.app, "Make this a Future");
    assert!(shown(&s.app, line), "switched on again: the line is back");
    assert_eq!(
        find(&s.app, "Confirm and send").accessible_enabled(),
        Some(false),
        "Confirm is off"
    );
    assert_eq!(
        find(&s.app, "Build future send").accessible_enabled(),
        Some(false),
        "Build is off"
    );
}

/// P6-X31-R (C1, belt): a confirm result for a draft the sheet does not
/// hold never touches the sheet. The sheet keeps its draft and its busy
/// state, shows no error line, and the refusal becomes a toast. Red without
/// the check in `land_confirm`: "Wrong password" showed on this sheet and
/// Confirm came back on, so the retyped password would sign this draft.
#[test]
fn a_confirm_result_for_another_draft_never_touches_the_sheet() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Confirm and send");
    assert!(s.review.lock().unwrap().confirming(), "the broadcast runs");
    let tx = s.tx();
    send::land_confirm(
        &s.app,
        &s.review,
        &s.send,
        &s.door_dyn,
        Some(&tx),
        DraftId(99),
        Err(CoreError::WrongPassword),
    );
    s.pump();
    flush();
    assert_eq!(s.route(), 10, "the sheet stays");
    {
        let r = s.review.lock().unwrap();
        assert_eq!(r.draft_id(), Some(DraftId(7)), "its own draft");
        assert!(r.confirming(), "its own send is still busy");
        assert_eq!(r.confirm_error(), "", "no line for another draft");
    }
    assert_eq!(
        s.app.get_toast_message().to_string(),
        send::confirm_error_message(&CoreError::WrongPassword),
        "the other send's refusal is a toast"
    );
}

/// P6-X31-d1 (C4): the belt's success path. A "sent" result for a draft
/// the sheet does not hold is a toast only: the sheet on screen keeps its
/// route, its draft and its running Confirm, and the form's guard stays
/// with that sheet's own send. Red without the fix: the result posted
/// `SendConfirmed`, so the router went to Home under the busy sheet, and
/// the form's guard ended while the sheet's send was still out.
#[test]
fn a_sent_result_for_another_draft_is_a_toast_and_the_sheet_stays() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Confirm and send");
    assert!(s.review.lock().unwrap().confirming(), "the broadcast runs");
    let depth = s.vm.lock().unwrap().route_depth();
    let tx = s.tx();
    let txid = Txid::of(&[9]);
    send::land_confirm(
        &s.app,
        &s.review,
        &s.send,
        &s.door_dyn,
        Some(&tx),
        DraftId(99),
        Ok(txid),
    );
    s.pump();
    flush();
    assert_eq!(s.route(), 10, "the sheet stays");
    assert_eq!(s.vm.lock().unwrap().route_depth(), depth, "the stack stays");
    {
        let r = s.review.lock().unwrap();
        assert_eq!(r.draft_id(), Some(DraftId(7)), "its own draft");
        assert!(r.confirming(), "its own send is still busy");
    }
    assert!(
        s.send.lock().unwrap().draft_in_flight(),
        "the form's guard stays with the sheet's own send"
    );
    assert_eq!(
        s.app.get_toast_message().to_string(),
        send::sent_toast_message(txid),
        "the other send's success is a toast"
    );
}

/// P6-X31 (found while testing fix-check a2): a rebuilt future sheet
/// replaces the plain sheet on the router, so one Cancel or Escape goes
/// back to the form. Red before P6-X31: the future route was stacked on
/// the plain one, and the first press showed route 10, an empty plain
/// sheet whose draft the press had just cancelled.
#[test]
fn a_rebuilt_future_sheet_leaves_in_one_step() {
    for leave in ["Cancel", "Escape"] {
        let s = setup(status(false, true, Some(190)));
        filled_form_sheet(&s);
        let ticket = start_build(&s);
        assert!(
            land_build(&s, ticket, Ok(draft())),
            "{leave}: the rebuild lands"
        );
        assert_eq!(s.route(), 11, "{leave}: the future sheet");
        if leave == "Cancel" {
            click(&s.app, "Cancel");
        } else {
            input::press_key(s.app.as_ref(), Key::Escape);
            flush();
        }
        s.pump();
        assert_eq!(s.route(), 9, "{leave}: back on the Send form");
        assert!(next_enabled(&s), "{leave}: the form is free");
        assert_eq!(s.vm.lock().unwrap().route_depth(), 2, "{leave}: Home, Send");
    }
}

/// Fix-check a2 GPT F2, the first sequence, through the future sheet: its
/// Confirm is out, Escape leaves it. The form stays frozen until the send
/// lands (no second Confirm on other coins). Red before P6-X31: Escape
/// showed the empty plain sheet under the future one; its Cancel (a second
/// sheet cleanup, `confirming` already cleared by the first) ended the
/// form's guard and Next came back on while Core still sent.
#[test]
fn escape_from_a_sending_future_sheet_keeps_the_form_frozen() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let ticket = start_build(&s);
    assert!(land_build(&s, ticket, Ok(draft())), "the rebuild lands");
    assert_eq!(s.route(), 11, "the future sheet");
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().unlocked.len(), 1, "the send went out");

    input::press_key(s.app.as_ref(), Key::Escape);
    flush();
    s.pump();
    assert_eq!(s.route(), 9, "Escape goes back to the form");
    assert!(!next_enabled(&s), "the form stays frozen while Core sends");
    assert!(s.send.lock().unwrap().draft_in_flight());
    let drafts = s.door.calls().drafts;
    input::click_disabled(s.app.as_ref(), &find(&s.app, "Next"));
    flush();
    assert_eq!(s.door.calls().drafts, drafts, "no new draft");

    land(&s, Ok(Txid::of(&[6])));
    s.pump();
    assert_eq!(s.door.calls().unlocked.len(), 1, "one payment");
    assert!(
        !s.send.lock().unwrap().draft_in_flight(),
        "the landed send frees the form"
    );
}

/// Fix-check a2 GPT F5: once the send succeeded, Build is off on the sheet
/// still showing (the route move waits for the pump), and Enter in the
/// terms starts no rebuild. Red before P6-X31: the button followed
/// `future_ready` alone and looked enabled (the VM refused the press).
#[test]
fn build_is_off_once_the_send_landed_before_the_pump() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let drafts = s.door.calls().drafts;
    click(&s.app, "Confirm and send");
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "100");

    let tx = s.tx();
    send::land_confirm(
        &s.app,
        &s.review,
        &s.send,
        &s.door_dyn,
        Some(&tx),
        DraftId(7),
        Ok(Txid::of(&[5])),
    );
    flush();
    assert_eq!(s.route(), 10, "the sheet still shows");
    let build = find(&s.app, "Build future send");
    assert_eq!(
        build.accessible_enabled(),
        Some(false),
        "Build is off once the payment is sent"
    );
    input::click_disabled(s.app.as_ref(), &build);
    // Enter in the blocks box (the expander's shortcut; the focus is
    // still there).
    input::press_key(s.app.as_ref(), Key::Return);
    flush();
    assert_eq!(
        s.door.calls().drafts,
        drafts,
        "no rebuild of a sent payment"
    );
    s.pump();
    assert_eq!(s.route(), 5, "Home");
}

/// Fix-check a2 GPT F1: open terms that hold no valid value keep Confirm
/// off with a line saying why; neither the button nor Enter sends. Cleared,
/// the held draft confirms again. Red before P6-X31: "0" showed its line
/// but Confirm stayed on, and days past the limit showed nothing, so the
/// click sent a plain payment.
#[test]
fn invalid_future_terms_keep_confirm_off_until_cleared() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let drafts = s.door.calls().drafts;
    click(&s.app, "Make this a Future");
    assert!(
        find(&s.app, "Confirm and send")
            .accessible_enabled()
            .unwrap_or(false),
        "open and empty: the held draft confirms"
    );
    for (field, text, line) in [
        (
            "Unlock after (blocks)",
            "0",
            "Blocks: Must be more than zero",
        ),
        ("Days", "30000", "Duration is too large"),
    ] {
        type_in(&s.app, field, text);
        assert!(shown(&s.app, line), "{text:?}: the line says {line:?}");
        let confirm = find(&s.app, "Confirm and send");
        assert_eq!(
            confirm.accessible_enabled(),
            Some(false),
            "{text:?}: Confirm is off"
        );
        input::click_disabled(s.app.as_ref(), &confirm);
        input::press_key(s.app.as_ref(), Key::Return);
        flush();
        assert_eq!(
            find(&s.app, "Build future send").accessible_enabled(),
            Some(false),
            "{text:?}: Build is off"
        );
        assert!(
            s.door.calls().unlocked.is_empty(),
            "{text:?}: nothing was sent"
        );
        assert_eq!(s.door.calls().drafts, drafts, "{text:?}: no rebuild");
        type_in(&s.app, field, "");
    }
    click(&s.app, "Confirm and send");
    assert_eq!(
        s.door.calls().unlocked,
        [DraftId(7)],
        "cleared: the held plain draft confirms"
    );
}

/// Fix-check a2 Fable F2: Confirm with a mistyped password, then the lock.
/// The refusal lands behind the lock screen: no red "Wrong password" over
/// it (it read as a failed unlock); the toast shows after the unlock, and
/// the form is free. Red before P6-X31: the toast showed on the lock screen.
#[test]
fn a_wrong_password_that_lands_behind_the_lock_screen_waits_for_the_unlock() {
    let s = setup(status(false, true, None));
    filled_form_sheet(&s);
    type_in(&s.app, "Password", PW);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().confirm, [(DraftId(7), true)]);
    s.vm.lock().unwrap().lock_pressed();
    s.pump();
    assert_eq!(s.route(), 0, "the lock screen");

    land(&s, Err(CoreError::WrongPassword));
    assert_eq!(s.route(), 0, "still the lock screen");
    let refusal = send::confirm_error_message(&CoreError::WrongPassword);
    assert!(
        !(s.app.get_toast_visible() && s.app.get_toast_message().as_str() == refusal),
        "no {refusal:?} toast over the lock screen"
    );

    let _ = s.tx().send(VmResult::Unlock(Ok(())));
    s.pump();
    assert_eq!(s.route(), 9, "back on the Send form");
    assert!(s.app.get_toast_visible(), "a toast shows after the unlock");
    assert_eq!(
        s.app.get_toast_message().as_str(),
        refusal,
        "the refusal waited for the unlock"
    );
    assert!(next_enabled(&s), "the form is free");
}

/// P6-W36: on the open sheet, "Make this a Future", 100 blocks, "Build
/// future send" (real controls): the rebuild is in flight at the door.
/// P6-X31: also the press's ticket (what the production hop carries).
fn start_future_rebuild(s: &Setup) -> (DraftDone, u64) {
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "100");
    click(&s.app, "Build future send");
    assert!(s.review.lock().unwrap().building(), "the rebuild runs");
    let ticket = s.review.lock().unwrap().build_ticket();
    let done = s
        .door
        .draft_done
        .lock()
        .unwrap()
        .take()
        .expect("the door got the rebuild");
    (done, ticket)
}

/// P6-W36: the rebuild's draft lands the way production delivers it: the
/// door's callback runs, then the body of its event-loop hop (which the
/// testing backend never runs). Since P6-X31 that body is
/// `send::land_future_build`: it applies a result the sheet still waits for
/// (the press's ticket) and only then posts `SendSheetOpen { future: true }`.
fn land_rebuild(s: &Setup, (done, ticket): (DraftDone, u64)) {
    let mut built = draft();
    built.id = DraftId(8);
    built.special_fee_sats = Some(100_000_000);
    done(Ok(built.clone()));
    let tx = s.tx();
    let _ = send::land_future_build(&s.app, &s.review, Some(&tx), ticket, Ok(built));
    s.pump();
    flush();
}

/// P6-W36 (X21-R R-N2, money UX): Escape while the future rebuild is in
/// flight. The late result opens nothing: route 11 does not come up over the
/// Send form, and the review holds no draft (Core built it as a Future, but
/// Escape dropped its terms, so it would show with no lock line and a
/// Confirm). Red before the card: route 11 over the form, with the draft.
#[test]
fn a_future_rebuild_that_lands_after_escape_opens_nothing() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let done = start_future_rebuild(&s);
    input::press_key(s.app.as_ref(), Key::Escape);
    flush();
    s.pump();
    assert_eq!(s.route(), 9, "Escape: back on the Send form");

    land_rebuild(&s, done);
    assert_eq!(s.route(), 9, "the late rebuild opens no sheet");
    assert!(
        !s.review.lock().unwrap().has_draft(),
        "the review holds no draft"
    );
}

/// P6-W36 (X21-R R-N2): the same with the top strip's Home: the late
/// rebuild leaves Home in place and the review empty. Red before the card:
/// route 11 over Home.
#[test]
fn a_future_rebuild_that_lands_after_home_opens_nothing() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    let done = start_future_rebuild(&s);
    let home = ElementHandle::find_by_accessible_label(s.app.as_ref(), "Home")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .expect("the strip's Home button");
    input::click(s.app.as_ref(), &home);
    flush();
    s.pump();
    assert_eq!(s.route(), 5, "Home");

    land_rebuild(&s, done);
    assert_eq!(s.route(), 5, "the late rebuild opens no sheet");
    assert!(
        !s.review.lock().unwrap().has_draft(),
        "the review holds no draft"
    );
}

/// P6-X54 (a5 Fable F2, T6b): a plain Next draft that lands after the user
/// left the Send form opens no sheet over the new screen: by the strip's
/// Home, by Escape, and with the draft landed (its open queued) just before
/// Home. The draft drops like a stale one: Home stays, the review is empty,
/// and Next works when the user comes back. Red before: route 10 over Home.
#[test]
fn a_plain_draft_that_lands_after_the_form_is_left_opens_nothing() {
    for exit in ["Home", "Escape", "landed, then Home"] {
        let s = setup(status(false, true, Some(190)));
        go_to_send(&s);
        {
            let mut sg = s.send.lock().unwrap();
            sg.set_spendable(1_000_000_000);
            send::sync(&s.app, &mut sg);
        }
        type_in(&s.app, "Address", REGTEST_ADDR);
        type_in(&s.app, "Amount (RTM)", "1");
        click(&s.app, "Next");
        assert!(
            s.send.lock().unwrap().draft_in_flight(),
            "{exit}: the draft started"
        );
        let done = s
            .door
            .draft_done
            .lock()
            .unwrap()
            .take()
            .expect("the door got the draft");
        let epoch = s.send.lock().unwrap().send_epoch();
        // The draft lands the way production delivers it: the door's
        // callback, then the body of its event-loop hop.
        let land = |s: &Setup| {
            done(Ok(draft()));
            let tx = s.tx();
            let _ =
                send::land_plain_draft(&s.app, &s.send, &s.review, Some(&tx), epoch, Ok(draft()));
        };
        let home = || {
            let button = ElementHandle::find_by_accessible_label(s.app.as_ref(), "Home")
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .expect("the strip's Home button");
            input::click(s.app.as_ref(), &button);
            flush();
        };
        if exit == "landed, then Home" {
            land(&s);
            home();
        } else {
            if exit == "Home" {
                home();
            } else {
                input::press_key(s.app.as_ref(), Key::Escape);
                flush();
            }
            s.pump();
            assert_eq!(s.route(), 5, "{exit}: Home");
            land(&s);
        }
        s.pump();
        flush();
        assert_eq!(s.route(), 5, "{exit}: the late draft opens no sheet");
        assert_eq!(s.vm.lock().unwrap().route_depth(), 1, "{exit}: [Home]");
        assert!(
            !s.review.lock().unwrap().has_draft(),
            "{exit}: the review holds no draft"
        );
        go_to_send(&s);
        assert!(next_enabled(&s), "{exit}: Next works again");
    }
}

/// P6-X21-R (X21-N2): the onboarding services save lands after a lock. The
/// lock screen stays (Home must not replace it over a locked wallet); the
/// unlock returns to the services screen, whose button then goes Home. Red
/// without the review fix: the late result resets the stack to Home.
#[test]
fn a_services_save_that_lands_after_a_lock_keeps_the_lock_screen() {
    let s = setup(status(false, true, Some(190)));
    {
        let mut v = s.vm.lock().unwrap();
        // Onboarding's end: the services screen over an unlocked wallet,
        // its save on the way.
        v.finish_restore();
        let sv = v.onboarding_services_mut();
        let _ = sv.begin_load();
        sv.apply_load(Ok(Settings {
            fee_rate_sats_per_vb: None,
            paranoid: false,
            services: ServicesSettings {
                fiat_price: true,
                fiat_currency: "usd".to_owned(),
                update_check: true,
                ipfs_previews: IpfsPreviews::Ask,
                ipfs_gateway: "https://ipfs.io".to_owned(),
            },
        }));
        sv.set_fiat_price(false);
        sv.begin_save().expect("the save is armed");
        v.lock_pressed();
    }
    s.pump();
    assert_eq!(s.route(), 0, "the lock screen");
    let depth = s.vm.lock().unwrap().route_depth();

    let _ = s.tx().send(VmResult::SettingsSave(Ok(())));
    s.pump();
    flush();
    assert_eq!(s.route(), 0, "a late save keeps the lock screen");
    assert_eq!(s.vm.lock().unwrap().route_depth(), depth);

    let _ = s.tx().send(VmResult::Unlock(Ok(())));
    s.pump();
    flush();
    assert_eq!(s.route(), 4, "the unlock returns to the services screen");
    click(&s.app, "Continue");
    s.pump();
    assert_eq!(s.route(), 5, "its button goes Home");
}

/// Hover the lock button until its tooltip shows (the 300 ms delay on the
/// mock clock), then let the changed handlers reach the VM.
fn hover_lock(s: &Setup) -> ElementHandle {
    let lock = find(&s.app, "Lock wallet");
    let p = lock.absolute_position();
    let z = lock.size();
    s.app.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(p.x + z.width / 2.0, p.y + z.height / 2.0),
    });
    mock_elapsed_time(Duration::from_millis(10));
    mock_elapsed_time(Duration::from_millis(300));
    for _ in 0..3 {
        flush();
    }
    s.pump();
    lock
}

/// The tooltip line for `st` at 140 s idle of a 15-minute limit, the
/// window read 80 s before. Nothing is written before the tooltip shows;
/// hovering is not activity (the idle time keeps counting from before it).
fn tooltip_line(st: LockStatus) -> (Setup, Instant, SystemTime) {
    let s = setup(st);
    let (t0, w0) = before(clocks(), 60);
    s.vm.lock().unwrap().set_last_activity_at(t0, w0);
    s.tick(Instant::now(), SystemTime::now());
    s.tick(Instant::now(), SystemTime::now());
    assert_eq!(
        s.vm.lock().unwrap().spend_text_writes(),
        0,
        "hidden: nothing written"
    );
    assert_eq!(s.app.global::<TopStrip>().get_lock_detail(), "");
    hover_lock(&s);
    // The hover was not activity: a minute idle, not zero ("15:00").
    s.tick(Instant::now(), SystemTime::now());
    let idle = s.app.global::<TopStrip>().get_lock_detail().to_string();
    assert!(
        idle.starts_with("Locks in 14:00") || idle.starts_with("Locks in 13:5"),
        "the idle clock kept running through the hover: {idle:?}"
    );
    // Pin both clocks: the last activity 60 s before `base`, the tick 80 s
    // after it (140 s idle); Core's window was read just before `base`.
    let base = clocks();
    let (t0, w0) = before(base, 60);
    s.vm.lock().unwrap().set_last_activity_at(t0, w0);
    let d = Duration::from_secs(80);
    let (now, wall) = (base.0 + d, base.1 + d);
    s.tick(now, wall);
    (s, now, wall)
}

/// The top strip's four texts (spec §5 V19), on the mock clock and the
/// app VM's clock seam.
#[test]
fn top_strip_texts_in_the_four_states() {
    let cases = [
        (
            status(false, true, Some(270)),
            "Locks in 12:40 · Sending open for 3:10",
        ),
        (
            status(true, true, None),
            "Locks in 12:40 · Sending needs your code",
        ),
        (
            status(false, true, None),
            "Locks in 12:40 · Sending needs your password",
        ),
        (status(true, false, None), "Locks in 12:40"),
    ];
    for (st, want) in cases {
        let (s, _, _) = tooltip_line(st);
        assert_eq!(s.app.global::<TopStrip>().get_lock_detail(), want);
    }
}

/// The line is written once a second (only when the text changes) and only
/// while the tooltip shows.
#[test]
fn the_tooltip_line_is_written_once_a_second_only_while_it_shows() {
    let (s, now, wall) = tooltip_line(status(false, true, Some(270)));
    let writes = s.vm.lock().unwrap().spend_text_writes();
    assert!(writes >= 1);
    let ms = Duration::from_millis(200);
    s.tick(now + ms, wall + ms);
    assert_eq!(
        s.vm.lock().unwrap().spend_text_writes(),
        writes,
        "same second: no write"
    );
    let sec = Duration::from_secs(1);
    s.tick(now + sec, wall + sec);
    assert_eq!(
        s.app.global::<TopStrip>().get_lock_detail(),
        "Locks in 12:39 · Sending open for 3:09"
    );
    assert_eq!(
        s.vm.lock().unwrap().spend_text_writes(),
        writes + 1,
        "one write a second"
    );
    // The pointer leaves: the tooltip hides and the writes stop.
    s.app.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(300.0, 400.0),
    });
    mock_elapsed_time(Duration::from_millis(10));
    for _ in 0..3 {
        flush();
    }
    let two = Duration::from_secs(2);
    s.tick(now + two, wall + two);
    assert_eq!(
        s.vm.lock().unwrap().spend_text_writes(),
        writes + 1,
        "hidden: no write"
    );
}

/// A wallet without 2FA with the switch on (V17a's rules): the window shut,
/// the password box and the legacy confirm (Core opens the window with the
/// password); inside the window the next sheet shows the row; a window that
/// shut under the sheet brings the password box back with the draft kept.
#[test]
fn a_wallet_without_2fa_follows_the_v17a_rules() {
    let s = setup(status(false, true, None));
    open_sheet(&s);
    assert!(id_shown(&s.app, PASSWORD_BOX), "the password box");
    type_in(&s.app, "Password", PW);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().confirm, [(DraftId(7), true)]);
    // Core sent it and opened the window.
    s.door.set_status(status(false, true, Some(300)));
    land(&s, Ok(Txid::of(&[7])));
    assert_eq!(s.route(), 5, "sent: Home");
    // The next send, inside the window: the row, no password.
    open_sheet(&s);
    assert!(
        shown(&s.app, "Unlocked 5:00"),
        "the row with the window time"
    );
    // P6-X54 (T8a): the first send's "Sent …" toast floats over the sheet's
    // footer, and a click on it now closes it (the click goes no further):
    // close it (and any toast queued behind it) the way a user would.
    assert!(s.app.get_toast_visible(), "the \"Sent …\" toast");
    for _ in 0..5 {
        if !s.app.get_toast_visible() {
            break;
        }
        let msg = s.app.get_toast_message().to_string();
        click(&s.app, &msg);
    }
    assert!(!s.app.get_toast_visible(), "the clicks closed the toasts");
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().unlocked, [DraftId(7)]);
    // The window shut first: the password box comes back, the draft stays.
    s.door.set_status(status(false, true, None));
    land(&s, Err(CoreError::SpendingWindowClosed));
    assert_eq!(
        mode(&s.app),
        ("row/code/password", false, false, true),
        "the password box"
    );
    assert_eq!(s.review.lock().unwrap().draft_id(), Some(DraftId(7)));
    type_in(&s.app, "Password", PW);
    click(&s.app, "Confirm and send");
    assert_eq!(s.door.calls().confirm.len(), 2, "the legacy confirm again");
}

/// Everything fits at 1024x700 and 480x360 in each mode: the row (or the
/// box), Cancel and Confirm lie inside the window.
#[test]
fn every_mode_fits_at_1024x700_and_480x360() {
    let modes = [
        (status(false, true, Some(190)), "Lock now"),
        (status(true, true, None), "Code"),
        (status(false, true, None), "Password"),
    ];
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        for (st, label) in modes {
            let s = setup_sized(st, w, h);
            open_sheet(&s);
            for _ in 0..3 {
                flush();
            }
            for l in [label, "Cancel", "Confirm and send"] {
                let el = ElementHandle::find_by_accessible_label(&*s.app, l)
                    .find(|e| e.size().width > 0.0)
                    .unwrap_or_else(|| panic!("{l:?} at {w}x{h}"));
                let p = el.absolute_position();
                let z = el.size();
                assert!(
                    p.x >= 0.0
                        && p.y >= 0.0
                        && p.x + z.width <= w + 0.5
                        && p.y + z.height <= h + 0.5,
                    "{l:?} at {w}x{h} lies inside the window: {p:?} {z:?}"
                );
            }
        }
    }
}

// ── P6-X76a: sending a future (the owner's rc.1 notes, 11-27) ───────────────

/// The Send form's line while it sends a future (P6-X76a).
const FUTURE_FORM_NOTE: &str = "This send is a Future. After Next, you choose when it unlocks.";
/// The terms' one plain line (P6-X76a; Core's `validateFutureCoin`: either
/// trigger unlocks).
const FUTURE_RULE_LINE: &str =
    "Set blocks, a time, or both. With both, it unlocks at whichever comes first.";

/// The rail's Futures, clicked (a real control): the Futures page shows.
fn open_futures(s: &Setup) {
    let row = ElementHandle::find_by_accessible_label(s.app.as_ref(), "Futures")
        .find(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
        .expect("the rail's Futures row");
    input::click(s.app.as_ref(), &row);
    flush();
    s.pump();
    assert_eq!(s.route(), 8, "the Futures page");
}

/// The Futures page's one "Send a future", clicked: the Send form shows
/// (the price answer the form's entry asks for is delivered, as in
/// [`go_to_send`]).
fn send_a_future(s: &Setup) {
    open_futures(s);
    let buttons: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(s.app.as_ref(), "Send a future").collect();
    assert_eq!(
        buttons.len(),
        1,
        "one \"Send a future\" on the Futures page (not one per section)"
    );
    assert_eq!(buttons[0].accessible_role(), Some(AccessibleRole::Button));
    input::click(s.app.as_ref(), &buttons[0]);
    flush();
    let _ = s.tx().send(VmResult::FiatPrice {
        epoch: 0,
        reply: rl_gui::vm::price::PriceReply::off(),
    });
    s.pump();
    assert_eq!(s.route(), 9, "the Send form");
}

/// Fill the form shown (a valid address, 1 RTM of 10 RTM), click Next and
/// land the plain draft: the review sheet opens.
fn fill_and_next(s: &Setup) {
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000);
        send::sync(&s.app, &mut sg);
    }
    type_in(&s.app, "Address", REGTEST_ADDR);
    type_in(&s.app, "Amount (RTM)", "1");
    click(&s.app, "Next");
    assert!(
        s.send.lock().unwrap().draft_in_flight(),
        "the draft started"
    );
    open_sheet(s);
}

/// The future terms the last `draft_send` carried: (blocks, seconds).
fn last_terms(s: &Setup) -> Option<(Option<i32>, Option<i32>)> {
    s.door
        .calls()
        .draft_futures
        .last()
        .copied()
        .flatten()
        .map(|p| (p.maturity, p.lock_time))
}

/// Build future send is on.
fn build_on(s: &Setup) -> bool {
    find(&s.app, "Build future send")
        .accessible_enabled()
        .unwrap_or(false)
}

/// P6-X76a item 1: the Futures page has ONE "Send a future" (a button near
/// the top, none under Incoming or Outgoing). It opens Send as a future:
/// the title and a line say so, Send all and Fee included are off (Core
/// builds no future with the fee taken out of the amount), and the review
/// sheet arrives with "Make this a Future" already on, its terms open and
/// Confirm waiting for them. Cancel keeps the form a future send; Send from
/// Home is a plain send again. Red before P6-X76a: two links (one per empty
/// section), and Send opened as the plain form.
#[test]
fn send_a_future_opens_send_as_a_future_with_the_switch_on() {
    let s = setup(status(false, true, Some(190)));
    send_a_future(&s);
    assert!(shown(&s.app, "Send a future"), "the form's title says so");
    assert!(shown(&s.app, FUTURE_FORM_NOTE), "the form's line says so");
    for switch in ["Send all", "Fee included"] {
        assert_eq!(
            find(&s.app, switch).accessible_enabled(),
            Some(false),
            "{switch} is off for a future"
        );
    }
    fill_and_next(&s);
    let on = find(&s.app, "Make this a Future");
    assert_eq!(on.accessible_checked(), Some(true), "the switch is on");
    assert!(shown(&s.app, "Unlock after (blocks)"), "the terms are open");
    assert!(shown(&s.app, FUTURE_RULE_LINE), "the rule's line shows");
    assert_eq!(
        find(&s.app, "Confirm and send").accessible_enabled(),
        Some(false),
        "no plain send from Send a future while the switch is on"
    );
    type_in(&s.app, "Unlock after (blocks)", "5");
    click(&s.app, "Build future send");
    assert_eq!(
        last_terms(&s),
        Some((Some(5), None)),
        "the rebuild asks for the future"
    );

    // Cancel: back on the form, still a future send.
    click(&s.app, "Cancel");
    s.pump();
    assert_eq!(s.route(), 9, "back on the form");
    assert!(shown(&s.app, FUTURE_FORM_NOTE), "still a future send");

    // Back to Home, then Home's Send: a plain send again.
    for _ in 0..3 {
        if s.route() == 5 {
            break;
        }
        input::press_key(s.app.as_ref(), Key::Escape);
        flush();
        s.pump();
    }
    assert_eq!(s.route(), 5, "Home");
    go_to_send(&s);
    assert!(!shown(&s.app, FUTURE_FORM_NOTE), "a plain send");
    assert_eq!(
        find(&s.app, "Send all").accessible_enabled(),
        Some(true),
        "Send all is back"
    );
    click(&s.app, "Next");
    open_sheet(&s);
    assert_eq!(
        find(&s.app, "Make this a Future").accessible_checked(),
        Some(false),
        "the plain sheet's switch is off"
    );
}

/// P6-X76a item 4: blocks only, a time only and both each build their own
/// future through the sheet's real boxes; with both the line says either
/// one unlocks it (Core 458a069 `validateFutureCoin`: `isBlockMature ||
/// isTimeMature`). Red before P6-X76a: the rule's line was not on the
/// sheet, and the both-triggers line did not say "whichever comes first".
#[test]
fn blocks_only_time_only_and_both_build_their_own_future() {
    type Terms = Option<(Option<i32>, Option<i32>)>;
    let cases: [(&str, &str, Terms); 3] = [
        ("5", "", Some((Some(5), None))),
        ("", "1", Some((None, Some(3_600)))),
        ("5", "1", Some((Some(5), Some(3_600)))),
    ];
    for (blocks, hours, want) in cases {
        let s = setup(status(false, true, Some(190)));
        filled_form_sheet(&s);
        click(&s.app, "Make this a Future");
        assert!(shown(&s.app, FUTURE_RULE_LINE), "the rule's line shows");
        if !blocks.is_empty() {
            type_in(&s.app, "Unlock after (blocks)", blocks);
        }
        if !hours.is_empty() {
            type_in(&s.app, "Hours", hours);
        }
        let line = s.app.global::<SendReview>().get_lock_line().to_string();
        let both = !blocks.is_empty() && !hours.is_empty();
        assert_eq!(
            line.contains(", whichever comes first"),
            both,
            "{blocks:?}/{hours:?}: {line}"
        );
        click(&s.app, "Build future send");
        assert_eq!(last_terms(&s), want, "{blocks:?}/{hours:?}");
    }
}

/// P6-X76a item 3 ("it gets stuck telling me Hours: must be more than
/// zero"): blocks and hours typed, then the hours taken away again, by
/// Backspace or by a 0. No line, Build stays on, and the future built is
/// blocks only. The reverse (a 0 in the blocks with a time) builds a time
/// only. Only no trigger at all, or a negative value, is refused. Red
/// before P6-X76a: "0" showed "Hours: Must be more than zero" and turned
/// Build off.
#[test]
fn clearing_hours_after_typing_them_leaves_blocks_only() {
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "5");
    type_in(&s.app, "Hours", "1");
    assert!(build_on(&s), "blocks and hours: Build is on");

    input::backspace_in(s.app.as_ref(), &find(&s.app, "Hours"), 1);
    flush();
    assert_eq!(
        s.review.lock().unwrap().hours_text(),
        "",
        "the box is empty"
    );
    assert_eq!(s.review.lock().unwrap().future_error(), "", "no line");
    assert!(build_on(&s), "hours cleared: Build is on");

    type_in(&s.app, "Hours", "0");
    assert!(
        !shown(&s.app, "Hours: Must be more than zero"),
        "a 0 in Hours is no time, not an error"
    );
    assert_eq!(s.review.lock().unwrap().future_error(), "", "no line");
    assert!(build_on(&s), "0 hours: Build is on");
    click(&s.app, "Build future send");
    assert_eq!(last_terms(&s), Some((Some(5), None)), "blocks only");

    // The reverse: a 0 in the blocks with a time set.
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Unlock after (blocks)", "0");
    type_in(&s.app, "Hours", "1");
    assert_eq!(s.review.lock().unwrap().future_error(), "", "no line");
    click(&s.app, "Build future send");
    assert_eq!(last_terms(&s), Some((None, Some(3_600))), "a time only");

    // Only no trigger at all, or a negative value, is refused.
    let s = setup(status(false, true, Some(190)));
    filled_form_sheet(&s);
    click(&s.app, "Make this a Future");
    type_in(&s.app, "Hours", "-1");
    assert!(shown(&s.app, "Hours: Digits only"), "a negative value");
    assert!(!build_on(&s), "negative: Build is off");
    type_in(&s.app, "Hours", "0");
    assert!(
        shown(&s.app, "Hours: Must be more than zero"),
        "a 0 and nothing else sets no trigger"
    );
    assert!(!build_on(&s), "no trigger: Build is off");
    type_in(&s.app, "Hours", "");
    assert!(!build_on(&s), "both empty: Build is off");
}

// ── P6-X77 (the owner, 11-27): Send and Send all wait until a new wallet's
// first scan has settled ──

/// While the first scan still runs, Core refuses the Next draft
/// (`CoreError::FirstScanPending`): the form stays on its route (no
/// sheet), the toast says so in Core's own sentence, and Next works again
/// (the refusal is retryable). The refusal lands through the production
/// shape — the door's callback posts `SendDraftFailed`, then
/// `land_plain_draft` (the event-loop body the testing backend never
/// runs) decides the sheet does not open.
#[test]
fn a_send_refused_while_the_first_scan_runs_says_so_and_stays_on_the_form() {
    let s = setup(status(false, true, Some(190)));
    go_to_send(&s);
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000); // 10 RTM
        send::sync(&s.app, &mut sg);
    }
    type_in(&s.app, "Address", REGTEST_ADDR);
    type_in(&s.app, "Amount (RTM)", "1");
    click(&s.app, "Next");
    let asked = s.send.lock().unwrap().send_epoch();
    assert_eq!(s.door.calls().drafts, 1, "one draft asked for");
    assert_eq!(
        s.door.calls().draft_amounts[0],
        rl_core::api::SendAmount::Sats(100_000_000),
        "a typed 1 RTM is a Sats request"
    );

    // The refusal lands: the door's callback (the production closure —
    // it posts the failure tagged with this Next's send count), then its
    // event-loop body.
    let e = CoreError::FirstScanPending;
    let done = s
        .door
        .draft_done
        .lock()
        .unwrap()
        .take()
        .expect("the draft's callback");
    done(Err(e.clone()));
    let tx = s.tx();
    assert!(
        !send::land_plain_draft(&s.app, &s.send, &s.review, Some(&tx), asked, Err(e.clone())),
        "no sheet opens for a refused draft"
    );
    s.pump();

    assert_eq!(s.route(), 9, "still the Send form — no review sheet");
    assert!(
        !s.review.lock().unwrap().has_draft(),
        "nothing on the sheet"
    );
    assert!(
        s.app.get_toast_visible(),
        "the message shows: {:?}",
        s.app.get_toast_message()
    );
    assert_eq!(
        s.app.get_toast_message().to_string(),
        "The wallet is still syncing. You can send once it is synced.",
        "Core's own sentence, verbatim"
    );
    assert!(
        next_enabled(&s),
        "Next is on again — the send can be retried"
    );
    assert!(
        !s.send.lock().unwrap().offer_consolidation(),
        "no consolidation offer for this refusal"
    );
}

/// The same shape with "Send all" on (P6-M4a's real kit switch): the
/// `SendAmount::Max` request is refused too — Core refuses Send and Send
/// all alike while the first scan runs — and the toast carries the same
/// sentence.
#[test]
fn a_send_all_refused_while_the_first_scan_runs_says_so_and_stays_on_the_form() {
    let s = setup(status(false, true, Some(190)));
    go_to_send(&s);
    {
        let mut sg = s.send.lock().unwrap();
        sg.set_spendable(1_000_000_000); // 10 RTM
        send::sync(&s.app, &mut sg);
    }
    type_in(&s.app, "Address", REGTEST_ADDR);
    // "Send all" (a real control): the amount box goes idle and the
    // request becomes `SendAmount::Max` (Core sizes it).
    click(&s.app, "Send all");
    assert!(s.app.global::<SendForm>().get_max(), "Send all is on");
    assert!(
        !find(&s.app, "Amount (RTM)")
            .accessible_enabled()
            .unwrap_or(false),
        "the box is read-only while Send all is on"
    );
    assert!(next_enabled(&s), "Max counts as a valid amount");
    click(&s.app, "Next");
    let asked = s.send.lock().unwrap().send_epoch();
    // Toggling Send all fired the sweep PREVIEW draft through the door
    // (`fire_sweep_preview`, P6-M4a — nothing is broadcast), then the
    // real Next: two `SendAmount::Max` requests, the door keeps the
    // last callback (the Next's).
    assert_eq!(s.door.calls().drafts, 2, "the sweep preview + the Next");
    assert_eq!(
        s.door.calls().draft_amounts.as_slice(),
        [rl_core::api::SendAmount::Max, rl_core::api::SendAmount::Max],
        "Send all sweeps — Core sizes it (preview and Next alike)"
    );

    // The refusal lands (the same production shape as the Sats form).
    let e = CoreError::FirstScanPending;
    let done = s
        .door
        .draft_done
        .lock()
        .unwrap()
        .take()
        .expect("the draft's callback");
    done(Err(e.clone()));
    let tx = s.tx();
    assert!(
        !send::land_plain_draft(&s.app, &s.send, &s.review, Some(&tx), asked, Err(e.clone())),
        "no sheet opens for a refused draft"
    );
    s.pump();

    assert_eq!(s.route(), 9, "still the Send form — no review sheet");
    assert!(
        !s.review.lock().unwrap().has_draft(),
        "nothing on the sheet"
    );
    assert_eq!(
        s.app.get_toast_message().to_string(),
        "The wallet is still syncing. You can send once it is synced.",
        "the same sentence the Sats form got"
    );
    assert!(
        next_enabled(&s),
        "Next is on again — the send can be retried"
    );
    assert!(
        s.app.global::<SendForm>().get_max(),
        "Send all is still on — the form kept the user's choice"
    );
}
