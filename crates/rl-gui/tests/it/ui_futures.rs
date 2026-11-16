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

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Txid;
use rl_core::api::{FutureDirection, FutureLock};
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
        direction: FutureDirection::Incoming,
        recipient: None,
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

// ── P5-V-F6 (F3): at 480×360 every row grows to its narrow stack ───────────

/// P5-V-F6 (F3): the narrow layout used to compress the rows (the Flickable
/// column is sized to the viewport in Slint 1.18.1, and the rows sat at the
/// s8 min while their narrow stack — padding + amount + rule + countdown —
/// was taller), so the countdown SPILLED out of its row: "in 5 blocks" ran
/// into the next row and "waiting for confirmation" touched the "Outgoing"
/// heading (futures-*-480x360 shots). Now each row takes
/// `self.preferred-height` (the wrap-aware stack height) and the Flickable
/// scrolls instead. Measured at 480×360 (the card's minimum window) AND
/// 1024×700: each row's countdown bottom ≤ the next element's top (the next
/// row, or the section heading for a section's last row), and the
/// heading→first-row gap keeps the s3 rhythm (≤ s3; before, ~40 px under
/// "Incoming"). P5-FX-002a: below 720 px the top bar pushes the column
/// down, so at 480×360 the outgoing row itself sits below the fold (two of
/// the three rows measurable); at 1024×700 (rail in flow, no top bar) all
/// three render.
#[test]
fn futures_rows_grow_to_fit_the_narrow_stack() {
    let (app, vm) = app_on_futures();

    // The shots/futures.rs fixture shape: two incoming rows (confirmed →
    // "in 5 blocks"; unconfirmed → "waiting for confirmation") and one
    // outgoing row whose double-trigger rule wraps to two lines at 480 —
    // the column then overflows the 360 px viewport, so the Flickable must
    // scroll rather than compress.
    let now = 1_700_000_000i64;
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    let l3 = lock(
        3,
        400_000_000,
        Some(10),
        Some(7_200),
        Some(100),
        Some(now - 3_600),
    );
    let mut nets = HashMap::new();
    nets.insert(l3.txid, -400_000_000i64);
    vm.lock().expect("vm lock").apply_futures(
        vec![
            lock(1, 150_000_000, Some(10), None, Some(100), Some(now - 3_600)),
            lock(2, 25_000_000, None, Some(7_200), None, None),
            l3,
        ],
        105,
        nets,
    );
    assert_eq!(section(&app, false).len(), 2, "two incoming rows");
    assert_eq!(section(&app, true).len(), 1, "one outgoing row");

    let top = |el: &ElementHandle| el.absolute_position().y;
    let bottom = |el: &ElementHandle| top(el) + el.size().height;

    for (w, h) in [(480.0_f32, 360.0), (1024.0_f32, 700.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        for _ in 0..8 {
            slint::platform::update_timers_and_animations();
        }

        let incoming_h = ElementHandle::find_by_accessible_label(app.as_ref(), "Incoming locks")
            .next()
            .expect("the Incoming heading");
        let outgoing_h = ElementHandle::find_by_accessible_label(app.as_ref(), "Outgoing locks")
            .next()
            .expect("the Outgoing heading");
        let rows: Vec<_> =
            ElementHandle::find_by_element_id(app.as_ref(), "FuturesScreen::incoming-row")
                .chain(ElementHandle::find_by_element_id(
                    app.as_ref(),
                    "FuturesScreen::outgoing-row",
                ))
                .collect();
        let counts: Vec<_> =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Lock countdown").collect();
        // P5-FX-002a: the narrow-window top bar pushes the column down, so
        // at 480x360 the outgoing row (row 3) sits below the 360 px fold
        // and only two render; at 1024x700 the rail is in flow (no top bar)
        // and all three do.
        let want_rows = if w < 720.0 { 2 } else { 3 };
        assert_eq!(
            rows.len(),
            want_rows,
            "three rows (two at the minimum fold)"
        );
        // The outgoing row's countdown may sit BELOW the 360 px fold at the
        // minimum size (the row is at y≈341, its countdown lower still) —
        // then the accessibility search returns 2; at 1024×700 all three.
        assert!(
            (2..=3).contains(&counts.len()),
            "two or three countdowns found"
        );

        // Column order: [Incoming heading, row 1, row 2, Outgoing heading,
        // row 3]. Row i's countdown must sit above the NEXT element's top
        // (row 1 → row 2's top; row 2 → the Outgoing heading's top).
        let mut seq: Vec<ElementHandle> = vec![
            incoming_h.clone(),
            rows[0].clone(),
            rows[1].clone(),
            outgoing_h.clone(),
        ];
        if rows.len() == 3 {
            seq.push(rows[2].clone());
        }
        for (i, next_idx) in [2usize, 3].into_iter().enumerate() {
            let next = &seq[next_idx];
            assert!(
                bottom(&counts[i]) <= top(next) + 0.5,
                "{w}x{h}: countdown {i} bottom {:.1} crosses the next element's top {:.1} (the spill)",
                bottom(&counts[i]),
                top(next)
            );
        }
        if counts.len() == 3 {
            // All three measurable (1024×700): the last countdown fits
            // INSIDE its row.
            assert!(
                bottom(&counts[2]) <= bottom(&rows[2]) + 0.5,
                "{w}x{h}: the last countdown bottom {:.1} runs past its row's bottom {:.1}",
                bottom(&counts[2]),
                bottom(&rows[2])
            );
        }

        // Heading → first row: the s2/s3 rhythm (the column's spacing is s3
        // = 12 px; before, ~40 px under "Incoming" at 480).
        assert!(
            top(&rows[0]) - bottom(&incoming_h) <= 12.5,
            "{w}x{h}: heading-to-first-row gap {:.1} px — the s3 rhythm",
            top(&rows[0]) - bottom(&incoming_h)
        );
    }
}
