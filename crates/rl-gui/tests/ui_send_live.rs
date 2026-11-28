//! Send LIVE e2e (P5-A3-E): a PLAIN send and a FUTURE send from the UI on
//! the regtest harness.
//!
//! One child process (the test binary re-executes itself with `RL_SEND_PHASE`
//! set), mirroring `ui_onboarding_live.rs`:
//!
//! 1. A fresh wallet created THROUGH the UI (the onboarding form), funded
//!    10 RTM by the harness (`fund` + `mine-tx` + `settle`).
//! 2. A PLAIN send of 1 RTM to the faucet's address through the form
//!    (address / amount / label → Next) and the review sheet (password →
//!    Confirm and send). The harness sees the tx in node0's mempool; on the
//!    Activity screen the row reads "Unconfirmed 0/6" (Pending, with the
//!    lock icon once the IS lock lands) → "Confirmed" once mined (a locked
//!    payment confirms from its first block — the lock is the proof) and
//!    stays "Confirmed" at depth 6 (`settle`) — the P6-BADGE-2 words.
//! 3. A FUTURE send of 1 RTM to the wallet's own address with `Unlock after
//!    (blocks)` = N: the sheet's "Make this a Future" expander rebuilds the
//!    draft, confirm broadcasts; Home then shows the locked balance and the
//!    Futures screen walks the countdown: `in N−1 blocks` → `in 1 block` →
//!    `in 1 block` → `Spendable`. Review C3: the spend lands in the NEXT
//!    block past maturity, so the count at confirmation is N−1 (the raw zero
//!    floors to "in 1 block"); `future_mature` fires at depth N, i.e. N−1
//!    blocks past the confirming block; the flag flips when the wallet
//!    re-fetches the locks — re-entering the screen does that). P6-FUT-1
//!    classifies a future
//!    sent to our OWN address as `Incoming` (a lock coin paying our own
//!    address — the utxo path), so the lifecycle is walked in the Incoming
//!    section, not Outgoing (that one lists futures sent for other
//!    addresses only).
//!
//! The testing backend has NO event loop (`init_no_event_loop`): a probe run
//! under this backend returns `Err(NoEventLoopProvider)` from
//! `slint::invoke_from_event_loop`, so the door results (draft / confirm)
//! are teed by [`LiveDoor`] into channels and the test applies them with
//! the SAME public functions the wiring's event-loop hops would call
//! (`send::apply_plain_draft`, `send::apply_draft_result`,
//! `send::finish_confirm`). Every `Core` call underneath stays real:
//! drafts, confirms, the P2P broadcast, the sync.
//!
//! Decision 2 (card): no harness → the `E2E-SKIP:` marker and a pass (G0
//! allows it, G1 fails); the harness comes down at the end of the parent,
//! on panic included (`HarnessDown`).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{
    AssetSendRequest, CoreError, Draft, DraftId, SecretString, SendAmount, SendRequest,
};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{AppVm, send};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::PointerEventButton;

mod support;
use support::input::{clear_toasts_over, type_into, user_click};
use support::*;

/// The vault password shared by the wallet this test creates (a test
/// constant, never printed — closed lane).
const PASSWORD: &str = "Gu7$hYp2!kMz";
/// Funding amount (RTM) for the created wallet.
const FUND_RTM: f64 = 10.0;
/// Each send's amount (sats; 1 RTM).
const SEND_SATS: u64 = 100_000_000;
/// The future send's maturity (the "Unlock after (blocks)" value, N).
const MATURITY_N: u32 = 3;
/// How long a live balance may take to converge (header sync + the
/// IS-locked funding tx).
const BALANCE_WAIT: Duration = Duration::from_secs(240);

// ---------------------------------------------------------------------------
// harness plumbing (the ui_onboarding_live.rs shape)

// ---------------------------------------------------------------------------
// small helpers

// P6-X54: `user_click` / `clear_toasts_over` (a toast over a control is
// clicked away first, the way a user does) live in `support::input`.

