//! P6-V26: the Tools page's Input consolidation card (consolidation spec §4
//! V26 row; finding 039 "The page", "The destination", "GUI tests"; finding
//! 026 part b).
//!
//! The app is wired the way `bootstrap` wires it (`AppVm::new` + `vm::wire`,
//! `wire_send` for the Send case) with a fake Tools door that answers at
//! once and records every Core call. Every user step goes through a real
//! control (`click`, `type_into`, the title bar's close button, the lock
//! button); time moves only through the testing backend's mock clock (the
//! 200 ms auto-lock tick drives the debounce and the status poll) and the
//! fake door's clock (the countdown) — no sleeps.
//!
//! What only V27's regtest e2e can prove: that the rounds really broadcast
//! (the mempool holds exactly round 1, round 2 goes out after a mined
//! block), the balance and coin count after the run, the Activity rows
//! titled as transfers to yourself, and the real one-peer and fee-too-low
//! paths of the runner.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetSendRequest, Balances, ConsolidationEnd, ConsolidationPlan, ConsolidationProgress,
    ConsolidationRound, ConsolidationStatus, ConsolidationTx, ConsolidationTxState, CoreError,
    CoreWarning, Draft, DraftId, PlanId, ReceiveAddress, RunId, SecretString, SendRequest,
};
use rl_core::broadcast::ONE_PEER_WARNING;
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::ReviewDoor;
use rl_gui::vm::tools::{ToolsDone, ToolsDoor};
use rl_gui::vm::{self, AppVm, VmResult};
use rl_gui::window::{ResizeEdge, WindowMover};
use rl_gui::{App, Tools};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton};

use crate::support::input::{click, press_key, type_into};

const COIN: u64 = 100_000_000;
const SENTENCE: &str =
    "Combines many small coins into a few large ones, so large payments fit in one transaction.";
const PRIVACY: &str = "Combining coins links their addresses together on the blockchain. An unused address keeps the result apart from addresses you have already shared.";
/// 039's summary example, word for word (the fake plan carries its numbers).
const SUMMARY_200: &str = "2,431 coins · 1,234.5 RTM → 5 transactions · about 5 coins · fee 0.0036 RTM · 12 coins too small to move";
const SUMMARY_50: &str = "812 coins · 40.6 RTM → 3 transactions · about 3 coins · fee 0.0021 RTM · 4 coins too small to move";
const FIRST: &str = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";
const SAVINGS: &str = "RASnNhEeAfsrepCLefsugW57A5A1ZLSMW9";
const USED: &str = "RBBUFSZ8ZL1n7RSQmgxsqUeSJJQbPAAGND";
const FRESH: &str = "RBi8RCnaj77awpMmAjVegFJEeb9PJfx53K";
const SHOP: &str = "RCpXgQniFwx6j5weKUBsLq7WqHaP53Mgr4";
const UNUSED: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
const T0: i64 = 1_800_000_000;

fn addr(s: &str) -> Address {
    Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
}

/// The list rows' short form: the first and last eight characters.
fn short(s: &str) -> String {
    let head: String = s.chars().take(8).collect();
    let tail: String = s.chars().skip(s.chars().count() - 8).collect();
    format!("{head}…{tail}")
}

// ---- the fake Core door -------------------------------------------------

type PlanCall = (u64, Option<Address>, Option<u32>);

struct Fake {
    plans: Mutex<Vec<PlanCall>>,
    next_id: AtomicU64,
    two_rounds: AtomicBool,
    confirms: Mutex<Vec<(PlanId, String)>>,
    confirm_answers: Mutex<VecDeque<Result<RunId, CoreError>>>,
    status: Mutex<Option<ConsolidationStatus>>,
    status_calls: AtomicU32,
    stops: AtomicU32,
    rows: Vec<ReceiveAddress>,
    unused_calls: AtomicU32,
    now: AtomicI64,
}

