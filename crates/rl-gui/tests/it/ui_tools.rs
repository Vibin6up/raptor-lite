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
    CoreWarning, Draft, DraftId, DustCoin, PlanId, ReceiveAddress, RunId, SecretString,
    SendRequest, TxStatus,
};
use rl_core::broadcast::ONE_PEER_WARNING;
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::ReviewDoor;
use rl_gui::vm::tools::{ConsolidationProof, ToolsDone, ToolsDoor};
use rl_gui::vm::{self, AppVm, VmResult};
use rl_gui::window::{ResizeEdge, WindowMover};
use rl_gui::{App, Tools};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton};

use crate::support::input::{click, press_key, type_into};

const COIN: u64 = 100_000_000;
const SENTENCE: &str =
    "Combines many small inputs into a few large ones, so large payments fit in one transaction.";
const PRIVACY: &str = "Combining inputs links their addresses together on the blockchain. An unused address keeps the result apart from addresses you have already shared.";
/// The summary (P6-X35, 11-26), from the fake plan's numbers (039's
/// example); P6-X68: what ONE run does, with the
/// plan's own numbers.
const SUMMARY_200: &str = "This run: 5 transactions, each combining up to 487 inputs into one output. Fee Estimate: 0.0036 RTM. 12 inputs are worth less than the fee to move them, so they stay.";
const SUMMARY_50: &str = "This run: 3 transactions, each combining up to 271 inputs into one output. Fee Estimate: 0.0021 RTM. 4 inputs are worth less than the fee to move them, so they stay.";
/// P6-X35: the owner's live plan (11-26, threshold 1500 RTM), one transaction.
const SUMMARY_1500: &str =
    "This run: 1 transaction, combining 500 inputs into one output. Fee Estimate: 0.00074046 RTM.";
/// P6-X44: the two-round plan (5 + 1 transactions, 0.003 + 0.0006 RTM): the
/// line is about this run, round 1, and says the run must repeat (P6-X68).
/// Red: "6 transactions" and "0.0036 RTM".
const SUMMARY_ROUNDS: &str = "This run: 5 transactions, each combining up to 487 inputs into one output. Run again after they confirm to combine those. Fee Estimate: 0.003 RTM. 12 inputs are worth less than the fee to move them, so they stay.";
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

/// The picker's short form (P6-X35, the owner: "the first 6 digits ....
/// last 6").
fn short(s: &str) -> String {
    let head: String = s.chars().take(6).collect();
    let tail: String = s.chars().skip(s.chars().count() - 6).collect();
    format!("{head}…{tail}")
}

// ---- the fake Core door -------------------------------------------------

type PlanCall = (u64, Option<Address>, Option<u32>);