/// The locked (futures) balance in RTM shown on Home (`locked-text`).
fn locked_rtm(app: &rl_gui::App) -> f64 {
    let t = app.global::<rl_gui::Home>().get_locked_text();
    let num = t.as_str().split_whitespace().next().unwrap_or("0");
    num.parse::<f64>().unwrap_or(0.0)
}

/// `regtest mine <n>`: n empty blocks (maturity advance; the mempool is
/// empty by then).
fn mine_blocks(n: u32) {
    let out = xtask_regtest(&["mine", &n.to_string()]);
    if !out.status.success() {
        panic!("regtest mine {n} failed:\n{}", tail(&out.stderr, 10));
    }
    mark(&format!("mined {n} block(s)"));
}

// ---------------------------------------------------------------------------
// the door: real `Core` calls, teed results (the event-loop hop cannot run —
// the testing backend has no event loop, so the wiring's
// `invoke_from_event_loop` closures never fire; the test applies the SAME
// results with the wiring's own public functions)

struct LiveDoor {
    inner: send::CoreDoor,
    drafts: mpsc::Sender<DraftResult>,
    confirms: mpsc::Sender<ConfirmResult>,
}

type DraftResult = Result<Draft, CoreError>;

impl LiveDoor {
    fn new(
        handle: CoreHandle,
    ) -> (
        Arc<Self>,
        mpsc::Receiver<DraftResult>,
        mpsc::Receiver<ConfirmResult>,
    ) {
        let (dt, dr) = mpsc::channel();
        let (ct, cr) = mpsc::channel();
        (
            Arc::new(Self {
                inner: send::CoreDoor::new(handle),
                drafts: dt,
                confirms: ct,
            }),
            dr,
            cr,
        )
    }
}