fn row(a: &str, index: u32, label: Option<&str>, used: bool) -> ReceiveAddress {
    ReceiveAddress {
        address: addr(a),
        index,
        label: label.map(str::to_owned),
        used,
        payments: u32::from(used),
        received_sats: if used { COIN } else { 0 },
        last_used: None,
    }
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            plans: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
            two_rounds: AtomicBool::new(false),
            confirms: Mutex::new(Vec::new()),
            confirm_answers: Mutex::new(VecDeque::new()),
            status: Mutex::new(None),
            status_calls: AtomicU32::new(0),
            stops: AtomicU32::new(0),
            rows: vec![
                row(FIRST, 0, None, true),
                row(SAVINGS, 1, Some("Savings"), false),
                row(USED, 2, None, true),
                row(FRESH, 3, None, false),
                row(SHOP, 4, Some("Shop"), true),
            ],
            unused_calls: AtomicU32::new(0),
            now: AtomicI64::new(T0),
        })
    }

    fn plans(&self) -> Vec<PlanCall> {
        self.plans.lock().unwrap().clone()
    }

    fn set_status(&self, s: ConsolidationStatus) {
        *self.status.lock().unwrap() = Some(s);
    }

    /// A plan with numbers the GUI cannot derive: 039's example at 200 RTM,
    /// another set below it.
    fn make_plan(
        &self,
        threshold: u64,
        dest: Option<Address>,
        rate: Option<u32>,
    ) -> ConsolidationPlan {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let label = dest.as_ref().and_then(|d| {
            self.rows
                .iter()
                .find(|r| &r.address == d)
                .and_then(|r| r.label.clone())
        });
        let big = threshold >= 200 * COIN;
        let rounds = if self.two_rounds.load(Ordering::SeqCst) {
            vec![(5, 300_000), (1, 60_000)]
        } else if big {
            vec![(5, 360_000)]
        } else {
            vec![(3, 210_000)]
        };
        ConsolidationPlan {
            id: Some(PlanId(id)),
            threshold_sats: threshold,
            destination: dest.unwrap_or_else(|| addr(FIRST)),
            destination_label: label,
            fee_rate_sats_per_vb: rate.unwrap_or(2),
            coins: if big { 2_431 } else { 812 },
            total_in_sats: if big { 123_450_000_000 } else { 4_060_000_000 },
            total_fee_sats: if big { 360_000 } else { 210_000 },
            rounds: rounds
                .into_iter()
                .map(|(txs, fee_sats)| ConsolidationRound {
                    txs,
                    inputs: txs * 600,
                    fee_sats,
                })
                .collect(),
            result_coins: if big { 5 } else { 3 },
            skipped_uneconomic: if big { 12 } else { 4 },
            skipped_unconfirmed: 0,
            left_for_next_run: 0,
            remaining_under_threshold: 0,
            empty: None,
        }
    }
}

impl ToolsDoor for Fake {
    fn plan(
        &self,
        threshold_sats: u64,
        destination: Option<Address>,
        fee_rate: Option<u32>,
        done: ToolsDone<ConsolidationPlan>,
    ) {
        self.plans
            .lock()
            .unwrap()
            .push((threshold_sats, destination.clone(), fee_rate));
        done(Ok(self.make_plan(threshold_sats, destination, fee_rate)));
    }

    fn confirm(&self, plan: PlanId, password: SecretString, done: ToolsDone<RunId>) {
        self.confirms
            .lock()
            .unwrap()
            .push((plan, password.as_str().to_owned()));
        let answer = self
            .confirm_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(RunId(3)));
        done(answer);
    }

    fn status(&self, done: Box<dyn FnOnce(Option<ConsolidationStatus>) + Send + 'static>) {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        done(self.status.lock().unwrap().clone());
    }

    fn stop(&self, done: ToolsDone<()>) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        done(Ok(()));
    }

    fn addresses(&self, done: ToolsDone<Vec<ReceiveAddress>>) {
        done(Ok(self.rows.clone()));
    }

    fn unused_address(&self, done: ToolsDone<Address>) {
        self.unused_calls.fetch_add(1, Ordering::SeqCst);
        done(Ok(addr(UNUSED)));
    }

    fn now_unix(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// A run's status; `sent` counts what left the wallet.
fn status(
    rounds: u32,
    txs: &[(u32, ConsolidationTxState)],
    end: Option<ConsolidationEnd>,
    eta: Option<i64>,
) -> ConsolidationStatus {
    use ConsolidationTxState as S;
    let n =
        |f: &dyn Fn(S) -> bool| u32::try_from(txs.iter().filter(|(_, s)| f(*s)).count()).unwrap();
    let round = txs
        .iter()
        .filter(|(_, s)| matches!(s, S::Queued | S::Sent))
        .map(|(r, _)| *r)
        .min()
        .unwrap_or(rounds);
    ConsolidationStatus {
        progress: ConsolidationProgress {
            run: RunId(3),
            round,
            rounds,
            total: u32::try_from(txs.len()).unwrap(),
            sent: n(&|s| matches!(s, S::Sent | S::Confirmed | S::TimedOut)),
            confirmed: n(&|s| s == S::Confirmed),
            not_accepted: n(&|s| s == S::NotAccepted),
            not_sent: n(&|s| s == S::NotSent),
            coins_combined: 0,
            coins_unchanged: 0,
            next_block_eta_unix: eta,
            end,
            fee_too_low: false,
        },
        txs: txs
            .iter()
            .enumerate()
            .map(|(i, &(round, state))| ConsolidationTx {
                round,
                txid: txid(i),
                inputs: 600,
                fee_sats: 72_000,
                state,
            })
            .collect(),
        last_reason: None,
    }
}

fn txid(i: usize) -> Txid {
    Txid::of(&[u8::try_from(i).unwrap() + 1])
}

// ---- the app ------------------------------------------------------------

struct StillMover;
impl WindowMover for StillMover {
    fn drag(&self, _window: &slint::Window) {}
    fn resize(&self, _window: &slint::Window, _edge: ResizeEdge) {}
}

fn new_app() -> Rc<App> {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            // P6-V26b: the backup section now sits above the consolidation
            // card; a taller window keeps the whole card in view.
            height: 1500.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    app
}

/// The production wiring with the fake Tools door, on Home.
fn setup() -> (Rc<App>, Rc<Mutex<AppVm>>, Arc<Fake>) {
    let app = new_app();
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::Home,
    )));
    let fake = Fake::new();
    {
        let mut v = vm.lock().unwrap();
        v.start();
        v.set_gui_settings(Chain::Mainnet, false);
        let door: Arc<dyn ToolsDoor> = fake.clone();
        v.set_tools_door(door);
    }
    vm::wire(&app, &vm);
    (app, vm, fake)
}