struct Fake {
    plans: Mutex<Vec<PlanCall>>,
    next_id: AtomicU64,
    two_rounds: AtomicBool,
    /// P6-X47b: the plans' `skipped_unconfirmed` (below 1,000 RTM).
    unconfirmed: AtomicU32,
    /// P6-X61: the plans' `remaining_under_threshold` and
    /// `left_for_next_run` (below 1,000 RTM).
    under: AtomicU32,
    left: AtomicU32,
    /// P6-X61: while set, `plan` answers this error.
    plan_err: Mutex<Option<CoreError>>,
    confirms: Mutex<Vec<(PlanId, String)>>,
    /// P6-V47: each confirm's proof kind ("Unlocked", "Code", "Password").
    kinds: Mutex<Vec<String>>,
    confirm_answers: Mutex<VecDeque<Result<RunId, CoreError>>>,
    /// P6-X24: while set, `confirm` keeps its `done` in `held` (the sheet
    /// stays "confirming") until the test answers it.
    hold_confirm: AtomicBool,
    held: Mutex<Option<ToolsDone<RunId>>>,
    status: Mutex<Option<ConsolidationStatus>>,
    status_calls: AtomicU32,
    stops: AtomicU32,
    rows: Vec<ReceiveAddress>,
    /// P6-X17: when set, `addresses` answers this error instead of `rows`.
    addresses_err: Mutex<Option<CoreError>>,
    /// P6-X17 round 2: when set, `unused_address` answers this error.
    unused_err: Mutex<Option<CoreError>>,
    unused_calls: AtomicU32,
    now: AtomicI64,
    /// P6-X81: the Dust list — the rows `list_dust` returns and the
    /// Unfreeze outpoints it received (in order).
    dust_rows: Mutex<Vec<DustCoin>>,
    unfrozen: Mutex<Vec<(Txid, u32)>>,
    /// P6-X81: each plan's `include_dust` (in call order).
    dust_plans: Mutex<Vec<bool>>,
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
            unconfirmed: AtomicU32::new(0),
            under: AtomicU32::new(0),
            left: AtomicU32::new(0),
            plan_err: Mutex::new(None),
            confirms: Mutex::new(Vec::new()),
            kinds: Mutex::new(Vec::new()),
            confirm_answers: Mutex::new(VecDeque::new()),
            hold_confirm: AtomicBool::new(false),
            held: Mutex::new(None),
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
            addresses_err: Mutex::new(None),
            unused_err: Mutex::new(None),
            unused_calls: AtomicU32::new(0),
            now: AtomicI64::new(T0),
            dust_rows: Mutex::new(Vec::new()),
            unfrozen: Mutex::new(Vec::new()),
            dust_plans: Mutex::new(Vec::new()),
        })
    }

    fn plans(&self) -> Vec<PlanCall> {
        self.plans.lock().unwrap().clone()
    }

    fn set_status(&self, s: ConsolidationStatus) {
        *self.status.lock().unwrap() = Some(s);
    }

    /// P6-X81: give the fake frozen dust rows.
    fn set_dust(&self, rows: Vec<DustCoin>) {
        *self.dust_rows.lock().unwrap() = rows;
    }

    fn unfrozen(&self) -> Vec<(Txid, u32)> {
        self.unfrozen.lock().unwrap().clone()
    }

    /// P6-X81: each plan's `include_dust` (in call order).
    fn include_dust_plans(&self) -> Vec<bool> {
        self.dust_plans.lock().unwrap().clone()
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
        if threshold >= 1_000 * COIN {
            // P6-X35: the owner's live plan (11-26): 500 coins, one
            // transaction, nothing left out.
            return ConsolidationPlan {
                id: Some(PlanId(id)),
                threshold_sats: threshold,
                destination: dest.unwrap_or_else(|| addr(FIRST)),
                destination_label: label,
                fee_rate_sats_per_vb: rate.unwrap_or(1),
                coins: 500,
                total_in_sats: 45_640_000_623_425,
                total_fee_sats: 74_046,
                rounds: vec![ConsolidationRound {
                    txs: 1,
                    inputs: 500,
                    fee_sats: 74_046,
                }],
                result_coins: 1,
                skipped_uneconomic: 0,
                skipped_unconfirmed: 0,
                left_for_next_run: 0,
                remaining_under_threshold: 0,
                empty: None,
            };
        }
        let big = threshold >= 200 * COIN;
        let two = self.two_rounds.load(Ordering::SeqCst);
        let rounds = if two {
            vec![(5, 300_000), (1, 60_000)]
        } else if big {
            vec![(5, 360_000)]
        } else {
            vec![(3, 210_000)]
        };
        let coins = if big { 2_431 } else { 812 };
        ConsolidationPlan {
            id: Some(PlanId(id)),
            threshold_sats: threshold,
            destination: dest.unwrap_or_else(|| addr(FIRST)),
            destination_label: label,
            fee_rate_sats_per_vb: rate.unwrap_or(2),
            coins,
            total_in_sats: if big { 123_450_000_000 } else { 4_060_000_000 },
            total_fee_sats: if big { 360_000 } else { 210_000 },
            // Round 1 spends the coins; a later round, the outputs of the
            // round before it.
            rounds: rounds
                .into_iter()
                .scan(coins, |inputs, (txs, fee_sats)| {
                    let r = ConsolidationRound {
                        txs,
                        inputs: *inputs,
                        fee_sats,
                    };
                    *inputs = txs;
                    Some(r)
                })
                .collect(),
            // Round 2 combines round 1's outputs into one.
            result_coins: match (two, big) {
                (true, _) => 1,
                (false, true) => 5,
                (false, false) => 3,
            },
            skipped_uneconomic: if big { 12 } else { 4 },
            skipped_unconfirmed: self.unconfirmed.load(Ordering::SeqCst),
            left_for_next_run: self.left.load(Ordering::SeqCst),
            remaining_under_threshold: self.under.load(Ordering::SeqCst),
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
        include_dust: bool,
        done: ToolsDone<ConsolidationPlan>,
    ) {
        self.plans
            .lock()
            .unwrap()
            .push((threshold_sats, destination.clone(), fee_rate));
        // P6-X81: the toggle's state, in call order.
        self.dust_plans.lock().unwrap().push(include_dust);
        if let Some(e) = self.plan_err.lock().unwrap().clone() {
            done(Err(e));
            return;
        }
        done(Ok(self.make_plan(threshold_sats, destination, fee_rate)));
    }

    fn confirm(&self, plan: PlanId, proof: ConsolidationProof, done: ToolsDone<RunId>) {
        // P6-V47: which box the sheet read (the proof's kind) and what was
        // typed in it (test values only; "" for the row).
        self.kinds.lock().unwrap().push(format!("{proof:?}"));
        let typed = match &proof {
            ConsolidationProof::Unlocked => String::new(),
            ConsolidationProof::Code(s) | ConsolidationProof::Password(s) => s.as_str().to_owned(),
        };
        self.confirms.lock().unwrap().push((plan, typed));
        if self.hold_confirm.load(Ordering::SeqCst) {
            *self.held.lock().unwrap() = Some(done);
            return;
        }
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
        let err = self.addresses_err.lock().unwrap().clone();
        done(err.map_or_else(|| Ok(self.rows.clone()), Err));
    }

    fn unused_address(&self, done: ToolsDone<Address>) {
        self.unused_calls.fetch_add(1, Ordering::SeqCst);
        let err = self.unused_err.lock().unwrap().clone();
        done(err.map_or_else(|| Ok(addr(UNUSED)), Err));
    }

    // P6-X81: the Dust list.

    fn list_dust(&self, done: ToolsDone<Vec<DustCoin>>) {
        done(Ok(self.dust_rows.lock().unwrap().clone()));
    }

    fn unfreeze(&self, txid: Txid, vout: u32, done: ToolsDone<()>) {
        self.unfrozen.lock().unwrap().push((txid, vout));
        // The row leaves the list (Core unfreezes the coin).
        let mut rows = self.dust_rows.lock().unwrap();
        rows.retain(|c| (c.txid, c.vout) != (txid, vout));
        done(Ok(()));
    }

    fn now_unix(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// P6-X81: one frozen-dust row (a `tag`-keyed outpoint, `amount_sat` sats).
fn dust_coin(tag: u8, vout: u32, address: &str, amount_sat: u64, status: TxStatus) -> DustCoin {
    DustCoin {
        txid: Txid::of(&[tag, vout as u8]),
        vout,
        address: address.to_owned(),
        amount_sat,
        status,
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
            // P6-X61: each refused or unsent transaction's 600 inputs (the
            // end texts name them only when some are known unchanged).
            coins_unchanged: 600 * n(&|s| matches!(s, S::NotAccepted | S::NotSent)),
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

/// P6-X169 (the owner, 12-02): maximized, the Tools column stays at the
/// left like every other screen (the Flickable centred it: a sized child
/// with no x).
#[test]
fn x169_tools_stays_left_in_a_wide_window() {
    let (app, _vm, _fake) = setup();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1920.0,
            height: 1040.0,
        }));
    open_tools(&app);
    let id = |id: &str| {
        ElementHandle::find_by_element_id(app.as_ref(), id)
            .next()
            .unwrap_or_else(|| panic!("no {id}"))
    };
    let (flick, col) = (id("ToolsScreen::tools-flick"), id("ToolsScreen::tools-col"));
    assert!(
        col.size().width < flick.size().width - 100.0,
        "the column is capped below the window's width"
    );
    let dx = col.absolute_position().x - flick.absolute_position().x;
    assert!(
        dx.abs() < 0.5,
        "the Tools column starts at the left ({dx:.1} px in)"
    );
}

/// 039 GUI list: the Tools route — the rail's row opens the card with its
/// sentence, the 200 RTM default, "Your first address", the Send form's fee
/// chips and the primary button; the page plans once on entry with Core's
/// defaults. Red: without the rail row (nav-rail.slint) the row is missing.
#[test]
fn the_tools_rail_row_opens_the_input_consolidation_card() {
    let (app, vm, fake) = setup();
    open_tools(&app);
    assert_eq!(vm.lock().unwrap().route(), Screen::Tools);
    assert!(says(&app, "Input Consolidation"), "the card's title");
    assert!(says(&app, SENTENCE), "039's sentence");
    let field = get(
        &app,
        "Combine inputs smaller than",
        AccessibleRole::TextInput,
    );
    assert_eq!(field.accessible_value().unwrap_or_default(), "200");
    let dest = get(
        &app,
        "Send the combined inputs to",
        AccessibleRole::Combobox,
    );
    assert_eq!(
        dest.accessible_value().unwrap_or_default(),
        format!("Your first address · {}", short(FIRST)),
        "P6-X35: the plan says which address it is"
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
        "Combine inputs smaller than",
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
        &get(
            &app,
            "Send the combined inputs to",
            AccessibleRole::Combobox,
        ),
    );
    tick(1);
    let savings = format!("Savings · {}", short(SAVINGS));
    for row in [
        format!("Your first address · {}", short(FIRST)),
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
    let dest = get(
        &app,
        "Send the combined inputs to",
        AccessibleRole::Combobox,
    );
    assert_eq!(dest.accessible_value().unwrap_or_default(), savings);
    assert_eq!(fake.plans().last().unwrap().1, Some(addr(SAVINGS)));

    press(&app, "Unused address");
    tick(5);
    let want = format!("Unused address · {}", short(UNUSED));
    let dest = get(
        &app,
        "Send the combined inputs to",
        AccessibleRole::Combobox,
    );
    assert_eq!(dest.accessible_value().unwrap_or_default(), want);
    let plans = fake.plans().len();
    assert_eq!(fake.plans().last().unwrap().1, Some(addr(UNUSED)));

    press(&app, "Unused address");
    tick(5);
    assert_eq!(fake.unused_calls.load(Ordering::SeqCst), 2);
    let dest = get(
        &app,
        "Send the combined inputs to",
        AccessibleRole::Combobox,
    );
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

/// P6-X35 (the owner, 11-26: "500 coins -> 456k doesn't make sense, maybe 500
/// inputs -> X coins"): the summary is one plain statement of what the plan
/// does, every number from Core's plan — one transaction (his live plan:
/// the exact input count, under his threshold), several transactions
/// ("repeatedly in 6 transactions", with no block count: C1), and inputs
/// worth less than their fee. Red on base: "2,431 coins · 1,234.5 RTM → 5 transactions
/// · about 5 coins · …"; red on the first round of this card: "about 486
/// inputs … spread over 1 block" (the round count named as blocks).
#[test]
fn the_summary_says_what_the_plan_does_in_plain_words() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    let summary = || app.global::<Tools>().get_summary().to_string();
    assert!(
        says(&app, SUMMARY_200),
        "worth less than the fee: {:?}",
        summary()
    );

    let field = get(
        &app,
        "Combine inputs smaller than",
        AccessibleRole::TextInput,
    );
    type_into(app.as_ref(), &field, "1500");
    tick(6);
    assert_eq!(fake.plans().last().unwrap().0, 1_500 * COIN);
    assert!(says(&app, SUMMARY_1500), "one transaction: {:?}", summary());

    fake.two_rounds.store(true, Ordering::SeqCst);
    type_into(app.as_ref(), &field, "200");
    tick(6);
    assert!(says(&app, SUMMARY_ROUNDS), "two rounds: {:?}", summary());
}

/// P6-X35 (review): a plan that lands for another destination does not
/// change what "Your first address" is. Pick Savings (its plan lands), then
/// row 0 again: the row and the box still name the address Core's first
/// plan paid. Red: with the `Destination::First` guard off `apply_plan`,
/// row 0 reads "Your first address · RASnNh…ZLSMW9".
#[test]
fn another_destinations_plan_does_not_rename_the_first_address() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    let first = format!("Your first address · {}", short(FIRST));
    let savings = format!("Savings · {}", short(SAVINGS));
    let dest = || {
        get(
            &app,
            "Send the combined inputs to",
            AccessibleRole::Combobox,
        )
    };
    let value = || dest().accessible_value().unwrap_or_default().to_string();
    click(app.as_ref(), &dest());
    tick(1);
    click(app.as_ref(), &get(&app, &savings, AccessibleRole::ListItem));
    tick(6);
    assert_eq!(value(), savings);
    assert_eq!(fake.plans().last().unwrap().1, Some(addr(SAVINGS)));
    assert!(says(&app, SUMMARY_200), "the Savings plan landed");

    click(app.as_ref(), &dest());
    tick(1);
    assert!(
        shown(&app, &first, AccessibleRole::ListItem).is_some(),
        "row 0 still names RM8DtK…Qg5UFh"
    );
    click(app.as_ref(), &get(&app, &first, AccessibleRole::ListItem));
    tick(1);
    assert_eq!(value(), first, "before the new plan lands");
    tick(6);
    assert_eq!(value(), first);
    assert_eq!(fake.plans().last().unwrap().1, None);
}

/// P6-X35 (review): "Unused address" in the box is two lines, the kind over
/// the short address, and the review sheet's "To" names it the same way
/// over the full address. Red: without the `Destination::Unused` arm of the
/// review label the sheet has no "Unused address" line.
#[test]
fn the_unused_address_box_and_review_name_it() {
    let (app, _vm, _fake) = setup();
    open_tools(&app);
    press(&app, "Unused address");
    tick(6);
    let g = app.global::<Tools>();
    assert_eq!(g.get_destination_title(), "Unused address");
    assert_eq!(g.get_destination_short().as_str(), short(UNUSED));
    assert_eq!(short(UNUSED), "R9vME8…HW4Ubu");

    press(&app, "Input Consolidation");
    tick(1);
    assert!(says(&app, "Review input consolidation"));
    assert!(
        shown(&app, "Unused address", AccessibleRole::Text).is_some(),
        "the line under \"To\""
    );
    assert!(shown(&app, UNUSED, AccessibleRole::Text).is_some());
}

/// P6-X35 (review): an own address with no label shows itself — the box is
/// the short address alone (no second line), and the review sheet's "To"
/// has the full address with no label or kind line over it. Red: a kind
/// line for every destination ("Your first address" as the fallback of the
/// review label) names a used address the wallet's first.
#[test]
fn an_unlabelled_own_destination_shows_the_address_alone() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    let dest = || {
        get(
            &app,
            "Send the combined inputs to",
            AccessibleRole::Combobox,
        )
    };
    click(app.as_ref(), &dest());
    tick(1);
    click(
        app.as_ref(),
        &get(&app, &short(USED), AccessibleRole::ListItem),
    );
    tick(6);
    assert_eq!(fake.plans().last().unwrap().1, Some(addr(USED)));
    let g = app.global::<Tools>();
    assert_eq!(g.get_destination_title().as_str(), short(USED));
    assert_eq!(g.get_destination_short(), "", "no second line");
    assert_eq!(
        dest().accessible_value().unwrap_or_default().as_str(),
        short(USED)
    );

    press(&app, "Input Consolidation");
    tick(1);
    assert!(shown(&app, USED, AccessibleRole::Text).is_some());
    assert_eq!(g.get_review_label(), "", "no label line");
    for kind in ["Your first address", "Unused address"] {
        assert!(
            shown(&app, kind, AccessibleRole::Text).is_none(),
            "no {kind:?} line"
        );
    }
}

/// P6-X35 (the owner: "it was unclear what address it was going to output to
/// ... it should show the first 6 digits .... last 6"): the destination box
/// names the address and shows it short, for "Your first address" (the
/// address Core's plan pays) and for an address-book entry; the list's rows
/// read the same. Red on base: the box read "Your first address" alone, and
/// rows kept eight and eight characters.
#[test]
fn the_destination_box_shows_which_address_it_is() {
    let (app, _vm, _fake) = setup();
    open_tools(&app);
    assert_eq!(short(FIRST), "RM8DtK…Qg5UFh");
    let first = format!("Your first address · {}", short(FIRST));
    let value = || {
        get(
            &app,
            "Send the combined inputs to",
            AccessibleRole::Combobox,
        )
        .accessible_value()
        .unwrap_or_default()
        .to_string()
    };
    assert_eq!(value(), first);

    click(
        app.as_ref(),
        &get(
            &app,
            "Send the combined inputs to",
            AccessibleRole::Combobox,
        ),
    );
    tick(1);
    assert!(
        shown(&app, &first, AccessibleRole::ListItem).is_some(),
        "row 0 says it too"
    );
    let savings = format!("Savings · {}", short(SAVINGS));
    assert_eq!(savings, "Savings · RASnNh…ZLSMW9");
    click(app.as_ref(), &get(&app, &savings, AccessibleRole::ListItem));
    tick(5);
    assert_eq!(value(), savings, "the address-book label and the address");
}

