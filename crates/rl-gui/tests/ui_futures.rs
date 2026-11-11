//! Futures screen UI test (P5-B1-4, PLAN §7.2): a height-locked and a
//! time-locked fake lock render the right rule text; `confirmed_height` 100,
//! `maturity` 10 at tip 105 shows "5 blocks"; an unconfirmed lock shows the
//! waiting state; the countdown changes when the fake tip advances; and an
//! outgoing lock (our own future send — creating-tx net < 0) lands in the
//! outgoing section while a received one stays incoming.
//!
//! Node-less: the screen never talks to a `Core` itself — the fetch arrives
//! through the pump's `VmResult`s, so the tests feed it straight into the
//! app VM via [`AppVm::apply_futures`] (exactly what the command thread
//! delivers). No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::init_no_event_loop;
use rl_core::Txid;
use rl_core::api::FutureLock;
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;

// ── fixtures ────────────────────────────────────────────────────────────────

fn txid(n: u8) -> Txid {
    let mut b = [0u8; 32];
    b[31] = n;
    Txid::from_stored(b)
}

/// A future lock fixture (`confirmed_height`/`confirmed_time` `None` =
/// unconfirmed — the "waiting for confirmation" state).
fn lock(
    tx: u8,
    amount_sats: u64,
    maturity: Option<i32>,
    lock_time: Option<i32>,
    confirmed_height: Option<u32>,
    confirmed_time: Option<i64>,
) -> FutureLock {
    FutureLock {
        txid: txid(tx),
        amount_sats,
        maturity,
        lock_time,
        confirmed_height,
        confirmed_time,
        spendable: false,
    }
}

fn tip_flush(height: u32) -> UiFlush {
    UiFlush {
        tip: Some(TipInfo {
            height,
            hash: rl_core::BlockHash::of(&[9]),
            chainlocked: true,
        }),
        ..Default::default()
    }
}

/// The app on Futures with the VM wired (node-less: no `Core`).
fn app_on_futures() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Futures,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Futures.discriminant(),
        "the route mirror shows Futures"
    );
    (app, vm)
}

/// One section of the screen as strings: `(amount, rule, countdown)` per row.
fn section(app: &rl_gui::App, outgoing: bool) -> Vec<(String, String, String)> {
    let g = app.global::<rl_gui::Futures>();
    let model = if outgoing {
        g.get_outgoing()
    } else {
        g.get_incoming()
    };
    let mut out = Vec::new();
    for i in 0..model.row_count() {
        let r = model.row_data(i).expect("the row exists");
        out.push((
            r.amount.as_str().to_owned(),
            r.rule.as_str().to_owned(),
            r.countdown.as_str().to_owned(),
        ));
    }
    out
}

// ── 1. a height-locked lock: rule text + the "5 blocks" countdown ──────────

#[test]
fn height_lock_renders_rule_and_countdown() {
    let (app, vm) = app_on_futures();

    // Tip 105 first (a `Tip` flush), then the fetch result: confirmed 100,
    // maturity 10 → 5 blocks left.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![lock(
            1,
            150_000_000,
            Some(10),
            None,
            Some(100),
            Some(1_700_000_000),
        )],
        105,
        HashMap::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1, "one incoming row");
    assert_eq!(incoming[0].0, "1.5 RTM", "the amount renders");
    assert_eq!(
        incoming[0].1, "Unlocks 10 blocks after confirmation",
        "the height rule in words"
    );
    assert_eq!(incoming[0].2, "in 5 blocks", "10 − (105 − 100) blocks left");
    assert!(section(&app, true).is_empty(), "no outgoing rows yet");
}

// ── 2. a time-locked lock renders the time rule text ───────────────────────

#[test]
fn time_lock_renders_rule_and_countdown() {
    let (app, vm) = app_on_futures();

    // Confirmed 1 h ago with a 1-day lock: 23 h left — a long, stable window
    // (the wall clock moving a second or two cannot change the string).
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![lock(
            2,
            200_000_000,
            None,
            Some(86_400),
            Some(100),
            Some(now - 3600),
        )],
        105,
        HashMap::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1, "one incoming row");
    assert_eq!(incoming[0].0, "2 RTM", "the amount renders");
    assert_eq!(
        incoming[0].1, "Unlocks 1 d after confirmation",
        "the time rule in words"
    );
    assert_eq!(incoming[0].2, "in 23 h", "86400 − 3600 s left ≈ 23 h");
}

// ── 3. an unconfirmed lock waits (no countdown until confirmation) ─────────

#[test]
fn unconfirmed_lock_shows_waiting_state() {
    let (app, vm) = app_on_futures();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![lock(3, 50_000_000, Some(5), None, None, None)],
        105,
        HashMap::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].1, "Unlocks 5 blocks after confirmation");
    assert_eq!(
        incoming[0].2, "waiting for confirmation",
        "no countdown before the confirming block"
    );
}

// ── 4. the countdown changes when the fake tip advances ────────────────────

#[test]
fn countdown_changes_when_tip_advances() {
    let (app, vm) = app_on_futures();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![lock(
            1,
            150_000_000,
            Some(10),
            None,
            Some(100),
            Some(1_700_000_000),
        )],
        105,
        HashMap::new(),
    );
    assert_eq!(section(&app, false)[0].2, "in 5 blocks");

    // One more block mined: the height countdown drops by one.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(106));
    assert_eq!(section(&app, false)[0].2, "in 4 blocks");

    // …and again (the singular form — P5-A3-F1 decision 5).
    vm.lock().expect("vm lock").handle_flush(&tip_flush(109));
    assert_eq!(section(&app, false)[0].2, "in 1 block");
}

// ── 5. the incoming/outgoing split (creating-tx net decides) ───────────────

#[test]
fn outgoing_split_by_creating_tx_net() {
    let (app, vm) = app_on_futures();

    let mut nets = HashMap::new();
    nets.insert(txid(1), -200_000_000i64); // our own future send → outgoing
    nets.insert(txid(2), 150_000_000i64); // their lock pays us → incoming
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![
            lock(
                1,
                200_000_000,
                Some(10),
                None,
                Some(100),
                Some(1_700_000_000),
            ),
            lock(
                2,
                150_000_000,
                None,
                Some(86_400),
                Some(100),
                Some(1_700_000_000),
            ),
            // Net unknown (absent) → incoming, conservative.
            lock(3, 50_000_000, Some(1), None, Some(100), Some(1_700_000_000)),
        ],
        105,
        nets,
    );

    let outgoing = section(&app, true);
    assert_eq!(outgoing.len(), 1, "only our own send is outgoing");
    assert_eq!(outgoing[0].0, "2 RTM");

    let incoming = section(&app, false);
    assert_eq!(
        incoming.len(),
        2,
        "received + unknown-nets locks stay incoming"
    );
    assert_eq!(incoming[0].0, "1.5 RTM");
    assert_eq!(incoming[1].0, "0.5 RTM");
}

// ── 6. an empty wallet: both sections show their empty state ───────────────

#[test]
fn empty_wallet_shows_empty_sections() {
    let (app, vm) = app_on_futures();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock()
        .expect("vm lock")
        .apply_futures(Vec::new(), 105, HashMap::new());

    assert!(section(&app, false).is_empty(), "no incoming rows");
    assert!(section(&app, true).is_empty(), "no outgoing rows");
}