/// `n` auto-lock ticks (200 ms each): each drains the results, then runs
/// the Tools card's debounce and status poll.
fn tick(n: usize) {
    for _ in 0..n {
        mock_elapsed_time(Duration::from_millis(200));
    }
}

/// The visible element with this label and role.
fn shown(app: &App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    let l = label.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| {
            e.accessible_role() == Some(role)
                && e.accessible_label().is_some_and(|x| x.as_str() == l)
        })
        .find_first()
}

/// The visible element with this label, whatever its role.
fn shown_any(app: &App, label: &str) -> Option<ElementHandle> {
    let l = label.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| e.accessible_label().is_some_and(|x| x.as_str() == l))
        .find_first()
}

fn get(app: &App, label: &str, role: AccessibleRole) -> ElementHandle {
    shown(app, label, role).unwrap_or_else(|| panic!("no visible {role:?} labelled {label:?}"))
}

fn says(app: &App, text: &str) -> bool {
    shown_any(app, text).is_some()
}

fn press(app: &Rc<App>, label: &str) {
    click(app.as_ref(), &get(app, label, AccessibleRole::Button));
}

fn enabled(app: &App, label: &str) -> bool {
    get(app, label, AccessibleRole::Button).accessible_enabled() != Some(false)
}

/// The Tools rail row, then the plan lands.
fn open_tools(app: &Rc<App>) {
    click(app.as_ref(), &get(app, "Tools", AccessibleRole::ListItem));
    tick(4);
}

/// "Input Consolidation", the password, "Confirm and send".
fn confirm_with(app: &Rc<App>, password: &str) {
    if !says(app, "Review input consolidation") {
        press(app, "Input Consolidation");
        tick(1);
    }
    type_into(
        app.as_ref(),
        &get(app, "Password", AccessibleRole::TextInput),
        password,
    );
    press(app, "Confirm and send");
    tick(3);
}

fn title(app: &App) -> String {
    app.global::<Tools>().get_progress_title().to_string()
}

// ---- the tests ----------------------------------------------------------

/// 039 GUI list: the Tools route — the rail's row opens the card with its
/// sentence, the 200 RTM default, "Your first address", the Send form's fee
/// chips and the primary button; the page plans once on entry with Core's
/// defaults. Red: without the rail row (nav-rail.slint) the row is missing.
#[test]
fn the_tools_rail_row_opens_the_input_consolidation_card() {
    let (app, vm, fake) = setup();
    open_tools(&app);
    assert_eq!(vm.lock().unwrap().route(), Screen::Tools);
    assert!(says(&app, "Input consolidation"), "the card's title");
    assert!(says(&app, SENTENCE), "039's sentence");
    let field = get(
        &app,
        "Combine coins smaller than",
        AccessibleRole::TextInput,
    );
    assert_eq!(field.accessible_value().unwrap_or_default(), "200");
    let dest = get(&app, "Send the combined coins to", AccessibleRole::Combobox);
    assert_eq!(
        dest.accessible_value().unwrap_or_default(),
        "Your first address"
    );
    // P6-V06a: the Send form's chips since P6-V06 — Minimum is the default.
    let minimum = get(&app, "Minimum", AccessibleRole::Button);
    assert_eq!(
        minimum.accessible_checked(),
        Some(true),
        "Minimum is the default fee"
    );
    assert_eq!(
        fake.plans(),
        vec![(200 * COIN, None, None)],
        "one plan on entry: 200 RTM, Core's default destination and fee"
    );
    assert!(
        enabled(&app, "Input Consolidation"),
        "a plan arms the button"
    );
    press_key(app.as_ref(), Key::Escape);
    tick(1);
    assert_eq!(vm.lock().unwrap().route(), Screen::Home, "Escape goes back");
}