/// P6-X35: the review sheet's "To" block has no blank gap. With no label,
/// the line under "To" names the destination's kind ("Your first
/// address"), the full address follows straight under it, and a tall
/// panel's spare height goes below the content, not between its lines. Red
/// on base: the spare height spread over the sheet's texts (a tall gap
/// under "To"), and no kind line.
#[test]
fn the_review_to_block_has_no_blank_gap() {
    let (app, _vm, _fake) = setup();
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    let gap = |upper: &ElementHandle, lower: &ElementHandle| {
        lower.absolute_position().y - (upper.absolute_position().y + upper.size().height)
    };
    let fee = shown_any(&app, "Total fee 0.0036 RTM").expect("the fee row");
    let address = get(&app, FIRST, AccessibleRole::Text);
    // "To" and the kind line between them: two text lines, three spacings.
    let span = gap(&fee, &address);
    assert!(
        span <= 72.0,
        "a blank gap between the fee and the address: {span} px"
    );
    let kind = shown(&app, "Your first address", AccessibleRole::Text)
        .expect("the line under \"To\" names the destination's kind");
    let under = gap(&kind, &address);
    assert!(
        (0.0..=10.0).contains(&under),
        "the address straight under it: {under} px"
    );
}

/// P6-X17 round 2: "Unused address" refused because the wallet file changed
/// says so with Core's own sentence, in a toast that stays until dismissed,
/// and with no "Try again" line under the box; any other failure keeps that
/// line (and no toast). Red before: the "Try again" line and no toast.
#[test]
fn a_changed_wallet_file_on_unused_address_toasts_and_stays() {
    const TRY_AGAIN: &str = "Couldn't get an unused address. Try again";
    let (app, _vm, fake) = setup();
    open_tools(&app);

    *fake.unused_err.lock().unwrap() = Some(CoreError::WalletFileChanged);
    press(&app, "Unused address");
    tick(5);
    assert!(app.get_toast_visible(), "a toast");
    assert_eq!(
        app.get_toast_message().as_str(),
        CoreError::WalletFileChanged.to_string(),
        "Core's own sentence"
    );
    assert_eq!(app.get_toast_ticks(), i32::MAX, "sticky");
    assert!(!says(&app, TRY_AGAIN), "no \"Try again\" line");
    tick(30); // 6 s: past a short toast's 4 s
    assert!(app.get_toast_visible(), "it stays");

    // Another failure: the line, as before, and no toast of its own (the
    // sticky one is still the one shown).
    *fake.unused_err.lock().unwrap() = Some(CoreError::Other("database is locked".into()));
    press(&app, "Unused address");
    tick(5);
    assert!(says(&app, TRY_AGAIN), "the line");
    assert_eq!(
        app.get_toast_message().as_str(),
        CoreError::WalletFileChanged.to_string()
    );
    assert_eq!(fake.unused_calls.load(Ordering::SeqCst), 2);
}

/// P6-X17: when Core refuses the destination list because the wallet file
/// changed (P6-X05), the app says so with Core's own sentence, in a toast
/// that stays until dismissed; any other failure stays a log line. The rows
/// from before stay listed either way. Red before the card: no toast at all.
#[test]
fn a_changed_wallet_file_on_the_destination_list_toasts_and_stays() {
    let (app, _vm, fake) = setup();
    open_tools(&app);
    let toggle = || {
        click(
            app.as_ref(),
            &get(
                &app,
                "Send the combined inputs to",
                AccessibleRole::Combobox,
            ),
        );
        tick(1);
    };
    let listed = || shown(&app, &short(USED), AccessibleRole::ListItem).is_some();
    toggle();
    assert!(listed(), "the list");
    toggle(); // closed

    // Another failure: a log line only, as before.
    *fake.addresses_err.lock().unwrap() = Some(CoreError::Other("database is locked".into()));
    toggle();
    assert!(
        !app.get_toast_visible(),
        "no toast: {:?}",
        app.get_toast_message()
    );
    assert!(listed(), "the earlier rows stay");
    toggle();

    *fake.addresses_err.lock().unwrap() = Some(CoreError::WalletFileChanged);
    toggle();
    assert!(app.get_toast_visible(), "a toast");
    assert_eq!(
        app.get_toast_message().as_str(),
        CoreError::WalletFileChanged.to_string(),
        "Core's own sentence"
    );
    assert_eq!(app.get_toast_ticks(), i32::MAX, "sticky");
    assert!(listed(), "the earlier rows stay");
    tick(30); // 6 s: past a short toast's 4 s
    assert!(app.get_toast_visible(), "it stays");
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
        "Inputs 2,431 inputs",
        "Total in 1,234.5 RTM",
        // P6-X44: this run is round 1 (5 transactions, 0.003 RTM).
        "Transactions 5",
        "Total fee 0.003 RTM",
        FIRST,
        PRIVACY,
        "One run will not finish consolidation: some of the new outputs will still be under the threshold. After this run, wait for its transactions to confirm (usually 1 block), then run the consolidation tool again.",
        "Total leaving your wallet: 0.003 RTM (fees only)",
    ] {
        assert!(says(&app, line), "the sheet shows {line:?}");
    }
    // Round 2 is not part of the run: none of its numbers show.
    for gone in [
        "Transactions 6",
        "Total fee 0.0036 RTM",
        "Round 2: 1 transaction · fee 0.0006 RTM",
        "Total leaving your wallet: 0.0036 RTM (fees only)",
    ] {
        assert!(!says(&app, gone), "the sheet does not show {gone:?}");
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

/// P6-W31 (the focus join, V47's sheet): "Input Consolidation" (a real
/// click) opens the review sheet with the focus in its Password box, the
/// box Confirm needs (the focus stayed on the opener hidden under the
/// sheet before, and the next key dropped it).
#[test]
fn the_review_sheet_opens_with_the_focus_in_its_password_box() {
    let (app, _vm, _fake) = setup();
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    assert!(says(&app, "Review input consolidation"));
    let ring = crate::ui_focus::one_ring(&app, "the review sheet on opening");
    let password = get(&app, "Password", AccessibleRole::TextInput);
    assert!(
        ring.marks(&crate::ui_focus::Bx::of(&password)),
        "the sheet's Password box holds the focus (ring {ring:?})"
    );
}

/// P6-X54 (a1 T8b): the review sheet covers the page the way the export
/// sheet does: the page header (its Back) and the cards under it leave the
/// view and the Tab order, and the export card's button opens nothing over
/// the review. Red before: Back and "Export transactions…" stayed visible
/// under the opaque sheet, and Export opened its sheet on top.
#[test]
fn the_review_sheet_hides_the_page_and_keeps_export_shut() {
    const EXPORT: &str = "Export transactions…";
    let (app, vm, _fake) = setup();
    {
        // Unlocked (Export is off while locked).
        let mut v = vm.lock().unwrap();
        let _ = v.results_sender().send(VmResult::Unlock(Ok(())));
        let _ = v.pump_results();
        assert!(v.is_unlocked());
    }
    open_tools(&app);
    assert!(
        shown(&app, "Back", AccessibleRole::Button).is_some(),
        "the page header's Back shows"
    );
    assert!(shown(&app, EXPORT, AccessibleRole::Button).is_some());
    press(&app, "Input Consolidation");
    tick(1);
    assert!(says(&app, "Review input consolidation"));
    assert!(
        shown(&app, "Back", AccessibleRole::Button).is_none(),
        "the header's Back is hidden under the review sheet"
    );
    assert!(
        shown(&app, EXPORT, AccessibleRole::Button).is_none(),
        "the export card is hidden under the review sheet"
    );
    app.global::<rl_gui::ToolsExport>().invoke_open_pressed();
    tick(1);
    assert!(
        !vm.lock().unwrap().export().is_open() && !app.global::<rl_gui::ToolsExport>().get_open(),
        "Export opens no sheet over the review"
    );
    assert!(says(&app, "Review input consolidation"), "the review stays");
}

/// P6-X59 (rc.1 polish item 4, `tools-review-*-480x360`): at the 480x360
/// minimum the review sheet's rows are taller than the space above its
/// footer, so the kit scrollbar shows beside them (as tall as their
/// viewport); the sheet opens with its title in view below the top bar, and
/// a pointer scroll brings the last line (the privacy note) fully into view.
/// Red before: no bar — rc.1 scrolled the title and the Inputs / Total rows
/// out of view with nothing to say the sheet scrolls.
#[test]
fn the_review_sheet_shows_its_scrollbar_at_the_minimum_window() {
    let (app, _vm, _fake) = setup();
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    tick(2);
    let by_id = |id: &str| ElementHandle::find_by_element_id(app.as_ref(), id).next();
    let rect = |e: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, s.width, s.height)
    };
    let flick = by_id("ToolsScreen::review-flick").expect("the sheet's rows");
    let (_, fy, _, fh) = rect(&flick);
    let bar = by_id("ToolsScreen::review-bar").expect("the sheet's bar shows at 480x360");
    let (bx, by, bw, bh) = rect(&bar);
    assert!(
        (by - fy).abs() < 1.0 && (bh - fh).abs() < 1.0 && bh > 0.0,
        "the bar spans the rows' viewport (bar y {by:.1} h {bh:.1}, rows y {fy:.1} h {fh:.1})"
    );
    assert!(bx + bw <= 480.5, "the bar sits inside the window");
    let strip = by_id("App::topbar").expect("the top bar");
    let (_, sy, _, sh) = rect(&strip);
    let heading = get(&app, "Review input consolidation", AccessibleRole::Text);
    let (_, ty, _, th) = rect(&heading);
    assert!(
        ty >= sy + sh - 0.5 && ty >= fy - 0.5 && ty + th <= fy + fh + 0.5,
        "the title opens in view below the top bar (title y {ty:.1}, bar bottom {:.1}, rows {fy:.1}..{:.1})",
        sy + sh,
        fy + fh
    );
    let in_view = |label: &str| {
        shown_any(&app, label).is_some_and(|e| {
            let (_, y, _, h) = rect(&e);
            y >= fy - 0.5 && y + h <= fy + fh + 0.5
        })
    };
    assert!(!in_view(PRIVACY), "the privacy note starts below the fold");
    for _ in 0..30 {
        if in_view(PRIVACY) {
            break;
        }
        flick.scroll(0.0, -120.0);
        mock_elapsed_time(Duration::from_millis(250));
    }
    assert!(
        in_view(PRIVACY),
        "a pointer scroll brings the privacy note into view"
    );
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
        "The inputs changed since this plan was made. Nothing was sent. Review it again"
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
        let label = format!("{word}, {}", txid(i));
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
        "Stopped: 1 of 3 transactions went out. The rest were not sent; their inputs are unchanged"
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
            "The run stopped: 2 of 5 transactions went out. The rest were not sent; their inputs are unchanged",
        ),
        (
            partial,
            "4 of 5 combined; 1 transaction was not accepted: its 600 inputs are unchanged",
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

/// P6-W36 (X06 notes, spec §2.4): a run that ended on Core's fee refusal
/// (`fee_too_low`) offers "Plan again at Priority", which plans afresh at
/// 2 sat/vB; the same end without the refusal offers only Done. Red: a
/// `priority_offered` that does not read `fee_too_low` offers it after
/// both ends (or after neither).
#[test]
fn a_fee_refusal_offers_plan_again_at_priority() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    let failed = || {
        status(
            1,
            &[(1, S::Sent), (1, S::NotSent), (1, S::NotSent)],
            Some(ConsolidationEnd::Failed),
            None,
        )
    };
    open_tools(&app);
    fake.set_status(failed());
    confirm_with(&app, "pw-test");
    assert!(
        shown(&app, "Done", AccessibleRole::Button).is_some(),
        "the run ended"
    );
    assert!(
        shown(&app, "Plan again at Priority", AccessibleRole::Button).is_none(),
        "no fee refusal: no Priority offer"
    );
    press(&app, "Done");
    tick(3);

    let mut refused = failed();
    refused.progress.fee_too_low = true;
    fake.set_status(refused);
    confirm_with(&app, "pw-test");
    let planned = fake.plans().len();
    press(&app, "Plan again at Priority");
    tick(3);
    assert!(says(&app, "Input Consolidation"), "back to the form");
    assert_eq!(fake.plans().len(), planned + 1, "a fresh plan");
    assert_eq!(
        fake.plans().last().map(|p| p.2),
        Some(Some(2)),
        "at Priority (2 sat/vB)"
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

/// The owner's words (11-26), as the CLI prints them.
const RUN_AGAIN: &str = "Warning: Some outputs were below your chosen consolidation threshold. If you want to complete consolidation, you must wait for these transactions to confirm (usually 1 block) and then run the consolidation process again.";

/// P6-X44 (one round per run): the plan had two rounds and the run sent
/// every transaction of round 1, so a notice says, in the owner's words, that
/// a second run is needed. It works by keyboard: its OK button holds the
/// focus when it shows, Enter closes it, Escape closes it, and a click on OK
/// closes it; the run's own end text stays behind it. Red: no notice at all
/// (the base waited for a block and sent round 2 itself).
#[test]
fn a_two_round_plans_run_ends_with_the_run_again_notice() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.two_rounds.store(true, Ordering::SeqCst);
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    open_tools(&app);
    let end = "5 transactions sent. They appear in Activity as transfers to yourself.";
    for close in ["Enter", "Escape", "click"] {
        assert!(!says(&app, RUN_AGAIN), "{close}: no notice before the run");
        confirm_with(&app, "pw-test");
        tick(1);
        assert!(
            shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
            "{close}: the notice shows after the run (title {:?})",
            title(&app)
        );
        assert!(
            shown(&app, "OK", AccessibleRole::Button).is_some(),
            "{close}: the notice has an OK button"
        );
        assert!(
            app.get_run_notice_ok_focused(),
            "{close}: OK holds the keyboard focus"
        );
        match close {
            "Enter" => press_key(app.as_ref(), Key::Return),
            "Escape" => press_key(app.as_ref(), Key::Escape),
            _ => press(&app, "OK"),
        }
        tick(1);
        assert!(!says(&app, RUN_AGAIN), "{close} closes the notice");
        assert!(
            !app.get_run_notice_ok_focused(),
            "{close}: the focus left OK"
        );
        assert!(says(&app, end), "{close}: the end text stays");
        // Escape closed the notice only: the page did not go back.
        assert!(
            shown(&app, "Done", AccessibleRole::Button).is_some(),
            "{close}: the progress view stays"
        );
        press(&app, "Done");
        tick(3);
    }
}

/// P6-X44: no notice when the plan had one round, and none when a two-round
/// plan's run sent nothing (Failed: no output is waiting for a block); a
/// two-round plan's run that was stopped or partly refused after sending
/// some shows it (C4). Red: a notice that ignores the plan's rounds or what
/// the run sent; red on the base for the Stopped and Partial ends (the base
/// showed it after Completed only).
#[test]
fn the_run_again_notice_follows_the_rounds_and_what_the_run_sent() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    open_tools(&app);
    // One round, everything sent.
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    confirm_with(&app, "pw-test");
    tick(1);
    assert!(
        says(&app, "Done"),
        "the run ended (title {:?})",
        title(&app)
    );
    assert!(!says(&app, RUN_AGAIN), "one round: no notice");
    press(&app, "Done");
    tick(3);

    // Two rounds: a stopped run and a partly refused one that sent some
    // show the notice (C4); a failed run (nothing sent) does not.
    fake.two_rounds.store(true, Ordering::SeqCst);
    let field = get(
        &app,
        "Combine inputs smaller than",
        AccessibleRole::TextInput,
    );
    type_into(app.as_ref(), &field, "200");
    tick(6);
    for (states, end, notice) in [
        (
            [S::Sent, S::Sent, S::NotSent, S::NotSent, S::NotSent],
            ConsolidationEnd::Stopped,
            true,
        ),
        (
            [S::Sent, S::Sent, S::Sent, S::Sent, S::NotAccepted],
            ConsolidationEnd::Partial,
            true,
        ),
        (
            [S::NotSent, S::NotSent, S::NotSent, S::NotSent, S::NotSent],
            ConsolidationEnd::Failed,
            false,
        ),
    ] {
        let txs: Vec<(u32, S)> = states.iter().map(|s| (1, *s)).collect();
        fake.set_status(status(1, &txs, Some(end), None));
        confirm_with(&app, "pw-test");
        tick(1);
        assert!(says(&app, "Done"), "{end:?}: the run ended");
        assert_eq!(
            shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
            notice,
            "{end:?}: the notice shows exactly when the run sent some"
        );
        if notice {
            assert!(app.get_run_notice_ok_focused(), "{end:?}: OK has the focus");
            press_key(app.as_ref(), Key::Return);
            tick(1);
            assert!(!says(&app, RUN_AGAIN), "{end:?}: Enter closes it");
        }
        press(&app, "Done");
        tick(3);
    }
}