impl send::ReviewDoor for LiveDoor {
    fn draft_send(
        &self,
        req: SendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        let tx = self.drafts.clone();
        self.inner.draft_send(
            req,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }

    fn draft_asset_send(
        &self,
        req: AssetSendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        let tx = self.drafts.clone();
        self.inner.draft_asset_send(
            req,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }

    fn confirm(
        &self,
        id: DraftId,
        password: SecretString,
        on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
        let tx = self.confirms.clone();
        self.inner.confirm(
            id,
            password,
            Box::new(move |res| {
                let _ = tx.send(res.clone());
                on_done(res);
            }),
        );
    }
}

/// Wait for one teed door result, pumping the app meanwhile.
fn wait_door_result<T: Clone>(
    rx: &mpsc::Receiver<Result<T, CoreError>>,
    label: &str,
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    deadline: Duration,
) -> Result<T, CoreError> {
    let end = Instant::now() + deadline;
    loop {
        if let Ok(res) = rx.try_recv() {
            return res;
        }
        pump.pass(app, vm, send_vm);
        if Instant::now() >= end {
            panic!(
                "{label}: no result within {deadline:?} (snapshot: {})",
                snapshot_line_probe()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// door-result application (the wiring's own public functions)

/// Apply a form-draft result (the `wire_next_review` event-loop body).
fn apply_plain_draft_res(
    app: &Rc<rl_gui::App>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: Result<Draft, CoreError>,
) {
    let mut sg = send_vm.lock().expect("send vm lock");
    let mut rg = review.lock().expect("review vm lock");
    send::apply_plain_draft(app, &mut sg, &mut rg, res, false);
}

/// Apply a future-rebuild draft result (the `wire_review` event-loop body).
fn apply_draft_result_res(
    app: &Rc<rl_gui::App>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: Result<Draft, CoreError>,
) {
    let mut rg = review.lock().expect("review vm lock");
    send::apply_draft_result(app, &mut rg, res, false);
}

/// Apply a confirm result (the `wire_review` event-loop body: finish + the
/// form un-busies).
fn apply_confirm_res(
    app: &Rc<rl_gui::App>,
    send_vm: &Arc<Mutex<send::SendVm>>,
    review: &Arc<Mutex<send::ReviewVm>>,
    res: Result<Txid, CoreError>,
) {
    let mut rg = review.lock().expect("review vm lock");
    send::finish_confirm(app, &mut rg, res, false);
    drop(rg);
    let mut sg = send_vm.lock().expect("send vm lock");
    sg.end_draft();
}

/// Wait until the form's Next is enabled (the spendable balance landed and
/// the filled fields validate).
fn wait_next_enabled(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: &Mutex<send::SendVm>,
    deadline: Duration,
) {
    let end = Instant::now() + deadline;
    loop {
        pump.pass(app, vm, Some(send_vm));
        if find(app, "Next").accessible_enabled().unwrap_or(false) {
            return;
        }
        if Instant::now() >= end {
            let g = app.global::<rl_gui::SendForm>();
            panic!(
                "Next never enabled within {deadline:?} (spendable={:?} addr-err={:?} amt-err={:?})",
                g.get_spendable_text(),
                g.get_address_error(),
                g.get_amount_error(),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The activity row for `txid` (badge status, badge label, title).
fn activity_row(app: &rl_gui::App, txid: &str) -> Option<(rl_gui::BadgeStatus, String, String)> {
    let model = app.global::<rl_gui::Activity>().get_rows();
    for i in 0..model.row_count() {
        let r = model.row_data(i)?;
        if r.txid.as_str() == txid {
            return Some((
                r.badge_status,
                r.badge_label.as_str().to_owned(),
                r.title.as_str().to_owned(),
            ));
        }
    }
    None
}

/// Wait until the activity row for `txid` shows one of `want` (the badge
/// the screen renders — PLAN §6.3 wording).
fn wait_activity_badge(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    txid: &str,
    want: &[rl_gui::BadgeStatus],
    deadline: Duration,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = String::new();
    loop {
        if Instant::now() >= end {
            panic!("activity row {txid} never reached {want:?} within {deadline:?} (last: {last})");
        }
        pump.pass(app, vm, send_vm);
        match activity_row(app, txid) {
            Some((status, label, title)) => {
                last = format!("{status:?} {label:?} {title:?}");
                if want.contains(&status) {
                    mark(&format!("activity {txid}: {last}"));
                    return label;
                }
            }
            None => last = "<row not loaded yet>".to_string(),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The incoming section's countdown texts. A future sent to our OWN
/// address is an `Incoming` row (P6-FUT-1: the lock coin pays one of our
/// own addresses — the utxo path), so the self-future's lifecycle is
/// walked here; the Outgoing section lists futures sent for other
/// addresses only.
fn incoming_countdowns(app: &rl_gui::App) -> Vec<String> {
    let model = app.global::<rl_gui::Futures>().get_incoming();
    (0..model.row_count())
        .filter_map(|i| model.row_data(i).map(|r| r.countdown.as_str().to_owned()))
        .collect()
}

/// Wait until one incoming row's countdown satisfies `pred`.
fn wait_incoming_countdown(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    what: &str,
    deadline: Duration,
    pred: impl Fn(&str) -> bool,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = Vec::new();
    loop {
        if Instant::now() >= end {
            panic!("futures incoming never showed {what} within {deadline:?} (last: {last:?})");
        }
        pump.pass(app, vm, send_vm);
        last = incoming_countdowns(app);
        if let Some(found) = last.iter().find(|t| pred(t)) {
            mark(&format!(
                "futures incoming: {what} → {found:?} (all: {last:?})"
            ));
            return found.clone();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The Home rows' future badge labels ("" for non-future rows). The
/// future sent to our OWN address shows up in Home's recent list; its
/// pill flips to "Future unlocked" only when a badge read sees the
/// mature flag.
fn home_future_labels(app: &rl_gui::App) -> Vec<String> {
    let model = app.global::<rl_gui::Home>().get_rows();
    (0..model.row_count())
        .filter_map(|i| {
            model
                .row_data(i)
                .map(|r| r.future_label.as_str().to_owned())
        })
        .collect()
}

/// Wait until a Home row's future pill reads `want` (the accessible
/// label, "Future locked" / "Future unlocked").
fn wait_home_future_label(
    app: &Rc<rl_gui::App>,
    vm: &Rc<Mutex<AppVm>>,
    pump: &Pumped,
    send_vm: Option<&Mutex<send::SendVm>>,
    what: &str,
    deadline: Duration,
    want: &str,
) -> String {
    let end = Instant::now() + deadline;
    let mut last = Vec::new();
    loop {
        if Instant::now() >= end {
            panic!("Home never showed {what} within {deadline:?} (last: {last:?})");
        }
        pump.pass(app, vm, send_vm);
        last = home_future_labels(app);
        if last.iter().any(|t| t == want) {
            mark(&format!("Home: {what} (all: {last:?})"));
            return want.to_owned();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------
// the phase

/// One child process: create the wallet through the UI, fund it, then the
/// plain send (form → sheet → confirm → harness sees it → Activity
/// Pending → Confirmed → Final) and the future send (expander → rebuild →
/// confirm → Locked on Home → the countdown lifecycle on Futures).
fn send_phase(dir: &Path) {
    let connect = read_p2p_ports().unwrap_or_else(|e| panic!("harness ports: {e}"));

    // ── core#1: the wallet is created through the UI ──
    let handle = start_core(dir.to_path_buf(), connect.clone());
    wait_steady_before_ui(&handle, "send core#1");
    let (app, appvm) = fresh_app(&handle, Screen::OnboardingCreate);
    let pump = Pumped::start(&handle);
    ui_create_wallet(&app, &appvm, &pump, "live-send", PASSWORD);
    mark("send: UI create done; stopping core#1");
    handle.stop();

    // ── core#2: a clean startup scan of the created wallet ──
    let handle = start_core(dir.to_path_buf(), connect);
    wait_steady_before_ui(&handle, "send core#2");
    let (app, appvm) = fresh_app(&handle, Screen::Home);
    let pump = Pumped::start(&handle);
    note_snapshot(&handle);

    // Fund the wallet.
    let addr = receive_address(&handle);
    let addr_s = addr.display(&Params::REGTEST).to_string();
    let faucet = faucet_address();
    mark(&format!("funding {addr_s} (faucet {faucet})"));
    fund_and_settle(&addr_s, FUND_RTM);
    wait_home_confirmed(&app, &appvm, &pump, &handle, FUND_RTM, BALANCE_WAIT);
    mark(&format!(
        "Home shows {:.2} RTM (locked {:.2})",
        home_rtm(&app),
        locked_rtm(&app)
    ));

    // ── unlock: a clean startup scan leaves the wallet locked; the lock
    // screen drives `Core::unlock` (the field two-way binds the global the
    // VM reads at press) ──
    navigate(&app, &appvm, &pump, None, Screen::Lock);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "the lock screen shows"
    );
    ElementHandle::find_by_accessible_label(app.as_ref(), "Password")
        .next()
        .expect("the lock password field")
        .set_accessible_value(PASSWORD);
    pump.pass(&app, &appvm, None); // the two-way binding lands the password
    user_click(&app, "Unlock");
    mark("send: Unlock pressed (Core::unlock in flight)");
    pump_until(&app, &appvm, &pump, None, Duration::from_secs(60), |v| {
        v.route() == Screen::Home
    });
    mark("send: wallet unlocked (back on Home)");

    // ── the send flow wiring (the production bootstrap shape) ──
    let send_vm: Arc<Mutex<send::SendVm>> = Arc::new(Mutex::new(send::SendVm::new(Chain::Regtest)));
    // The sheet's base request must be the form's request (the test fills
    // exactly this): the future rebuild re-uses the sheet's stored request.
    let plain_req = SendRequest {
        to: Address::parse(&faucet, &Params::REGTEST)
            .unwrap_or_else(|e| panic!("faucet address parse: {e}")),
        amount: SendAmount::Sats(SEND_SATS),
        label: Some("harness".to_string()),
        fee_rate_sats_per_vb: None, // Minimum preset → the wallet default (P6-V06)
        future: None,
    };
    let review: Arc<Mutex<send::ReviewVm>> =
        Arc::new(Mutex::new(send::ReviewVm::new(plain_req, Chain::Regtest)));
    let (door, drafts, confirms) = LiveDoor::new(handle.clone());
    // The wiring takes the shared VMs as Arcs and the door through its
    // trait object (the ui_send_review.rs setup pattern). `send::wire`
    // (the form-field callbacks, Rc-based) is the app bootstrap's job;
    // without an event loop here the field edits would not reach the VM
    // anyway, so the test fills the VM directly (the headless tests'
    // pattern) and clicks Next through the real `wire_next_review`
    // handler.
    let door_dyn: Arc<dyn send::ReviewDoor> = door.clone();
    // P5-FX-010 retarget: `wire_next_review` takes the app VM for the
    // sheet-open marker; this test drives the result through
    // `apply_confirm_res` / `apply_plain_draft` directly (no event loop),
    // so `None` keeps the direct-route path it asserts.
    send::wire_next_review(&app, &send_vm, &review, &door_dyn, None);
    send::wire_review(&app, &review, &send_vm, &door_dyn, Some(&appvm));

    // ── PLAIN send: form → sheet → confirm ──
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Send);
    // Fill the form through the VM (the field-edit callbacks are the app
    // bootstrap's; here `build_request` reads exactly this): the VM is
    // the single source of truth for the sheet behind Next.
    {
        let mut g = send_vm.lock().expect("send vm lock");
        assert_eq!(g.set_address(&faucet), "", "the faucet address is valid");
        g.set_amount("1");
        g.set_label("harness");
        send::sync(&app, &mut g);
    }
    // P6-V05 (Fable 005): Next reads the amount back from the box — type
    // the same amount into the real box.
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "1");
    wait_next_enabled(&app, &appvm, &pump, &send_vm, Duration::from_secs(60));
    user_click(&app, "Next");
    mark("send: Next pressed (the draft is in flight)");
    let res = wait_door_result(
        &drafts,
        "plain draft",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    match &res {
        Ok(d) => mark(&format!(
            "plain draft: miner fee {} sats ({} warnings)",
            d.miner_fee_sats,
            d.warnings.len()
        )),
        Err(e) => panic!("plain draft failed: {e}"),
    }
    apply_plain_draft_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sheet opened (route 10)"
    );
    assert!(
        find(&app, "Review send").is_valid(),
        "the sheet's title renders"
    );
    assert!(
        find(&app, &format!("{faucet} 1 RTM")).is_valid(),
        "the output row shows the destination and amount"
    );

    find(&app, "Password").set_accessible_value(PASSWORD);
    let confirm = find(&app, "Confirm and send");
    clear_toasts_over(&app, &confirm, "Confirm and send");
    confirm.mock_single_click(PointerEventButton::Left);
    assert!(
        app.global::<rl_gui::SendReview>().get_confirming(),
        "Confirm and send took the click (a toast over it takes it, P6-X54)"
    );
    mark("send: Confirm pressed (broadcast in flight)");
    let res = wait_door_result(
        &confirms,
        "plain confirm",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    let txid1 = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("plain confirm failed: {e}"),
    };
    apply_confirm_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "confirm navigates home"
    );
    assert_eq!(
        app.get_toast_message(),
        format!("Sent {}…{}", &txid1[..8], &txid1[txid1.len() - 8..]),
        "the toast carries the txid (first 8…last 8, P5-FX-010)"
    );
    mark(&format!("plain send confirmed: {txid1}"));

    // The harness sees it (node0's mempool), then Activity: unmined rows
    // read "Unconfirmed 0/6" (the Pending badge) whether or not the IS lock
    // has landed — P6-BADGE-2: the lock is a lock ICON beside the word, not
    // a badge state (since P6-F002 the broadcast ends on the tx's own IS
    // lock, so on a warm env the icon is usually already there when this
    // screen opens).
    wait_mempool_contains(&txid1, "the plain send");
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Activity);
    wait_activity_badge(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        &txid1,
        &[rl_gui::BadgeStatus::Pending],
        Duration::from_secs(60),
    );

    // Mine it (NO settle yet). P6-BADGE-2: a locked payment reads
    // "Confirmed" from its first block (no count — the lock icon is the
    // proof); if the lock did not land in time the same row reads
    // "Unconfirmed 1/6". Both are exactly the spec's words (the old
    // "Confirmed 1" is gone). The badge STATUS alone cannot express the
    // transition — Pending covers both "0/6" (unmined) and "1/6" (mined) —
    // so the wait is label-aware: poll until the row reads a mined word.
    mine_tx(&txid1);
    let end = Instant::now() + Duration::from_secs(120);
    let mut last = String::new();
    let label = loop {
        if Instant::now() >= end {
            panic!("activity row {txid1} never read a mined word within 120 s (last: {last})");
        }
        pump.pass(&app, &appvm, Some(&*send_vm));
        match activity_row(&app, &txid1) {
            Some((status, l, title)) => {
                last = format!("{status:?} {l:?} {title:?}");
                if l == "Unconfirmed 1/6" || l == "Confirmed" {
                    mark(&format!("activity {txid1}: {last}"));
                    break l;
                }
            }
            None => last = "<row not loaded yet>".to_string(),
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    assert!(
        label == "Unconfirmed 1/6" || label == "Confirmed",
        "the badge carries the spec word once mined (got {label:?})"
    );

    // Finalize it: the Final rule (ledger `on_tip`) is depth ≥ 6 with the
    // PoW frontier covering the 6th confirmation (or a ChainLock at/above
    // the tx's height — which the live wallet learns only through a
    // re-scan, and `settle` is a no-op while the standing quorum covers
    // the tip). Six blocks past the confirmation reach it through the
    // confirmed chain. P6-BADGE-2: a non-locked row reads "Confirmed"
    // (no count) at depth 6; a locked row is already "Confirmed" and
    // stays so — the ledger's Final reaches the user as the same word.
    mine_blocks(6);
    wait_activity_badge(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        &txid1,
        &[rl_gui::BadgeStatus::Confirmed],
        Duration::from_secs(120),
    );

    // ── FUTURE send: the expander rebuild, then confirm ──
    // A NEW sheet VM with this flow's request as its base (the sheet keeps
    // its stored request as the rebuild base — the bootstrap would make it
    // per-flow too). Re-wiring replaces the last registration (last wins).
    let future_req = SendRequest {
        to: Address::parse(&addr_s, &Params::REGTEST)
            .unwrap_or_else(|e| panic!("own address parse: {e}")),
        amount: SendAmount::Sats(SEND_SATS),
        label: Some("future".to_string()),
        fee_rate_sats_per_vb: None,
        future: None,
    };
    let review: Arc<Mutex<send::ReviewVm>> =
        Arc::new(Mutex::new(send::ReviewVm::new(future_req, Chain::Regtest)));
    send::wire_review(&app, &review, &send_vm, &door_dyn, Some(&appvm));
    send::wire_next_review(&app, &send_vm, &review, &door_dyn, None);

    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Send);
    {
        let mut g = send_vm.lock().expect("send vm lock");
        assert_eq!(
            g.set_address(&addr_s),
            "",
            "the wallet's own address is valid"
        );
        g.set_amount("1");
        g.set_label("future");
        send::sync(&app, &mut g);
    }
    // P6-V05 (Fable 005): Next reads the amount back from the box.
    type_into(app.as_ref(), &find(&app, "Amount (RTM)"), "1");
    wait_next_enabled(&app, &appvm, &pump, &send_vm, Duration::from_secs(60));
    user_click(&app, "Next");
    let res = wait_door_result(
        &drafts,
        "future base draft",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    match &res {
        Ok(d) => mark(&format!(
            "future base draft: miner fee {} sats ({} warnings)",
            d.miner_fee_sats,
            d.warnings.len()
        )),
        Err(e) => panic!("future base draft failed: {e}"),
    }
    apply_plain_draft_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReview.discriminant(),
        "the sheet opened (route 10)"
    );

    // "Make this a Future": the expander, N blocks, Build.
    user_click(&app, "Make this a Future");
    type_into(
        app.as_ref(),
        &find(&app, "Unlock after (blocks)"),
        &MATURITY_N.to_string(),
    );
    // Typed key by key: the box reports every edit itself (P6-V01, Fable
    // 006), so no hand-made `blocks_edited` call.
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        pump.pass(&app, &appvm, Some(&*send_vm));
        if find(&app, "Build future send")
            .accessible_enabled()
            .unwrap_or(false)
        {
            break;
        }
        if Instant::now() >= end {
            panic!(
                "Build future send never enabled (future error: {:?})",
                app.global::<rl_gui::SendReview>().get_future_error()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    user_click(&app, "Build future send");
    let res = wait_door_result(
        &drafts,
        "future rebuild",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    match &res {
        Ok(d) => mark(&format!(
            "future rebuild: miner fee {} sats, special fee {:?} sats",
            d.miner_fee_sats, d.special_fee_sats
        )),
        Err(e) => panic!("future rebuild failed: {e}"),
    }
    apply_draft_result_res(&app, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::SendReviewFuture.discriminant(),
        "the future sheet opened (route 11)"
    );
    assert!(
        find(&app, "Review future send").is_valid(),
        "the future title renders"
    );
    {
        let v = review.lock().expect("review vm lock");
        assert!(v.is_future(), "the sheet knows it is a future");
        assert!(
            v.special_fee_text().is_some(),
            "the special (future) fee renders"
        );
        assert!(!v.lock_line_text().is_empty(), "the lock line renders");
        mark(&format!("lock line: {}", v.lock_line_text()));
    }

    // The future sheet's expanded expander (maturity field, build button,
    // lock line, special fee) makes the shared panel taller than the test
    // window's Flickable viewport, scrolling its password field + Confirm
    // button below the fold — `find_by_accessible_label` (visible-only)
    // can't reach them there (the plain sheet fits, its expander stays
    // collapsed). Drive the confirm through the SendReview global instead
    // (the ui_send_review.rs:491 pattern): the handler reads the password
    // from the global at press, so no DOM element is needed.
    app.global::<rl_gui::SendReview>()
        .set_password(PASSWORD.into());
    app.global::<rl_gui::SendReview>().invoke_confirm_pressed();
    mark("send: future Confirm pressed (broadcast in flight)");
    let res = wait_door_result(
        &confirms,
        "future confirm",
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        Duration::from_secs(60),
    );
    let txid2 = match &res {
        Ok(t) => t.to_string(),
        Err(e) => panic!("future confirm failed: {e}"),
    };
    apply_confirm_res(&app, &send_vm, &review, res);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "confirm navigates home"
    );
    assert_eq!(
        app.get_toast_message(),
        format!("Sent {}…{}", &txid2[..8], &txid2[txid2.len() - 8..]),
        "the toast carries the txid (first 8…last 8, P5-FX-010)"
    );
    mark(&format!("future send confirmed: {txid2}"));

    wait_mempool_contains(&txid2, "the future send");
    mine_tx(&txid2);
    settle();
    note_snapshot(&handle);

    // P6-W21: production posts `SendConfirmed` through the result channel
    // (the AppVm stack resets to [Home]); this harness calls
    // `finish_confirm` directly (no channel), which only sets the Slint
    // route. Since P6-V41b, Home's global is written only while the
    // AppVm's own router is on Home, so move the router there the way
    // the navigation buttons do.
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Home);

    // Home: the locked balance appears (the coin is confirmed, not
    // mature; the available dropped from ~9 to ~8 RTM, fees aside —
    // `locked >= 0.99` is what disambiguates it from the pre-send state).
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        pump.pass(&app, &appvm, Some(&*send_vm));
        let locked = locked_rtm(&app);
        let available = home_rtm(&app);
        if locked >= 0.99 && available < 9.0 {
            mark(&format!(
                "Home: locked {locked} RTM, available {available} RTM"
            ));
            break;
        }
        if Instant::now() >= end {
            panic!(
                "Home never showed the locked balance within 120 s \
                 (locked={locked}, available={available}, core: {})",
                snapshot_line(&handle)
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // Futures: the countdown lifecycle. Confirmed at height H (the tip after
    // the mine + settle). Review C3: the spend lands in the NEXT block past
    // maturity, so the count at confirmation is N−1 = 2 (the raw zero floors
    // to the smallest step, "in 1 block"). The ledger's block trigger is
    // `tip + 1 − H ≥ maturity` (depth 3 ⇒ mature at exactly H+2):
    //   tip H     → "in 2 blocks"
    //   tip H+1   → "in 1 block" — one block left (maturity needs depth 3,
    //               i.e. 2 blocks past confirmation)
    //   tip H+2   → "in 1 block" (raw count zero, floored) — `future_mature`
    //               fires AT this tip; the cached row still shows the floor
    //   re-fetch  → the `spendable` flag surfaces → "Spendable"
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Futures);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "in N−1 blocks (C3: the spend lands in the next block)",
        Duration::from_secs(120),
        |t| t == "in 2 blocks",
    );
    mine_blocks(1);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "one block to go (in 1 block)",
        Duration::from_secs(120),
        |t| t == "in 1 block",
    );
    mine_blocks(1);
    // H+2 barrier. At this tip the ledger is ALREADY mature (depth 3 →
    // mature at H+2), but the cached row still reads "in 1 block" (raw
    // count zero, floored) until a fresh read sees the mature flag.
    // Navigating to Home issues a badge read (10 s throttle, tick-served
    // if deferred); the pill flips to unlocked only once Core has
    // reported maturity — unlike matching the floored text, which holds
    // at BOTH H+1 and H+2 and proved nothing about the tip.
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Home);
    wait_home_future_label(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "the future row's pill flips to unlocked",
        Duration::from_secs(120),
        "Future unlocked",
    );
    // Re-enter Futures: `enter_futures` re-fetches the locks and the
    // spendable flag lands.
    navigate(&app, &appvm, &pump, Some(&*send_vm), Screen::Futures);
    wait_incoming_countdown(
        &app,
        &appvm,
        &pump,
        Some(&*send_vm),
        "Spendable (N−1 blocks past confirmation)",
        Duration::from_secs(120),
        |t| t == "Spendable",
    );

    mark("send phase: done (plain + future sends end-to-end)");
    let _ = &appvm;
}

// ---------------------------------------------------------------------------
// the test

#[test]
fn send_live_plain_and_future() {
    init_no_event_loop();

    // CHILD mode: the parent re-executed this binary for the phase
    // (`RL_SEND_PHASE` set; the harness is already up). Run it, exit with
    // its outcome (a failure panics → non-zero exit).
    if let Ok(p) = std::env::var("RL_SEND_PHASE") {
        let phase: u8 = p.parse().unwrap_or_default();
        let dir = PathBuf::from(std::env::var("RL_SEND_DIR").unwrap_or_default());
        assert_eq!(phase, 1, "unknown RL_SEND_PHASE {phase}");
        send_phase(&dir);
        return;
    }

    // PARENT mode: bring the harness up (decision 2: down at the end / on
    // any panic), run the phase child, take it down.
    let connect = match bring_up() {
        Some(ports) => ports,
        None => return,
    };
    let _guard = HarnessDown;

    let dir = temp_dir("send", "send-phase");
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}"));
    let out = Command::new(exe)
        .arg("send_live_plain_and_future")
        .arg("--exact")
        .arg("--nocapture")
        .env("RL_SEND_PHASE", "1")
        .env("RL_SEND_DIR", &dir)
        .output()
        .unwrap_or_else(|e| panic!("spawn the phase child: {e}"));
    if !out.status.success() {
        // Full child logs to files (the trace runs long); the panic names
        // the paths so the operator reads them directly.
        let so = std::env::temp_dir().join("rl-gui-send-live-child.stdout.log");
        let se = std::env::temp_dir().join("rl-gui-send-live-child.stderr.log");
        let _ = std::fs::write(&so, &out.stdout);
        let _ = std::fs::write(&se, &out.stderr);
        panic!(
            "send phase failed (exit {:?}); FULL child logs: {} and {}\n--- child stdout (tail) ---\n{}\n--- child stderr (tail) ---\n{}",
            out.status.code(),
            so.display(),
            se.display(),
            tail(&out.stdout, 60),
            tail(&out.stderr, 60)
        );
    }
    let _ = connect;
    mark("send live: green (harness down by the guard)");
}