/// P6-V06a: the card's fee chips are the Send form's since P6-V06 —
/// Minimum (the default: 1 sat/vB, Core's default, so the plan asks for
/// `None`, as Send does), Priority (2 sat/vB) and Custom; no Normal or
/// Economy chip. Each chip sets the rate the next plan asks Core for.
/// Red: with V26's chip row (Economy/Normal/Priority/Custom) there is no
/// Minimum chip; with Priority mapped to the wallet default the plan asks
/// for `None` instead of 2.
#[test]
fn the_fee_chips_are_the_send_forms_and_set_the_plans_rate() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    for gone in ["Normal", "Economy"] {
        assert!(
            shown(&app, gone, AccessibleRole::Button).is_none(),
            "no {gone} chip on the card"
        );
    }
    let minimum = get(&app, "Minimum", AccessibleRole::Button);
    assert_eq!(minimum.accessible_checked(), Some(true), "the default");
    assert!(says(&app, "Minimum · 1 sat/vB (wallet default)"));
    assert_eq!(
        fake.plans().last().map(|p| p.2),
        Some(None),
        "Minimum: Core's default rate"
    );

    press(&app, "Priority");
    tick(6);
    assert_eq!(
        get(&app, "Priority", AccessibleRole::Button).accessible_checked(),
        Some(true)
    );
    assert!(says(&app, "Priority · 2 sat/vB"));
    assert_eq!(fake.plans().last().map(|p| p.2), Some(Some(2)), "Priority");

    press(&app, "Custom");
    tick(1);
    let field = get(&app, "Custom fee (sat/vB)", AccessibleRole::TextInput);
    type_into(app.as_ref(), &field, "7");
    tick(6);
    assert_eq!(
        fake.plans().last().map(|p| p.2),
        Some(Some(7)),
        "Custom: the typed rate"
    );

    press(&app, "Minimum");
    tick(6);
    assert_eq!(
        fake.plans().last().map(|p| p.2),
        Some(None),
        "back to Minimum"
    );
}

/// 039 GUI list: the summary follows the threshold box and comes from
/// Core's plan (the numbers are the fake's, not GUI math); typing is
/// debounced (one plan for several keys); zero is refused without a plan.
/// Red: a summary that counts transactions from the coins
/// (`coins.div_ceil(600)`) shows 2, not Core's 3, for the second plan.
#[test]
fn the_summary_follows_the_threshold_and_comes_from_core() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    assert!(says(&app, SUMMARY_200), "039's example line, from the plan");

    let field = get(
        &app,
        "Combine coins smaller than",
        AccessibleRole::TextInput,
    );
    type_into(app.as_ref(), &field, "50");
    tick(1);
    assert_eq!(fake.plans().len(), 1, "no plan per keystroke");
    tick(5);
    let plans = fake.plans();
    assert_eq!(plans.len(), 2, "one plan after the typing stopped");
    assert_eq!(plans[1].0, 50 * COIN);
    assert!(says(&app, SUMMARY_50), "the line follows Core's new plan");
    assert!(!says(&app, SUMMARY_200));

    type_into(app.as_ref(), &field, "0");
    tick(6);
    assert_eq!(fake.plans().len(), 2, "zero never reaches Core");
    // The kit field's error line is not in the accessibility tree; its
    // text is the global's.
    assert_eq!(
        app.global::<Tools>().get_threshold_error(),
        "Enter an amount above zero"
    );
    assert!(!enabled(&app, "Input Consolidation"), "no plan, no start");
}