/// P6-X44 C2: a run that ends while the wallet is locked keeps its notice
/// behind the lock screen — it neither shows there nor takes the focus from
/// the password field, and Escape does not close it — and shows it after
/// the unlock, with the focus on its OK button. Red on the base: the notice
/// covered the lock screen and held the focus.
#[test]
fn the_run_again_notice_waits_for_the_unlock() {
    let (app, vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.two_rounds.store(true, Ordering::SeqCst);
    open_tools(&app);
    fake.set_status(status(1, &[(1, S::Sent), (1, S::Queued)], None, None));
    confirm_with(&app, "pw-test");
    assert!(says(&app, "Sending 2 of 2…"), "{}", title(&app));
    lock_and_unlock(&app, &vm, || {
        // The user's focus is in the password field (Tab, as a user does:
        // the testing backend drops the VM's nested focus call, see
        // ui_lock.rs `tab_to_lock_field`).
        for _ in 0..4 {
            if app.get_lock_field_focused() {
                break;
            }
            press_key(app.as_ref(), Key::Tab);
        }
        assert!(
            app.get_lock_field_focused(),
            "the password field has the focus"
        );
        // The run ends behind the lock screen.
        fake.set_status(status(
            1,
            &[(1, S::Sent); 5],
            Some(ConsolidationEnd::Completed),
            None,
        ));
        tick(12);
        assert!(
            app.global::<Tools>().get_done_shown(),
            "the end landed while locked"
        );
        assert!(!says(&app, RUN_AGAIN), "no notice over the lock screen");
        assert!(!app.get_run_notice_ok_focused(), "OK has no focus");
        assert!(
            app.get_lock_field_focused(),
            "the focus stays in the password field"
        );
        press_key(app.as_ref(), Key::Escape);
        tick(1);
        assert_eq!(vm.lock().unwrap().route(), Screen::Lock);
    });
    tick(1);
    assert!(
        shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
        "the notice shows after the unlock"
    );
    assert!(app.get_run_notice_ok_focused(), "OK takes the focus");
    press_key(app.as_ref(), Key::Return);
    tick(1);
    assert!(!says(&app, RUN_AGAIN), "Enter closes it");
}

/// P6-X44 C5: a lock that lands while the confirm is in flight clears the
/// card's plan, yet the run's shape was taken at "Confirm and send", so the
/// notice still comes (after the unlock, C2). Red on the base: the confirm's
/// answer read the plan's rounds after the lock had dropped the plan, and
/// no notice ever showed.
#[test]
fn a_lock_during_the_confirm_keeps_the_run_again_notice() {
    let (app, vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.two_rounds.store(true, Ordering::SeqCst);
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    type_into(
        app.as_ref(),
        &get(&app, "Password", AccessibleRole::TextInput),
        "pw-test",
    );
    // The answer is queued, not applied yet: the lock lands first.
    press(&app, "Confirm and send");
    lock_and_unlock(&app, &vm, || {
        tick(6);
        assert!(
            app.global::<Tools>().get_done_shown(),
            "the run started and ended while locked"
        );
    });
    tick(1);
    assert!(
        shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
        "the notice still comes (title {:?})",
        title(&app)
    );
}

/// P6-X47b (the owner, 11-26 16:3x, P6-X44-d1 F4): a ONE-round plan that
/// counted inputs not confirmed yet (an earlier run's outputs still wait
/// for a block) ends with the notice too when its run sent something
/// (Completed, or partly refused); a Failed run (nothing sent) shows none,
/// and so does the same plan with none counted. Red: the notice keyed on the
/// plan's rounds alone.
#[test]
fn a_one_round_run_warns_while_the_plan_counted_unconfirmed_inputs() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.unconfirmed.store(3, Ordering::SeqCst);
    open_tools(&app);
    assert!(
        says(
            &app,
            &format!("{SUMMARY_200} 3 inputs are not confirmed yet.")
        ),
        "the plan counts them: {:?}",
        app.global::<Tools>().get_summary()
    );
    for (states, end, notice) in [
        ([S::Sent; 5], ConsolidationEnd::Completed, true),
        (
            [S::Sent, S::Sent, S::Sent, S::Sent, S::NotAccepted],
            ConsolidationEnd::Partial,
            true,
        ),
        ([S::NotSent; 5], ConsolidationEnd::Failed, false),
    ] {
        let txs: Vec<(u32, S)> = states.iter().map(|s| (1, *s)).collect();
        fake.set_status(status(1, &txs, Some(end), None));
        confirm_with(&app, "pw-test");
        tick(1);
        assert!(says(&app, "Done"), "{end:?}: the run ended");
        assert_eq!(
            shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
            notice,
            "{end:?}: the notice shows exactly when the run sent some"
        );
        if notice {
            press_key(app.as_ref(), Key::Return);
            tick(1);
            assert!(!says(&app, RUN_AGAIN), "{end:?}: Enter closes it");
        }
        press(&app, "Done");
        tick(3);
    }

    // The same one-round plan with nothing unconfirmed: no notice.
    fake.unconfirmed.store(0, Ordering::SeqCst);
    let field = get(
        &app,
        "Combine inputs smaller than",
        AccessibleRole::TextInput,
    );
    type_into(app.as_ref(), &field, "200");
    tick(6);
    assert!(
        says(&app, SUMMARY_200),
        "re-planned with none unconfirmed: {:?}",
        app.global::<Tools>().get_summary()
    );
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    confirm_with(&app, "pw-test");
    tick(1);
    assert!(says(&app, "Done"), "the run ended");
    assert!(!says(&app, RUN_AGAIN), "none unconfirmed: no notice");
}

/// P6-X47b: the unconfirmed count is taken at "Confirm and send" with the
/// rest of the run's shape (P6-X44 C5), so a lock that drops the plan while
/// the confirm is in flight keeps the notice of a one-round plan too. Red:
/// the count read from the plan after the lock had dropped it.
#[test]
fn a_lock_during_the_confirm_keeps_the_unconfirmed_count() {
    let (app, vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.unconfirmed.store(3, Ordering::SeqCst);
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    open_tools(&app);
    press(&app, "Input Consolidation");
    tick(1);
    type_into(
        app.as_ref(),
        &get(&app, "Password", AccessibleRole::TextInput),
        "pw-test",
    );
    press(&app, "Confirm and send");
    lock_and_unlock(&app, &vm, || {
        tick(6);
        assert!(
            app.global::<Tools>().get_done_shown(),
            "the run started and ended while locked"
        );
    });
    tick(1);
    assert!(
        shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
        "the notice still comes (title {:?})",
        title(&app)
    );
}

/// P6-X61 C1: after a one-round run, a lone unconfirmed input worth moving
/// is nothing to combine, so no notice; with this run's output still under
/// the threshold it makes two inputs for a next run, and the notice comes.
/// Red: the notice keyed on any unconfirmed count above zero.
#[test]
fn a_lone_unconfirmed_input_is_no_reason_to_run_again() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.unconfirmed.store(1, Ordering::SeqCst);
    open_tools(&app);
    assert!(
        says(
            &app,
            &format!("{SUMMARY_200} 1 input is not confirmed yet.")
        ),
        "the plan counts it: {:?}",
        app.global::<Tools>().get_summary()
    );
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    confirm_with(&app, "pw-test");
    tick(1);
    assert!(says(&app, "Done"), "the run ended");
    assert!(
        !says(&app, RUN_AGAIN),
        "a lone unconfirmed input: no notice"
    );
    press(&app, "Done");
    tick(3);

    // The same input and one output of this run under the threshold.
    fake.under.store(1, Ordering::SeqCst);
    let field = get(
        &app,
        "Combine inputs smaller than",
        AccessibleRole::TextInput,
    );
    type_into(app.as_ref(), &field, "200");
    tick(6);
    confirm_with(&app, "pw-test");
    tick(1);
    assert!(says(&app, "Done"), "the second run ended");
    assert!(
        shown(&app, RUN_AGAIN, AccessibleRole::Text).is_some(),
        "two inputs for a next run: the notice (title {:?})",
        title(&app)
    );
}

/// P6-X61 C2: a one-round plan capped at 100 transactions leaves inputs for
/// the next run; its end says so in the summary's words, with no "run
/// again" notice (those inputs are confirmed already). Red: the end said
/// nothing of them.
#[test]
fn inputs_left_past_the_cap_are_named_at_the_end() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    fake.left.store(2_500, Ordering::SeqCst);
    open_tools(&app);
    assert!(
        says(
            &app,
            &format!("{SUMMARY_200} 2,500 inputs are left for the next run.")
        ),
        "the plan counts them: {:?}",
        app.global::<Tools>().get_summary()
    );
    fake.set_status(status(
        1,
        &[(1, S::Sent); 5],
        Some(ConsolidationEnd::Completed),
        None,
    ));
    confirm_with(&app, "pw-test");
    tick(1);
    assert_eq!(
        title(&app),
        "5 transactions sent. They appear in Activity as transfers to yourself. 2,500 inputs are left for the next run."
    );
    assert!(!says(&app, RUN_AGAIN), "no wait is needed: no notice");
    press(&app, "Done");
    tick(3);

    // A partly refused run: the end's own words, then the same sentence.
    fake.set_status(status(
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
    ));
    confirm_with(&app, "pw-test");
    tick(1);
    assert_eq!(
        title(&app),
        "4 of 5 combined; 1 transaction was not accepted: its 600 inputs are unchanged. 2,500 inputs are left for the next run."
    );
}