/// 039 GUI list: the dropdown lists only own receiving addresses that are
/// used or labelled; a pick becomes the plan's destination; "Unused
/// address" gives the same address on a second click. Red: without the
/// `used || label` filter the fresh address shows in the list.
#[test]
fn the_destination_list_shows_used_or_labelled_own_addresses() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    click(
        app.as_ref(),
        &get(&app, "Send the combined coins to", AccessibleRole::Combobox),
    );
    tick(1);
    let savings = format!("Savings · {}", short(SAVINGS));
    for row in [
        "Your first address".to_owned(),
        short(FIRST),
        savings.clone(),
        short(USED),
        format!("Shop · {}", short(SHOP)),
    ] {
        assert!(
            shown(&app, &row, AccessibleRole::ListItem).is_some(),
            "row {row:?}"
        );
    }
    assert!(
        !says(&app, &short(FRESH)),
        "an unused, unlabelled address is not listed"
    );

    click(app.as_ref(), &get(&app, &savings, AccessibleRole::ListItem));
    tick(5);
    let dest = get(&app, "Send the combined coins to", AccessibleRole::Combobox);
    assert_eq!(dest.accessible_value().unwrap_or_default(), savings);
    assert_eq!(fake.plans().last().unwrap().1, Some(addr(SAVINGS)));

    press(&app, "Unused address");
    tick(5);
    let want = format!("Unused address · {}", short(UNUSED));
    let dest = get(&app, "Send the combined coins to", AccessibleRole::Combobox);
    assert_eq!(dest.accessible_value().unwrap_or_default(), want);
    let plans = fake.plans().len();
    assert_eq!(fake.plans().last().unwrap().1, Some(addr(UNUSED)));

    press(&app, "Unused address");
    tick(5);
    assert_eq!(fake.unused_calls.load(Ordering::SeqCst), 2);
    let dest = get(&app, "Send the combined coins to", AccessibleRole::Combobox);
    assert_eq!(
        dest.accessible_value().unwrap_or_default(),
        want,
        "the same address"
    );
    assert_eq!(
        fake.plans().len(),
        plans,
        "the same destination does not re-plan"
    );
}

/// 039 GUI list: the review numbers equal the plan; live re-planning stops
/// while the review sheet is open (a balance change plans nothing) and
/// resumes on Cancel. Red: without the `review_open` guard in
/// `ToolsVm::frozen` the balance flush re-plans behind the sheet.
#[test]
fn the_review_shows_the_plan_and_freezes_replanning() {
    let (app, vm, fake) = setup();
    fake.two_rounds.store(true, Ordering::SeqCst);
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    assert!(says(&app, "Review input consolidation"));
    for line in [
        "Coins 2,431 coins",
        "Total in 1,234.5 RTM",
        "Transactions 6",
        "Round 1: 5 transactions · fee 0.003 RTM",
        "Round 2: 1 transaction · fee 0.0006 RTM",
        "Total fee 0.0036 RTM",
        FIRST,
        PRIVACY,
        "This needs 2 rounds. Round 1 sends 5 transactions now. Round 2 (1 transaction) is sent automatically after the next block, usually about 2 minutes. Keep Raptor Lite open until it finishes.",
        "Total leaving your wallet: 0.0036 RTM (fees only)",
    ] {
        assert!(says(&app, line), "the sheet shows {line:?}");
    }

    let planned = fake.plans().len();
    vm.lock().unwrap().handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: 7 * COIN,
            ..Balances::default()
        }),
        ..UiFlush::default()
    });
    tick(8);
    assert_eq!(
        fake.plans().len(),
        planned,
        "no re-plan while the sheet is open"
    );
    assert!(says(&app, "Review input consolidation"));

    press(&app, "Cancel");
    tick(4);
    assert!(!says(&app, "Review input consolidation"));
    assert_eq!(fake.plans().len(), planned + 1, "Cancel plans afresh");
}

/// A wrong password keeps the sheet and the plan: the same PlanId goes to
/// Core again, nothing re-plans, the box is empty. Red: treating
/// WrongPassword like other refusals (closing the sheet) fails here.
#[test]
fn a_wrong_password_keeps_the_plan() {
    let (app, _vm, fake) = setup();
    fake.confirm_answers
        .lock()
        .unwrap()
        .extend([Err(CoreError::WrongPassword), Ok(RunId(3))]);
    use ConsolidationTxState as S;
    fake.set_status(status(1, &[(1, S::Queued); 5], None, None));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    assert!(says(&app, "Review input consolidation"), "the sheet stays");
    assert!(says(&app, "Wrong password"));
    assert_eq!(app.global::<Tools>().get_password(), "", "the box is empty");
    assert_eq!(fake.plans().len(), 1, "no re-plan");

    confirm_with(&app, "pw-right");
    let confirms = fake.confirms.lock().unwrap().clone();
    assert_eq!(confirms.len(), 2);
    assert_eq!(
        confirms[0].0, confirms[1].0,
        "the same plan, confirmed again"
    );
    assert_eq!(confirms[1].1, "pw-right");
    assert!(!says(&app, "Review input consolidation"));
    assert_eq!(title(&app), "Sending 1 of 5…");
    assert!(says(&app, "Sending 1 of 5…"));
}

/// A confirm refusal (the coins moved) closes the sheet, says so in plain
/// words and plans again. Red: without `schedule_now` in the refusal arm
/// no new plan is asked for.
#[test]
fn a_confirm_refusal_is_said_plainly_and_replans() {
    let (app, _vm, fake) = setup();
    fake.confirm_answers
        .lock()
        .unwrap()
        .push_back(Err(CoreError::Other(
            "The coins changed since this plan was made. Review it again.".to_owned(),
        )));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    assert!(
        !says(&app, "Review input consolidation"),
        "the sheet closed"
    );
    assert!(says(
        &app,
        "The coins changed since this plan was made. Nothing was sent. Review it again"
    ));
    tick(3);
    assert_eq!(fake.plans().len(), 2, "a fresh plan");
    assert!(says(&app, SUMMARY_200));
}

/// 039 GUI list: Stop works — each txid shows, Stop reaches Core, the end
/// says how many went out, Done returns to the form. Red: dropping the
/// `door.stop` call leaves the stop count at 0.
#[test]
fn progress_shows_each_txid_and_stop_stops() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.set_status(status(
        1,
        &[(1, S::Sent), (1, S::Queued), (1, S::Queued)],
        None,
        None,
    ));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    assert!(says(&app, "Sending 2 of 3…"), "{}", title(&app));
    for (i, word) in [(0, "Sent"), (1, "Waiting"), (2, "Waiting")] {
        let label = format!("Round 1, {word}, {}", txid(i));
        assert!(says(&app, &label), "tx row {label:?}");
    }

    press(&app, "Stop");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1, "Stop reached Core");
    assert!(says(&app, "Stopping after this transaction…"));
    fake.set_status(status(
        1,
        &[(1, S::Sent), (1, S::NotSent), (1, S::NotSent)],
        Some(ConsolidationEnd::Stopped),
        None,
    ));
    tick(3);
    assert!(says(
        &app,
        "Stopped: 1 of 3 transactions went out. The rest were not sent; their coins are unchanged"
    ));
    let planned = fake.plans().len();
    press(&app, "Done");
    tick(3);
    assert!(says(&app, "Input Consolidation"), "back to the form");
    assert_eq!(fake.plans().len(), planned + 1, "the form plans afresh");
}

/// The end of a run in plain words: a failure says how many went out, a
/// partial run names what was not accepted, a completed run says where
/// to find the transactions (039 "Afterwards").
#[test]
fn the_end_texts_say_how_many_went_out() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    open_tools(&app);
    let mut partial = status(
        1,
        &[
            (1, S::Sent),
            (1, S::Sent),
            (1, S::Sent),
            (1, S::Sent),
            (1, S::NotAccepted),
        ],
        Some(ConsolidationEnd::Partial),
        None,
    );
    partial.progress.coins_unchanged = 600;
    for (st, text) in [
        (
            status(
                1,
                &[
                    (1, S::Sent),
                    (1, S::Sent),
                    (1, S::NotSent),
                    (1, S::NotSent),
                    (1, S::NotSent),
                ],
                Some(ConsolidationEnd::Failed),
                None,
            ),
            "The run stopped: 2 of 5 transactions went out. The rest were not sent; their coins are unchanged",
        ),
        (
            partial,
            "4 of 5 combined; 1 transaction was not accepted: its 600 coins are unchanged",
        ),
        (
            status(
                1,
                &[(1, S::Confirmed); 5],
                Some(ConsolidationEnd::Completed),
                None,
            ),
            "5 transactions sent. They appear in Activity as transfers to yourself.",
        ),
    ] {
        fake.set_status(st);
        confirm_with(&app, "pw-test");
        assert!(says(&app, text), "{text:?} (title {:?})", title(&app));
        press(&app, "Done");
        tick(3);
    }
}

/// The countdown runs from Core's `next_block_eta_unix` against the
/// door's clock: about 2:00 at 120 s, about 0:01 at 1 s, then "0:35 over"
/// — never a frozen 0:00. Red: a countdown clamped at zero
/// (`mm_ss(0)` for the overrun) shows "0:00 over" at the last step.
#[test]
fn the_countdown_counts_down_then_over() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    let eta = T0 + 120;
    fake.set_status(status(
        2,
        &[(1, S::Sent), (1, S::Sent), (2, S::Queued)],
        None,
        Some(eta),
    ));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    assert!(
        says(
            &app,
            "Round 1 of 2 sent. Round 2 starts after the next block: about 2:00"
        ),
        "{}",
        title(&app)
    );
    fake.now.store(eta - 1, Ordering::SeqCst);
    tick(1);
    assert!(
        says(
            &app,
            "Round 1 of 2 sent. Round 2 starts after the next block: about 0:01"
        ),
        "{}",
        title(&app)
    );
    fake.now.store(eta + 35, Ordering::SeqCst);
    tick(1);
    assert!(
        says(&app, "Waiting for the next block… 0:35 over"),
        "{}",
        title(&app)
    );
}