/// P6-X61 (X53-d1 N1): a run whose one transaction was refused on a retry
/// (Core: not sent, no input known unchanged, the caution as the reason)
/// ends with no "unchanged" claim, and the reason line ends with the whole
/// caution sentence (the peer's part is capped instead). Red: "… The rest
/// were not sent; their inputs are unchanged", and the caution cut off.
#[test]
fn a_refused_retry_ends_without_an_unchanged_claim() {
    let (app, _vm, fake) = setup();
    use ConsolidationTxState as S;
    open_tools(&app);
    let mut st = status(1, &[(1, S::NotSent)], Some(ConsolidationEnd::Failed), None);
    st.progress.coins_unchanged = 0;
    let caution = format!(
        "{} (tx: txn-already-known). {}.",
        rl_core::broadcast::REFUSED_BY_TWO_PEERS,
        rl_core::broadcast::MAY_STILL_GO_THROUGH
    );
    st.last_reason = Some(caution);
    fake.set_status(st);
    confirm_with(&app, "pw-test");
    tick(1);
    assert_eq!(
        title(&app),
        "The run stopped: 0 of 1 transactions went out. The rest were not sent"
    );
    let reason = app.global::<Tools>().get_progress_reason().to_string();
    assert!(
        reason.starts_with(rl_core::broadcast::REFUSED_BY_TWO_PEERS)
            && reason.ends_with(&format!(" {}.", rl_core::broadcast::MAY_STILL_GO_THROUGH)),
        "the caution is the reason line, whole: {reason:?}"
    );
    assert!(says(&app, &reason), "the line is on screen");
}

/// P6-X61 (the owner, 11-27): while Core refuses to plan because the wallet
/// is still syncing, the card says to wait, "Input Consolidation" stays
/// disabled and no summary shows; the page asks again every 5 s, and once
/// Core plans the notice goes and the button is enabled. Red: the generic
/// "Couldn't plan" text, and no new plan until an input changed.
#[test]
fn the_card_waits_while_the_wallet_is_still_syncing() {
    let (app, _vm, fake) = setup();
    *fake.plan_err.lock().unwrap() = Some(CoreError::StillSyncing);
    open_tools(&app);
    assert!(
        says(
            &app,
            "The wallet is still syncing. Consolidation can start once it is synced"
        ),
        "the wait notice: {:?}",
        app.global::<Tools>().get_notice()
    );
    assert!(!enabled(&app, "Input Consolidation"), "nothing to start");
    assert_eq!(app.global::<Tools>().get_summary(), "");
    let asked = fake.plans().len();
    tick(26);
    assert_eq!(fake.plans().len(), asked + 1, "asked again after 5 s");
    assert!(says(
        &app,
        "The wallet is still syncing. Consolidation can start once it is synced"
    ));

    *fake.plan_err.lock().unwrap() = None;
    tick(26);
    assert!(
        says(&app, SUMMARY_200),
        "synced: the plan: {:?}",
        app.global::<Tools>().get_summary()
    );
    assert_eq!(app.global::<Tools>().get_notice(), "");
    assert!(enabled(&app, "Input Consolidation"));
    let planned = fake.plans().len();
    tick(30);
    assert_eq!(fake.plans().len(), planned, "no more asking once planned");
}

/// P6-X37 review missing case 2: at 0 decimal places (whole RTM wherever
/// amounts are browsed) the review sheet still shows the exact total in,
/// fee and total. The plan's amounts have 8 decimals, so the default 2
/// places would change them too: nothing rests on fixture luck. The pick is
/// set where the Settings chip sets it (`format::set_rtm_decimals`; this
/// app has no gui.toml to save it in): the chip itself is ui_decimals.rs's.
#[test]
fn the_review_sheet_stays_exact_at_0_decimal_places() {
    struct ResetDecimals;
    impl Drop for ResetDecimals {
        fn drop(&mut self) {
            rl_gui::vm::format::reset_rtm_decimals();
        }
    }
    let (app, _vm, _fake) = setup();
    let _reset = ResetDecimals;
    rl_gui::vm::format::set_rtm_decimals(0);
    open_tools(&app);
    let field = get(
        &app,
        "Combine inputs smaller than",
        AccessibleRole::TextInput,
    );
    type_into(app.as_ref(), &field, "1500");
    tick(6);
    assert!(
        says(&app, SUMMARY_1500),
        "the summary's fee stays exact too"
    );
    press(&app, "Input Consolidation");
    tick(1);
    for line in [
        "Total in 456,400.00623425 RTM",
        "Total fee 0.00074046 RTM",
        "Total leaving your wallet: 0.00074046 RTM (fees only)",
    ] {
        assert!(says(&app, line), "the sheet shows {line:?}");
    }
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
        1,
        &[(1, S::Sent), (1, S::Sent), (1, S::Queued)],
        None,
        None,
    ));
    open_tools(&app);
    confirm_with(&app, "pw-test");
    let close_btn = || {
        ElementHandle::find_by_element_id(app.as_ref(), "KitTitleBar::close-btn")
            .next()
            .expect("the title bar's close button")
    };
    let warning = "Some transactions have not been sent yet. Close anyway?";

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