/// The runner's last reason shows as one capped line; the repeated
/// one-peer warnings fold into one line with a count and raise no toast.
/// Red: without the fold in `handle_flush` each warning toasts and the
/// line stays empty.
#[test]
fn the_last_reason_is_one_line_and_one_peer_warnings_fold() {
    let (app, vm, fake) = setup();
    use ConsolidationTxState as S;
    let mut st = status(1, &[(1, S::Sent), (1, S::Queued)], None, None);
    st.last_reason = Some(format!(
        "peer said:\nbad-txns-in-belowout {}",
        "x".repeat(200)
    ));
    fake.set_status(st);
    open_tools(&app);
    confirm_with(&app, "pw-test");
    let reason = app.global::<Tools>().get_progress_reason().to_string();
    assert!(
        reason.starts_with("peer said: bad-txns-in-belowout x"),
        "{reason:?}"
    );
    assert!(!reason.contains('\n'), "one line");
    assert_eq!(reason.chars().count(), 121, "capped at 120 + the ellipsis");
    assert!(reason.ends_with('…'));
    assert!(says(&app, &reason), "the line is on screen");

    for _ in 0..3 {
        vm.lock().unwrap().handle_flush(&UiFlush {
            warnings: vec![CoreWarning::Message(ONE_PEER_WARNING.to_owned())],
            ..UiFlush::default()
        });
    }
    tick(1);
    assert!(says(&app, &format!("{ONE_PEER_WARNING} (3 times)")));
    assert!(
        !app.get_toast_message().contains("one peer"),
        "no toast: {:?}",
        app.get_toast_message()
    );
}

/// Closing the window while a transaction is still Queued warns first:
/// Keep open keeps it, Close anyway closes (bootstrap's Core stop runs).
/// Red: a guard that ignores Queued closes at the first click.
#[test]
fn closing_while_queued_warns_first() {
    let (app, vm, fake) = setup();
    rl_gui::window::setup(&app, true, Rc::new(StillMover));
    let closed = Rc::new(Cell::new(0u32));
    {
        let closed = closed.clone();
        vm::tools::install_close_guard(&app, &vm, move || closed.set(closed.get() + 1));
    }
    use ConsolidationTxState as S;
    fake.set_status(status(
        2,
        &[(1, S::Sent), (1, S::Sent), (2, S::Queued)],
        None,
        Some(T0 + 120),
    ));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    let close_btn = || {
        ElementHandle::find_by_element_id(app.as_ref(), "KitTitleBar::close-btn")
            .next()
            .expect("the title bar's close button")
    };
    let warning = "Round 2 has not been sent yet. Close anyway?";

    close_btn().mock_single_click(PointerEventButton::Left);
    tick(1);
    assert!(says(&app, warning), "the warning shows");
    assert_eq!(closed.get(), 0, "the window stays");
    assert!(app.window().is_visible());

    press(&app, "Keep open");
    tick(1);
    assert!(!says(&app, warning));
    assert_eq!(closed.get(), 0);

    close_btn().mock_single_click(PointerEventButton::Left);
    tick(1);
    press(&app, "Close anyway");
    tick(1);
    assert_eq!(closed.get(), 1, "Close anyway closes");
    assert!(!app.window().is_visible());
}

/// Nothing Queued (every round is out): the window closes at once.
#[test]
fn closing_with_nothing_queued_closes_at_once() {
    let (app, vm, fake) = setup();
    rl_gui::window::setup(&app, true, Rc::new(StillMover));
    let closed = Rc::new(Cell::new(0u32));
    {
        let closed = closed.clone();
        vm::tools::install_close_guard(&app, &vm, move || closed.set(closed.get() + 1));
    }
    use ConsolidationTxState as S;
    fake.set_status(status(2, &[(1, S::Confirmed), (2, S::Sent)], None, None));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    ElementHandle::find_by_element_id(app.as_ref(), "KitTitleBar::close-btn")
        .next()
        .expect("the title bar's close button")
        .mock_single_click(PointerEventButton::Left);
    tick(1);
    assert_eq!(closed.get(), 1, "no warning: nothing waits to be sent");
}

/// Lock the app with the review sheet open, then unlock.
fn lock_and_unlock(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>, while_locked: impl FnOnce()) {
    let lock_btn = shown(app, "Wallet locked", AccessibleRole::Button)
        .or_else(|| shown(app, "Lock wallet", AccessibleRole::Button))
        .expect("the top strip's lock button");
    click(app.as_ref(), &lock_btn);
    tick(1);
    assert_eq!(vm.lock().unwrap().route(), Screen::Lock);
    while_locked();
    type_into(
        app.as_ref(),
        &get(app, "Password", AccessibleRole::TextInput),
        "pw-test",
    );
    press(app, "Unlock");
    tick(1);
    {
        let mut v = vm.lock().unwrap();
        let _ = v.pump_results();
        let _ = v.results_sender().send(VmResult::Unlock(Ok(())));
        let _ = v.pump_results();
    }
    tick(1);
    assert_eq!(
        vm.lock().unwrap().route(),
        Screen::Tools,
        "back where it was"
    );
}

/// A lock closes the review sheet (its password wiped, a fresh plan after
/// the unlock) but not the progress view, and the run's status is polled
/// while locked. Red: an `on_lock` that clears the run loses the progress
/// view.
#[test]
fn a_lock_closes_the_review_but_not_the_progress() {
    let (app, vm, fake) = setup();
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    type_into(
        app.as_ref(),
        &get(&app, "Password", AccessibleRole::TextInput),
        "pw-test",
    );
    let planned = fake.plans().len();
    lock_and_unlock(&app, &vm, || {
        assert!(
            !app.global::<Tools>().get_review_open(),
            "the lock closed the sheet"
        );
        assert_eq!(
            app.global::<Tools>().get_password(),
            "",
            "its password is wiped"
        );
    });
    tick(3);
    assert!(!says(&app, "Review input consolidation"));
    assert_eq!(
        fake.plans().len(),
        planned + 1,
        "a fresh plan after the unlock"
    );

    use ConsolidationTxState as S;
    fake.set_status(status(1, &[(1, S::Sent), (1, S::Queued)], None, None));
    confirm_with(&app, "pw-test");
    assert!(says(&app, "Sending 2 of 2…"), "{}", title(&app));
    let polls = fake.status_calls.load(Ordering::SeqCst);
    lock_and_unlock(&app, &vm, || {
        tick(12);
        assert!(
            fake.status_calls.load(Ordering::SeqCst) > polls,
            "the run is still polled while locked"
        );
        assert!(app.global::<Tools>().get_progress_shown());
    });
    tick(1);
    assert!(says(&app, "Sending 2 of 2…"), "the progress view stayed");
    assert!(shown(&app, "Stop", AccessibleRole::Button).is_some());
}

/// A Send-form door whose every draft is too large (Core's TxTooLarge).
struct TooLarge;
impl ReviewDoor for TooLarge {
    fn draft_send(
        &self,
        _req: SendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::TxTooLarge { coins: 3_000 }));
    }
    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::TxTooLarge { coins: 3_000 }));
    }
    fn confirm(
        &self,
        _id: DraftId,
        _password: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        on_done(Err(CoreError::UnknownDraft));
    }
}

/// Finding 026 part b: Send all refused as too large offers "Open Input
/// Consolidation", which opens Tools with the card ready (a plan asked
/// for); Back returns to the Send form. Red: without the
/// `SendTooManyCoins` result the button never shows.
#[test]
fn send_all_too_large_opens_input_consolidation() {
    let app = new_app();
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::Home,
    )));
    let fake = Fake::new();
    {
        let mut v = vm.lock().unwrap();
        v.start();
        v.set_gui_settings(Chain::Regtest, false);
        let door: Arc<dyn ToolsDoor> = fake.clone();
        v.set_tools_door(door);
    }
    vm::wire(&app, &vm);
    let door: Arc<dyn ReviewDoor> = Arc::new(TooLarge);
    let (send_vm, _review) = vm::wire_send(&app, Chain::Regtest, door, Some(&vm));
    send_vm.lock().unwrap().set_spendable(500 * COIN);

    press(&app, "Send");
    tick(1);
    assert_eq!(vm.lock().unwrap().route(), Screen::Send);
    assert!(
        shown(&app, "Open Input Consolidation", AccessibleRole::Button).is_none(),
        "no offer before a refusal"
    );
    get(&app, "Address", AccessibleRole::TextInput).set_accessible_value(REGTEST_ADDR);
    let send_all = shown_any(&app, "Send all").expect("the Send all switch");
    click(app.as_ref(), &send_all);
    tick(1);
    press(&app, "Next");
    tick(2);
    assert!(says(
        &app,
        "This wallet has too many small coins to send in one transaction."
    ));
    press(&app, "Open Input Consolidation");
    tick(4);
    assert_eq!(vm.lock().unwrap().route(), Screen::Tools);
    assert_eq!(
        fake.plans().len(),
        1,
        "the card is ready: a plan was asked for"
    );
    assert!(says(&app, SUMMARY_200));
    // The refusal's toast goes first (Escape dismisses a toast before it
    // goes back); after it, Escape is Back.
    tick(25);
    press_key(app.as_ref(), Key::Escape);
    tick(1);
    assert_eq!(
        vm.lock().unwrap().route(),
        Screen::Send,
        "Back returns to Send"
    );
}