/// P6-X54 (T8a): "pw-test" is short, so an unlock raises the sticky
/// weak-password toast. It floats over the sheets' footers, and a click on
/// it now closes it (the click goes no further): close it the way a user
/// would before pressing a button under it.
fn close_toast(app: &Rc<App>) {
    assert!(app.get_toast_visible(), "a toast shows");
    let msg = app.get_toast_message().to_string();
    click(app.as_ref(), &shown_any(app, &msg).expect("the toast chip"));
    tick(1);
    assert!(!app.get_toast_visible(), "the click closed the toast");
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
    close_toast(&app);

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
/// for); Back returns to the Send form. Red: without the too-large
/// `SendDraftFailed` result (`SendTooManyCoins` before P6-X47) the button
/// never shows.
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

// ---- P6-V47: the review sheet asks for what the Send sheet asks for ------

// ---- P6-X81b: the Dust section shows while there is frozen dust ----------

/// The Dust section on the Tools page (P6-X81): the frozen dust is listed
/// with its Unfreeze buttons; Unfreeze fires the door (and the row leaves
/// the list); the "Include dust in consolidation" toggle is off by default
/// and flips (the re-plan carries the new state). P6-X81b: "Sweep alone"
/// is gone (a coin of at most 148 sats can never pay the 192 sat a
/// one-coin sweep costs), and an open Dust screen stays until the user
/// leaves it — unfreezing the last coin empties the list but the section
/// stays.
#[test]
fn the_dust_section_unfreezes_the_frozen_coins_and_stays_open() {
    let (app, _vm, fake) = setup();
    // Two frozen dust coins: one confirmed, one unconfirmed.
    fake.set_dust(vec![
        dust_coin(0x51, 0, FIRST, 148, TxStatus::Confirmed),
        dust_coin(0x52, 3, FRESH, 90, TxStatus::Unconfirmed),
    ]);
    // A taller window keeps the Dust section (after export) above the fold.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 2600.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    open_tools(&app);

    // The section renders: the label, the intro, both rows (amount, full
    // address, status) and their Unfreeze buttons — and no "Sweep alone".
    assert!(says(&app, "Dust"), "the section's label");
    assert!(
        says(
            &app,
            "Coins too small to move economically are frozen when they arrive. \
             Unfreeze one to spend it with your other coins."
        ),
        "the new intro"
    );
    assert!(
        !says(&app, "No frozen dust"),
        "the rows replace the empty line"
    );
    for (amount, address, status) in [
        ("0.00000148 RTM", FIRST, "Confirmed"),
        ("0.0000009 RTM", FRESH, "Unconfirmed"),
    ] {
        assert!(says(&app, amount), "the row's amount ({amount})");
        assert!(says(&app, address), "the row's full address");
        assert!(says(&app, status), "the row's status");
    }
    assert!(!says(&app, "Sweep alone"), "Sweep alone is gone (P6-X81b)");
    assert_eq!(
        fake.include_dust_plans(),
        vec![false],
        "the entry plan went out without the dust"
    );

    // The toggle is off by default; flipping it re-plans with the new state.
    let toggle = |app: &App| get(app, "Include dust in consolidation", AccessibleRole::Switch);
    assert_eq!(
        toggle(&app).accessible_checked(),
        Some(false),
        "off by default"
    );
    click(app.as_ref(), &toggle(&app));
    tick(1);
    assert_eq!(
        toggle(&app).accessible_checked(),
        Some(true),
        "the toggle flipped on"
    );
    assert_eq!(
        fake.include_dust_plans(),
        vec![false, true],
        "the re-plan carries the new state"
    );

    // Unfreeze the first row: the door got its outpoint; the list refreshes
    // and the row is gone (one row left, still not empty).
    press(&app, "Unfreeze");
    tick(1);
    assert_eq!(
        fake.unfrozen(),
        vec![(Txid::of(&[0x51, 0]), 0)],
        "the door got the row's outpoint"
    );
    assert!(!says(&app, FIRST), "the unfrozen row left the list");
    assert!(says(&app, FRESH), "the other row stayed");

    // Unfreeze the last row: the list empties ("No frozen dust") but the
    // section stays open — it is shown until the user leaves the page
    // (P6-X81b).
    press(&app, "Unfreeze");
    tick(1);
    assert_eq!(
        fake.unfrozen(),
        vec![(Txid::of(&[0x51, 0]), 0), (Txid::of(&[0x52, 3]), 3)],
        "both presses reached the door"
    );
    assert!(says(&app, "No frozen dust"), "the empty line is back");
    assert!(
        says(&app, "Dust"),
        "the section stays open over its last unfreeze"
    );
}

/// P6-X81b: while the wallet has no frozen dust (the count read when Tools
/// opens — the same source the Dust list uses, no polling), the Tools page
/// has no Dust entry at all.
#[test]
fn the_tools_page_has_no_dust_entry_while_there_is_no_frozen_dust() {
    let (app, _vm, _fake) = setup();
    open_tools(&app);
    assert!(!says(&app, "Dust"), "no section while there is no dust");
    assert!(
        !says(&app, "Include dust in consolidation"),
        "nor its toggle"
    );
    assert!(!says(&app, "No frozen dust"), "nor the empty line");
}

/// P6-X81b: one frozen dust coin — the Tools page shows the Dust entry and
/// the screen opens with the coin listed (amount, full address, status).
#[test]
fn one_frozen_dust_coin_shows_the_dust_entry_and_opens_the_screen() {
    let (app, _vm, fake) = setup();
    fake.set_dust(vec![dust_coin(0x53, 1, FRESH, 148, TxStatus::Confirmed)]);
    // A taller window keeps the Dust section (after export) above the fold.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 2600.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    open_tools(&app);
    assert!(says(&app, "Dust"), "the section's label");
    assert!(
        !says(&app, "No frozen dust"),
        "the row replaces the empty line"
    );
    assert!(says(&app, "0.00000148 RTM"), "the row's amount");
    assert!(says(&app, FRESH), "the row's full address");
    assert!(says(&app, "Confirmed"), "the row's status");
}

/// P6-V47: the consolidation review sheet takes the two-step code the way
/// the Send review sheet does (P6-V19b). Its mode comes from Core's lock
/// status only, read through the Send review door (`wire_send` binds it):
/// the window open (or "Ask again before sending" off) — no box, the row
/// "Unlocked m:ss · Lock now"; the window shut — the code box (two-step on)
/// or the password box (off). The fake review door answers `lock_status`
/// at once with the status the test sets; the fake Tools door records which
/// box the sheet read (the proof's kind) and what was typed.
///
/// The production door is checked against a real node-less `Core` (no
/// coins, so no real plan): the code (or, with two-step off, the password)
/// opens the 5-minute window, then the unknown plan comes back
/// `UnknownDraft`. What only a regtest e2e (and the owner's live run) can
/// prove: a real plan signed inside the window the code opened.
mod two_step_sheet {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rl_core::api::{CoreConfig, CreateWallet, LockStatus};
    use rl_core::driver::LiveDriver;
    use rl_gui::core_handle::CoreHandle;
    use rl_gui::vm::send::{ReviewVm, SendVm};
    use rl_gui::vm::tools::CoreToolsDoor;

    use crate::core_guard::StopOnDrop;

    /// Test values only (never a real secret).
    const PW: &str = "Kp4!zW9#mQ2x";
    const WRONG_PW: &str = "Hb5!xN7#cJ4e";
    const CODE: &str = "123456";
    const SHEET: &str = "Review input consolidation";

    /// The Send review door, reduced to what the Tools sheet uses: Core's
    /// lock status (answered at once; the reads are counted).
    struct StatusDoor {
        status: Mutex<LockStatus>,
        reads: AtomicU32,
    }

    impl StatusDoor {
        fn set(&self, st: LockStatus) {
            *self.status.lock().unwrap() = st;
        }
    }

    impl ReviewDoor for StatusDoor {
        fn draft_send(
            &self,
            _req: SendRequest,
            _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
        ) {
        }
        fn draft_asset_send(
            &self,
            _req: AssetSendRequest,
            _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
        ) {
        }
        fn confirm(
            &self,
            _id: DraftId,
            _password: SecretString,
            _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
        ) {
        }
        fn lock_status(
            &self,
            on_done: Box<dyn FnOnce(Result<LockStatus, CoreError>) + Send + 'static>,
        ) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let st = *self.status.lock().unwrap();
            on_done(Ok(st));
        }
    }

    /// Core's status for an unlocked wallet.
    fn lock_st(second_factor: bool, ask_again: bool, window_secs: Option<u32>) -> LockStatus {
        LockStatus {
            exists: true,
            unlocked: true,
            second_factor,
            ask_again,
            spend_secs_left: window_secs,
            ..LockStatus::default()
        }
    }

    /// The Send VMs `wire_send` hands back (kept for the test's length).
    type Wired = (Arc<Mutex<SendVm>>, Arc<Mutex<ReviewVm>>);
    /// The app, its VM, the fake Tools door, the status door, the Send VMs.
    type Wiring = (Rc<App>, Rc<Mutex<AppVm>>, Arc<Fake>, Arc<StatusDoor>, Wired);

    /// The production wiring (`wire`, then `wire_send` with the status
    /// door) on an unlocked wallet at Home.
    fn window_setup(st: LockStatus) -> Wiring {
        let (app, vm, fake) = setup();
        let door = Arc::new(StatusDoor {
            status: Mutex::new(st),
            reads: AtomicU32::new(0),
        });
        let door_dyn: Arc<dyn ReviewDoor> = door.clone();
        let wired = vm::wire_send(&app, Chain::Mainnet, door_dyn, Some(&vm));
        {
            let mut v = vm.lock().unwrap();
            let _ = v.results_sender().send(VmResult::Unlock(Ok(())));
            let _ = v.pump_results();
        }
        tick(1);
        assert!(vm.lock().unwrap().is_unlocked(), "unlocked");
        (app, vm, fake, door, wired)
    }

    /// Which boxes the sheet shows: (password, code, the row's "Lock now").
    fn boxes(app: &App) -> (bool, bool, bool) {
        (
            shown(app, "Password", AccessibleRole::TextInput).is_some(),
            shown(app, "Code", AccessibleRole::TextInput).is_some(),
            shown(app, "Lock now", AccessibleRole::Button).is_some(),
        )
    }

    /// The row's text ("Unlocked 3:10"), if it shows.
    fn row_text(app: &App) -> Option<String> {
        app.root_element()
            .query_descendants()
            .match_predicate(|e| {
                e.accessible_role() == Some(AccessibleRole::Text)
                    && e.accessible_label()
                        .is_some_and(|l| l.as_str().starts_with("Unlocked"))
            })
            .find_first()
            .and_then(|e| e.accessible_label())
            .map(|l| l.to_string())
    }

    /// The Tools page, then "Input Consolidation" (the status read lands).
    fn open_sheet(app: &Rc<App>) {
        open_tools(app);
        press(app, "Input Consolidation");
        tick(2);
        assert!(says(app, SHEET), "the review sheet opened");
    }

    fn type_code(app: &Rc<App>, code: &str) {
        type_into(
            app.as_ref(),
            &get(app, "Code", AccessibleRole::TextInput),
            code,
        );
    }

    fn kinds(fake: &Fake) -> Vec<String> {
        fake.kinds.lock().unwrap().clone()
    }

    /// Two-step on and the window shut: the code box (the Send sheet's box),
    /// no password box; a right code goes to Core's code path with the plan
    /// and the run starts. Red: a sheet that never leaves the password mode
    /// (the pre-V47 sheet) has no "Code" box.
    #[test]
    fn two_step_window_shut_asks_for_the_code_and_a_right_code_consolidates() {
        let (app, _vm, fake, door, _w) = window_setup(lock_st(true, true, None));
        use ConsolidationTxState as S;
        fake.set_status(status(1, &[(1, S::Queued); 5], None, None));
        open_tools(&app);
        let reads = door.reads.load(Ordering::SeqCst);
        press(&app, "Input Consolidation");
        tick(2);
        assert!(says(&app, SHEET), "the review sheet opened");
        assert!(
            door.reads.load(Ordering::SeqCst) > reads,
            "opening the sheet reads Core's lock status"
        );
        assert_eq!(boxes(&app), (false, true, false), "the code box only");
        assert!(
            !enabled(&app, "Confirm and send"),
            "an empty code box: Confirm waits"
        );

        type_code(&app, CODE);
        assert!(enabled(&app, "Confirm and send"));
        press(&app, "Confirm and send");
        tick(3);
        assert_eq!(kinds(&fake), ["Code"], "the code path, not the password");
        let confirms = fake.confirms.lock().unwrap().clone();
        assert_eq!(confirms.len(), 1);
        assert_eq!(confirms[0].1, CODE, "the typed code went to Core");
        assert!(
            app.global::<Tools>().get_code().is_empty(),
            "the box is empty"
        );
        assert!(!says(&app, SHEET), "the sheet closed");
        assert_eq!(title(&app), "Sending 1 of 5…");
    }

    /// A wrong code, a code wait and a wrong clock keep the sheet, the plan
    /// and the code box, each with the Send sheet's typed message (never
    /// the raw error); the next right code confirms the SAME plan. Red:
    /// without the `keeps_sheet_open` arm these refusals close the sheet
    /// and re-plan.
    #[test]
    fn a_wrong_code_keeps_the_sheet_and_the_plan() {
        let (app, _vm, fake, _door, _w) = window_setup(lock_st(true, true, None));
        fake.confirm_answers.lock().unwrap().extend([
            Err(CoreError::SecondFactorWrong),
            Err(CoreError::SecondFactorWait { seconds: 12 }),
            Err(CoreError::ClockOff),
            Ok(RunId(3)),
        ]);
        open_sheet(&app);
        for said in [
            "That code is not right. Try again.",
            "Wait 12 seconds, then enter a new code.",
            "Check this computer's date and time.",
        ] {
            type_code(&app, "654321");
            press(&app, "Confirm and send");
            tick(3);
            assert!(says(&app, SHEET), "the sheet stays ({said})");
            assert!(says(&app, said), "the message {said:?}");
            assert_eq!(boxes(&app), (false, true, false), "still the code box");
            assert!(
                app.global::<Tools>().get_code().is_empty(),
                "the box is empty"
            );
            assert_eq!(fake.plans().len(), 1, "no re-plan");
        }
        type_code(&app, CODE);
        press(&app, "Confirm and send");
        tick(3);
        let confirms = fake.confirms.lock().unwrap().clone();
        assert_eq!(confirms.len(), 4);
        assert!(
            confirms.iter().all(|c| c.0 == confirms[0].0),
            "the same plan every time"
        );
        assert_eq!(kinds(&fake), ["Code"; 4]);
        assert!(!says(&app, SHEET), "the right code confirmed");
    }

    /// Two-step off and the window shut: the password box, no code box; the
    /// password goes to Core as the password proof. Red: a sheet that shows
    /// the code box whenever the window is shut (ignoring Core's two-step
    /// flag) fails here.
    #[test]
    fn without_two_step_the_sheet_asks_for_the_password() {
        let (app, _vm, fake, _door, _w) = window_setup(lock_st(false, true, None));
        fake.confirm_answers
            .lock()
            .unwrap()
            .extend([Err(CoreError::WrongPassword), Ok(RunId(3))]);
        open_sheet(&app);
        assert_eq!(boxes(&app), (true, false, false), "the password box only");
        confirm_with(&app, WRONG_PW);
        assert!(says(&app, SHEET), "a wrong password keeps the sheet");
        assert!(says(&app, "Wrong password"));
        assert!(app.global::<Tools>().get_password().is_empty());
        confirm_with(&app, PW);
        assert_eq!(kinds(&fake), ["Password"; 2]);
        assert_eq!(fake.confirms.lock().unwrap()[1].1, PW);
        assert!(!says(&app, SHEET), "the right password confirmed");
    }

    /// P6-X24 (delta a1G F7): while the confirm runs, the sheet's box is
    /// shut (a key typed then goes nowhere); a refusal that keeps the sheet
    /// gives the box back, empty, with the focus in it for the retry (the
    /// way the sheet opened, P6-W31). Three ways in: Return in the box, a
    /// click on the button, and Tab to the button + Space. Red: the boxes
    /// had no `disabled` (the keys landed in the box). P6-X24-R: a pointer
    /// click on a KitButton leaves the focus in the box, so only the
    /// keyboard way shows the focus coming back: without the
    /// `changed disabled` hand-back it stays on the (now disabled) button.
    fn the_box_is_shut_while_confirming(
        st: LockStatus,
        label: &str,
        refusal: fn() -> CoreError,
        said: &str,
        wrong: &str,
        right: &str,
    ) {
        let (app, _vm, fake, _door, _w) = window_setup(st);
        fake.hold_confirm.store(true, Ordering::SeqCst);
        open_sheet(&app);
        let typed = |app: &App| {
            let g = app.global::<Tools>();
            if label == "Code" {
                g.get_code()
            } else {
                g.get_password()
            }
        };
        for way in ["Return", "the button", "Tab to the button + Space"] {
            let how = format!("{label}, {way}");
            type_into(
                app.as_ref(),
                &get(&app, label, AccessibleRole::TextInput),
                wrong,
            );
            match way {
                "Return" => press_key(app.as_ref(), Key::Return),
                "the button" => press(&app, "Confirm and send"),
                _ => {
                    // The keyboard's way: the focus leaves the box.
                    let button = crate::ui_focus::Bx::of(&get(
                        &app,
                        "Confirm and send",
                        AccessibleRole::Button,
                    ));
                    let mut on_button = false;
                    for _ in 0..8 {
                        press_key(app.as_ref(), Key::Tab);
                        if crate::ui_focus::rings(app.as_ref())
                            .iter()
                            .any(|r| r.marks(&button))
                        {
                            on_button = true;
                            break;
                        }
                    }
                    assert!(on_button, "{how}: Tab reaches the button");
                    press_key(app.as_ref(), Key::Space);
                }
            }
            tick(1);
            assert!(fake.held.lock().unwrap().is_some(), "{how}: confirming");
            let input = get(&app, label, AccessibleRole::TextInput);
            assert_eq!(
                input.accessible_enabled(),
                Some(false),
                "{how}: the box is shut while confirming"
            );
            crate::support::input::type_keys_focused(app.as_ref(), "99");
            assert!(typed(&app).is_empty(), "{how}: the keys went nowhere");

            let done = fake.held.lock().unwrap().take().expect("held");
            done(Err(refusal()));
            tick(3);
            assert!(says(&app, SHEET), "{how}: the sheet stays");
            assert!(says(&app, said), "{how}: the message {said:?}");
            assert_eq!(fake.plans().len(), 1, "{how}: no re-plan");
            let input = get(&app, label, AccessibleRole::TextInput);
            assert_ne!(
                input.accessible_enabled(),
                Some(false),
                "{how}: the box is back"
            );
            assert!(typed(&app).is_empty(), "{how}: the box is empty");
            let ring = crate::ui_focus::one_ring(&app, &how);
            assert!(
                ring.marks(&crate::ui_focus::Bx::of(&input)),
                "{how}: the box holds the focus again (ring {ring:?})"
            );
        }
        fake.hold_confirm.store(false, Ordering::SeqCst);
        crate::support::input::type_keys_focused(app.as_ref(), right);
        assert_eq!(typed(&app), right, "the retry types straight into the box");
        press(&app, "Confirm and send");
        tick(3);
        assert!(!says(&app, SHEET), "the retry confirmed");
        let confirms = fake.confirms.lock().unwrap().clone();
        assert_eq!(confirms.len(), 4);
        assert!(
            confirms.iter().all(|c| c.0 == confirms[0].0),
            "the same plan every time"
        );
        assert_eq!(confirms[3].1, right);
    }

    #[test]
    fn the_code_box_is_shut_while_confirming_and_takes_the_focus_back() {
        the_box_is_shut_while_confirming(
            lock_st(true, true, None),
            "Code",
            || CoreError::SecondFactorWrong,
            "That code is not right. Try again.",
            "654321",
            CODE,
        );
    }

    #[test]
    fn the_password_box_is_shut_while_confirming_and_takes_the_focus_back() {
        the_box_is_shut_while_confirming(
            lock_st(false, true, None),
            "Password",
            || CoreError::WrongPassword,
            "Wrong password",
            WRONG_PW,
            PW,
        );
    }

    /// The window open: no box — the row "Unlocked m:ss · Lock now", and
    /// Confirm needs nothing typed. A window that shut before the confirm
    /// brings the code box back (the plan stays; Core's status is read
    /// again), and the code then confirms. Red: a sheet that never leaves
    /// the password mode shows the password box with the window open.
    #[test]
    fn an_open_window_needs_no_box() {
        let (app, _vm, fake, door, _w) = window_setup(lock_st(true, true, Some(190)));
        fake.confirm_answers
            .lock()
            .unwrap()
            .extend([Err(CoreError::SpendingWindowClosed), Ok(RunId(3))]);
        open_sheet(&app);
        assert_eq!(boxes(&app), (false, false, true), "no box, the row");
        let row = row_text(&app).expect("the Unlocked row");
        assert!(
            row == "Unlocked 3:10" || row == "Unlocked 3:09",
            "the window's time: {row:?}"
        );
        assert!(enabled(&app, "Confirm and send"), "nothing to type");

        // The window shut meanwhile: Core refuses, the code box comes back.
        door.set(lock_st(true, true, None));
        let reads = door.reads.load(Ordering::SeqCst);
        press(&app, "Confirm and send");
        tick(3);
        assert!(says(&app, SHEET), "the sheet stays");
        assert!(says(&app, "The sending window closed."));
        assert_eq!(boxes(&app), (false, true, false), "the code box is back");
        assert!(
            door.reads.load(Ordering::SeqCst) > reads,
            "Core's status is read again"
        );
        type_code(&app, CODE);
        press(&app, "Confirm and send");
        tick(3);
        assert_eq!(kinds(&fake), ["Unlocked", "Code"]);
        let confirms = fake.confirms.lock().unwrap().clone();
        assert_eq!(confirms[0].0, confirms[1].0, "the same plan");
        assert!(!says(&app, SHEET));
    }

    /// The root scope holds the focus with no ring, and Escape closes the
    /// sheet.
    fn root_holds_the_focus_and_escape_closes(app: &Rc<App>, at: &str) {
        assert!(
            app.get_root_focused(),
            "{at}: the root scope holds the focus"
        );
        let r = crate::ui_focus::rings(app.as_ref());
        assert!(r.is_empty(), "{at}: no ring (rings {r:?})");
        press_key(app.as_ref(), Key::Escape);
        tick(1);
        assert!(!says(app, SHEET), "{at}: Escape closes the sheet");
    }

    /// P6-W36 (W31-R): the sheet opened with the sending window open has no
    /// box; the root scope takes the focus, as on the Send sheet. Red: the
    /// focus stayed on "Input Consolidation", hidden under the sheet.
    #[test]
    fn an_open_window_gives_the_root_the_focus() {
        let (app, _vm, _fake, _door, _w) = window_setup(lock_st(false, true, Some(190)));
        open_sheet(&app);
        assert_eq!(boxes(&app), (false, false, true), "no box, the row");
        root_holds_the_focus_and_escape_closes(&app, "the window open on opening");
    }

    /// P6-W36 (delta review a1 F6): the window opens while the sheet shows
    /// its focused password box (Core's status lands): the box goes and the
    /// root scope takes the focus, so Escape still closes the sheet. Red:
    /// the focus went with the box, and Escape went nowhere.
    #[test]
    fn the_window_opening_under_the_box_gives_the_root_the_focus() {
        let (app, vm, _fake, door, _w) = window_setup(lock_st(false, true, None));
        open_sheet(&app);
        assert_eq!(boxes(&app), (true, false, false), "the password box");
        let ring = crate::ui_focus::one_ring(&app, "the sheet on opening");
        assert!(
            ring.marks(&crate::ui_focus::Bx::of(&get(
                &app,
                "Password",
                AccessibleRole::TextInput
            ))),
            "the password box holds the focus (ring {ring:?})"
        );
        door.set(lock_st(false, true, Some(190)));
        {
            let mut v = vm.lock().unwrap();
            let _ =
                v.results_sender()
                    .send(VmResult::SpendStatus(Ok(lock_st(false, true, Some(190)))));
            let _ = v.pump_results();
        }
        tick(1);
        assert_eq!(
            boxes(&app),
            (false, false, true),
            "the window opened: the row"
        );
        root_holds_the_focus_and_escape_closes(&app, "the box went");
    }

    /// The secret boxes never outlive the sheet: a lock while it is open
    /// closes it and empties the code box (and the password box); Cancel
    /// empties it too; the row's "Lock now" locks. Red: without V47's code
    /// wipes (`clear_secret_globals` item 12, `tools_on_lock`, the sheet's
    /// box wipe) the typed code survives the lock.
    #[test]
    fn a_lock_while_the_sheet_is_open_clears_the_boxes() {
        let (app, vm, _fake, door, _w) = window_setup(lock_st(true, true, None));
        open_sheet(&app);
        type_code(&app, CODE);
        assert!(!app.global::<Tools>().get_code().is_empty());
        lock_and_unlock(&app, &vm, || {
            let g = app.global::<Tools>();
            assert!(!g.get_review_open(), "the lock closed the sheet");
            assert!(g.get_code().is_empty(), "the code box is empty");
            assert!(g.get_password().is_empty(), "the password box is empty");
        });
        tick(3);
        assert!(!says(&app, SHEET));
        assert!(app.global::<Tools>().get_code().is_empty());
        close_toast(&app);

        // Cancel empties the code box.
        press(&app, "Input Consolidation");
        tick(2);
        type_code(&app, CODE);
        press(&app, "Cancel");
        tick(1);
        assert!(!says(&app, SHEET));
        assert!(
            app.global::<Tools>().get_code().is_empty(),
            "Cancel empties it"
        );

        // The row's "Lock now" locks the wallet (the lock button's path).
        door.set(lock_st(true, true, Some(200)));
        tick(3);
        press(&app, "Input Consolidation");
        tick(2);
        assert_eq!(boxes(&app), (false, false, true), "the row");
        press(&app, "Lock now");
        tick(1);
        assert_eq!(vm.lock().unwrap().route(), Screen::Lock, "Lock now locks");
        assert!(!app.global::<Tools>().get_review_open());
    }

    // ---- the production door against a real Core ------------------------

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rl-gui-ui-tools-v47-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A node-less `Core` on `dir` (the fake endpoint has no node behind it).
    fn start_core(dir: &Path) -> CoreHandle {
        let cfg = CoreConfig {
            data_dir: dir.to_path_buf(),
            network: Chain::Regtest,
            peer_limit: 4,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        };
        let (core, driver) = LiveDriver::start(cfg, Some(vec![("127.0.0.1".to_string(), 18445)]))
            .expect("LiveDriver starts without a node");
        CoreHandle::new(core, driver).expect("handle builds")
    }

    /// One `Core` call through the handle, waited for.
    fn core_call<T: Send + 'static>(
        handle: &CoreHandle,
        f: impl FnOnce(&rl_core::api::Core, &tokio::runtime::Runtime) -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        handle.call(f, move |res| {
            let _ = tx.send(res);
        });
        rx.recv_timeout(Duration::from_secs(60))
            .expect("the Core answer arrives")
            .expect("the Core call runs")
    }

    /// The production door's confirm, waited for.
    fn door_confirm(door: &CoreToolsDoor, proof: ConsolidationProof) -> Result<RunId, CoreError> {
        let (tx, rx) = mpsc::channel();
        door.confirm(
            PlanId(7),
            proof,
            Box::new(move |res| {
                let _ = tx.send(res);
            }),
        );
        rx.recv_timeout(Duration::from_secs(60))
            .expect("the door answers")
    }

    /// Seconds left in Core's spending window (`None` = shut).
    fn window(handle: &CoreHandle) -> Option<u32> {
        core_call(handle, |core, _rt| core.lock_status()).spend_secs_left
    }

    /// A fresh unlocked wallet (password [`PW`]) whose spending window is
    /// shut: the create opened it (D1); turning "Ask again before sending"
    /// off and on again closes it.
    fn shut_window_wallet(tag: &str) -> (CoreHandle, StopOnDrop) {
        let dir = temp_dir(tag);
        let handle = start_core(&dir);
        let stop = StopOnDrop::new(&handle);
        let created = core_call(&handle, |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "tools-v47".to_owned(),
                password: SecretString::new(PW.to_owned()),
                passphrase: None,
            }))
        });
        assert!(created.is_ok(), "create_wallet succeeds");
        for on in [false, true] {
            let r = core_call(&handle, move |core, rt| {
                rt.block_on(core.set_ask_again(on, SecretString::new(PW.to_owned()), None))
            });
            assert!(r.is_ok(), "the switch moves (on: {on})");
        }
        assert_eq!(window(&handle), None, "the window is shut");
        (handle, stop)
    }

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default()
    }

    /// The six digits an authenticator app shows for `step`.
    fn code_at(key: &[u8], step: u64) -> String {
        format!("{:06}", rl_core::totp::hotp(key, step) % 1_000_000)
    }

    /// Two-step on, the window shut: the production door's code path opens
    /// the 5-minute window with the code (no password), then confirms — the
    /// coin-less wallet's unknown plan comes back `UnknownDraft` with the
    /// window open. A password proof is refused for the code. Red (the
    /// card's mutation): a door that calls the legacy
    /// `confirm_consolidation(plan, code)` again gets `WrongPassword` and
    /// the window stays shut.
    #[test]
    fn the_door_opens_the_window_with_the_code_then_confirms() {
        let (handle, _stop) = shut_window_wallet("code");
        let setup = core_call(&handle, |core, rt| {
            rt.block_on(core.begin_second_factor_setup())
        })
        .expect("two-step setup begins");
        let typed = SecretString::new(
            setup
                .setup_key
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect(),
        );
        let key = rl_core::totp::base32_decode(&typed).expect("the setup key is Base32");
        let step = rl_core::totp::step_at(unix_now());
        let code = SecretString::new(code_at(&key, step));
        let st = core_call(&handle, move |core, rt| {
            rt.block_on(core.confirm_second_factor_setup(SecretString::new(PW.to_owned()), code))
        })
        .expect("two-step setup confirms");
        assert!(st.second_factor, "two-step unlock is on");
        assert_eq!(window(&handle), None, "the window is still shut");

        let door = CoreToolsDoor::new(handle.clone());
        let res = door_confirm(
            &door,
            ConsolidationProof::Password(SecretString::new(PW.to_owned())),
        );
        assert!(
            matches!(res, Err(CoreError::SecondFactorRequired)),
            "two-step on: the password alone does not open sending ({res:?})"
        );
        assert_eq!(window(&handle), None);

        // The one code left after the setup's own (step S): S + 1.
        let next = SecretString::new(code_at(&key, step + 1));
        let res = door_confirm(&door, ConsolidationProof::Code(next));
        assert!(
            matches!(res, Err(CoreError::UnknownDraft)),
            "the code was taken, then the (unknown) plan looked at ({res:?})"
        );
        let left = window(&handle).expect("the code opened the spending window");
        assert!(left > 0 && left <= 300, "a fresh 5-minute window: {left}");
    }

    /// Two-step off, the window shut: the production door's password path —
    /// a wrong password is refused and leaves the window shut; the right
    /// one opens it, then the (unknown) plan is looked at.
    #[test]
    fn the_door_opens_the_window_with_the_password_without_two_step() {
        let (handle, _stop) = shut_window_wallet("password");
        let door = CoreToolsDoor::new(handle.clone());
        let res = door_confirm(
            &door,
            ConsolidationProof::Password(SecretString::new(WRONG_PW.to_owned())),
        );
        assert!(matches!(res, Err(CoreError::WrongPassword)), "{res:?}");
        assert_eq!(window(&handle), None, "a wrong password opens nothing");
        let res = door_confirm(
            &door,
            ConsolidationProof::Password(SecretString::new(PW.to_owned())),
        );
        assert!(matches!(res, Err(CoreError::UnknownDraft)), "{res:?}");
        let left = window(&handle).expect("the password opened the spending window");
        assert!(left > 0 && left <= 300, "a fresh 5-minute window: {left}");
    }
}
