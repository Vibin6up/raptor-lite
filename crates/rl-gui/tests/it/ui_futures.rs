//! Futures screen UI test (P5-B1-4, PLAN §7.2): a height-locked and a
//! time-locked fake lock render the right rule text; `confirmed_height` 100,
//! `maturity` 10 at tip 105 shows "5 blocks"; an unconfirmed lock shows the
//! waiting state; the countdown changes when the fake tip advances; and the
//! incoming/outgoing split is each lock's own `FutureDirection` (P6-FUT-1/2):
//! an outgoing row lands in the outgoing section carrying its recipient
//! (short form + full for hover), an incoming row carries none. Also: a
//! matured incoming lock shows "Spendable", and an incoming-only wallet shows
//! an empty Outgoing section.
//!
//! Node-less: the screen never talks to a `Core` itself — the fetch arrives
//! through the pump's `VmResult`s, so the tests feed it straight into the
//! app VM via [`AppVm::apply_futures`] (exactly what the command thread
//! delivers). No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use crate::support::input::{click, press_key, type_into};
use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
use rl_core::Txid;
use rl_core::api::{FutureDirection, FutureLock, TxStatus, TxSummary};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::{Key, PointerEventButton};

// ── fixtures ────────────────────────────────────────────────────────────────

fn txid(n: u8) -> Txid {
    let mut b = [0u8; 32];
    b[31] = n;
    Txid::from_stored(b)
}

/// The full lock fixture: every field, so the section tests can pick any
/// combination of spendable / direction / recipient.
#[allow(clippy::too_many_arguments)] // 9-field fixture; the wrappers below keep call sites small
fn lock_full(
    tx: u8,
    amount_sats: u64,
    maturity: Option<i32>,
    lock_time: Option<i32>,
    confirmed_height: Option<u32>,
    confirmed_time: Option<i64>,
    spendable: bool,
    direction: FutureDirection,
    recipient: Option<String>,
) -> FutureLock {
    FutureLock {
        txid: txid(tx),
        amount_sats,
        maturity,
        lock_time,
        confirmed_height,
        confirmed_time,
        spendable,
        direction,
        recipient,
    }
}

/// A future lock fixture (`confirmed_height`/`confirmed_time` `None` =
/// unconfirmed — the "waiting for confirmation" state): incoming, not
/// spendable, no recipient.
fn lock(
    tx: u8,
    amount_sats: u64,
    maturity: Option<i32>,
    lock_time: Option<i32>,
    confirmed_height: Option<u32>,
    confirmed_time: Option<i64>,
) -> FutureLock {
    lock_full(
        tx,
        amount_sats,
        maturity,
        lock_time,
        confirmed_height,
        confirmed_time,
        false,
        FutureDirection::Incoming,
        None,
    )
}

/// An outgoing lock fixture (P6-FUT-2): a future sent FOR another address —
/// direction Outgoing, its recipient set, never spendable by us.
fn outgoing(
    tx: u8,
    amount_sats: u64,
    maturity: Option<i32>,
    lock_time: Option<i32>,
    confirmed_height: Option<u32>,
    confirmed_time: Option<i64>,
    recipient: &str,
) -> FutureLock {
    lock_full(
        tx,
        amount_sats,
        maturity,
        lock_time,
        confirmed_height,
        confirmed_time,
        false,
        FutureDirection::Outgoing,
        Some(recipient.to_owned()),
    )
}

/// A matured incoming lock: the ledger's flag says spendable (a trigger has
/// fired at the current tip).
fn spendable_incoming(
    tx: u8,
    amount_sats: u64,
    maturity: Option<i32>,
    confirmed_height: Option<u32>,
) -> FutureLock {
    lock_full(
        tx,
        amount_sats,
        maturity,
        None,
        confirmed_height,
        Some(1_700_000_000),
        true,
        FutureDirection::Incoming,
        None,
    )
}

/// A futures-history row (P6-X130): a mined future transaction.
fn hist_tx(id: u8, timestamp: i64, net: i64) -> TxSummary {
    TxSummary {
        txid: txid(id),
        height: Some(100 + id as u32),
        timestamp,
        status: TxStatus::Confirmed,
        net_sats: net,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward: None,
        kind: Default::default(),
        issue: None,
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

/// One section of the screen as strings: `(amount, recipient, recipient_full,
/// rule, countdown)` per row.
fn section(app: &rl_gui::App, outgoing: bool) -> Vec<(String, String, String, String, String)> {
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
            r.recipient.as_str().to_owned(),
            r.recipient_full.as_str().to_owned(),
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
    // maturity 10 → 4 blocks left (the spend lands in the NEXT block —
    // review C3).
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
        Vec::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1, "one incoming row");
    assert_eq!(incoming[0].0, "1.50 RTM", "the amount renders");
    assert_eq!(
        incoming[0].3, "Unlocks 10 blocks after confirmation",
        "the height rule in words"
    );
    assert_eq!(
        incoming[0].4, "in 4 blocks",
        "10 − (105 + 1 − 100) blocks left"
    );
    assert_eq!(incoming[0].1, "", "an incoming row names no recipient");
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
        Vec::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1, "one incoming row");
    assert_eq!(incoming[0].0, "2.00 RTM", "the amount renders");
    assert_eq!(
        incoming[0].3, "Unlocks 1 d after confirmation",
        "the time rule in words"
    );
    assert_eq!(incoming[0].4, "in 23 h", "86400 − 3600 s left ≈ 23 h");
}

// ── 3. an unconfirmed lock waits (no countdown until confirmation) ─────────

#[test]
fn unconfirmed_lock_shows_waiting_state() {
    let (app, vm) = app_on_futures();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![lock(3, 50_000_000, Some(5), None, None, None)],
        105,
        Vec::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].3, "Unlocks 5 blocks after confirmation");
    assert_eq!(
        incoming[0].4, "waiting for confirmation",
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
        Vec::new(),
    );
    assert_eq!(section(&app, false)[0].4, "in 4 blocks");

    // One more block mined: the height countdown drops by one.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(106));
    assert_eq!(section(&app, false)[0].4, "in 3 blocks");

    // …and again. At tip 109 the raw count is zero (the spend lands in
    // block 110, past the tip): the floor keeps the smallest step —
    // "in 1 block" (review C3), the singular form (P5-A3-F1 decision 5).
    vm.lock().expect("vm lock").handle_flush(&tip_flush(109));
    assert_eq!(section(&app, false)[0].4, "in 1 block");
}

// ── 5. happy path: both sections, the split is the direction field ─────────

#[test]
fn both_sections_happy_path() {
    let (app, vm) = app_on_futures();

    // The time lock's countdown is against the REAL wall clock (the VM's
    // reference starts at construction — test 2's pattern): confirm it one
    // hour ago so 23 h remain of the 24 h window.
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![
            // Our future sent FOR another address → outgoing, names the
            // recipient (short form + full for hover).
            outgoing(
                1,
                200_000_000,
                Some(10),
                None,
                Some(100),
                Some(now),
                "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
            ),
            // Their lock pays us → incoming (no recipient).
            lock(
                2,
                150_000_000,
                None,
                Some(86_400),
                Some(100),
                Some(now - 3600),
            ),
        ],
        105,
        Vec::new(),
    );

    let outgoing = section(&app, true);
    assert_eq!(outgoing.len(), 1, "one outgoing row");
    assert_eq!(outgoing[0].0, "2.00 RTM");
    assert_eq!(
        outgoing[0].1, "RM8DtK…Qg5UFh",
        "the recipient in short form"
    );
    assert_eq!(
        outgoing[0].2, "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
        "the full address for hover"
    );
    assert_eq!(
        outgoing[0].3, "Unlocks 10 blocks after confirmation",
        "the unlock rule"
    );
    assert_eq!(
        outgoing[0].4, "in 4 blocks",
        "countdown from the confirming block (the spend lands in the next one — review C3)"
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1, "one incoming row");
    assert_eq!(incoming[0].0, "1.50 RTM");
    assert_eq!(incoming[0].1, "", "incoming names no recipient");
    assert_eq!(incoming[0].3, "Unlocks 1 d after confirmation");
    assert_eq!(incoming[0].4, "in 23 h");
}

// ── 6. incoming-only wallet: the Outgoing section stays empty ──────────────

#[test]
fn incoming_only_shows_empty_outgoing() {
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
        Vec::new(),
    );

    assert_eq!(section(&app, false).len(), 1, "the incoming row renders");
    assert!(
        section(&app, true).is_empty(),
        "an incoming-only wallet has no outgoing rows"
    );
}

// ── 7. a matured incoming lock shows "Spendable" (Core's flag) ─────────────

#[test]
fn matured_incoming_lock_is_spendable() {
    let (app, vm) = app_on_futures();

    // Maturity 10, confirmed at 100, tip 115: the trigger has fired (100 +
    // 10 ≤ 115), so the ledger's flag says spendable — the screen mirrors it
    // instead of guessing from the tip.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(115));
    vm.lock().expect("vm lock").apply_futures(
        vec![spendable_incoming(1, 150_000_000, Some(10), Some(100))],
        115,
        Vec::new(),
    );

    let incoming = section(&app, false);
    assert_eq!(incoming.len(), 1, "one incoming row");
    assert_eq!(incoming[0].0, "1.50 RTM");
    assert_eq!(
        incoming[0].4, "Spendable",
        "the matured lock takes Core's flag, whatever the tip"
    );
    assert!(section(&app, true).is_empty(), "no outgoing rows");
}

// ── 8. an empty wallet: both sections show their empty state ───────────────

#[test]
fn empty_wallet_shows_empty_sections() {
    let (app, vm) = app_on_futures();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock()
        .expect("vm lock")
        .apply_futures(Vec::new(), 105, Vec::new());

    assert!(section(&app, false).is_empty(), "no incoming rows");
    assert!(section(&app, true).is_empty(), "no outgoing rows");
}

// ── P6-X76a: one "Send a future" button near the top opens Send ───────────

/// One layout pass (the send-form UI tests' flush).
fn flush() {
    slint::platform::update_timers_and_animations();
}

/// P6-X76a item 1 (replaces P6-UI2d's two empty-state links): the page has
/// ONE "Send a future", a button beside the title, whether the sections are
/// empty or not; none sits under Incoming or Outgoing. A pointer click on
/// it opens Send. Red before P6-X76a: two text links, one per empty
/// section, and none once both sections had rows.
#[test]
fn one_send_a_future_button_opens_send() {
    let (app, vm) = app_on_futures();
    let now = 1_700_000_000i64;
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    for locks in [
        Vec::new(),
        vec![
            lock(1, 150_000_000, Some(10), None, Some(100), Some(now - 3_600)),
            outgoing(
                2,
                400_000_000,
                Some(10),
                None,
                Some(100),
                Some(now - 3_600),
                "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
            ),
        ],
    ] {
        let rows = locks.len();
        vm.lock()
            .expect("vm lock")
            .apply_futures(locks, 105, Vec::new());
        flush();
        let found: Vec<ElementHandle> =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Send a future").collect();
        assert_eq!(found.len(), 1, "{rows} rows: one Send a future on the page");
        assert!(
            ElementHandle::find_by_element_id(app.as_ref(), "FuturesScreen::send-future-btn")
                .next()
                .is_some(),
            "{rows} rows: it is the button near the top"
        );
    }

    let button = ElementHandle::find_by_accessible_label(app.as_ref(), "Send a future")
        .next()
        .expect("the button");
    button.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "the button opened Send"
    );
}

// ── P5-V-F6 (F3): at 480×360 every row grows to its narrow stack ───────────

/// P5-V-F6 (F3): the narrow layout used to compress the rows (the Flickable
/// column is sized to the viewport in Slint 1.18.1, and the rows sat at the
/// s8 min while their narrow stack — padding + amount + rule + countdown —
/// was taller), so the countdown SPILLED out of its row: "in 4 blocks" ran
/// into the next row and "waiting for confirmation" touched the "Outgoing"
/// heading (futures-*-480x360 shots). Now each row takes
/// `self.preferred-height` (the wrap-aware stack height) and the Flickable
/// scrolls instead. Measured at 480×360 (the card's minimum window) AND
/// 1024×700: each row's countdown bottom ≤ the next element's top (the
/// section heading for a section's last row, or its own row's bottom for
/// the last row of the screen), and the heading→first-row gap keeps the s3
/// rhythm (≤ s3; before, ~40 px under "Incoming"). P5-FX-002a: below 720 px
/// the top bar pushes the column down — with this fixture (one row per
/// section) both rows sit above the 360 px fold at both sizes, but at 480×360
/// the outgoing row's countdown dips below it (skipped by the
/// accessibility search).
#[test]
fn futures_rows_grow_to_fit_the_narrow_stack() {
    let (app, vm) = app_on_futures();

    // One confirmed incoming row (→ "in 4 blocks") and one outgoing row
    // whose double-trigger rule wraps to two lines at 480 (and which carries
    // a recipient line — P6-FUT-2): the column overflows the 360 px
    // viewport (the outgoing row's countdown dips below the fold), so the
    // Flickable must scroll rather than compress.
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock().expect("vm lock").apply_futures(
        vec![
            lock(1, 150_000_000, Some(10), None, Some(100), Some(now - 3_600)),
            outgoing(
                2,
                400_000_000,
                Some(10),
                Some(7_200),
                Some(100),
                Some(now - 3_600),
                "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
            ),
        ],
        105,
        Vec::new(),
    );
    assert_eq!(section(&app, false).len(), 1, "one incoming row");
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
        // P6-G33: the countdown's name now carries its own text ("Lock countdown
        // in 5 blocks"), so collect every countdown sharing a string; one exact-match
        // search returns all of them, and distinct strings are searched in row order
        // (incoming, then outgoing) so counts[0]/counts[1] keep their geometric roles.
        let mut seen = std::collections::HashSet::new();
        let mut counts: Vec<_> = Vec::new();
        for r in section(&app, false)
            .iter()
            .chain(section(&app, true).iter())
        {
            let cd = &r.4; // the row's countdown text
            if seen.insert(cd.clone()) {
                counts.extend(ElementHandle::find_by_accessible_label(
                    app.as_ref(),
                    &format!("Lock countdown {cd}"),
                ));
            }
        }
        // P5-FX-002a: below 720 px the top bar pushes the column down —
        // both ROWS still sit above the 360 px fold, but the outgoing row's
        // countdown (the row's lowest line) dips below it and the
        // accessibility search skips it; at 1024×700 both countdowns are
        // found.
        let want_counts = if w < 720.0 { 1 } else { 2 };
        assert_eq!(rows.len(), 2, "both rows render at this size");
        assert_eq!(
            counts.len(),
            want_counts,
            "the countdowns found at this size"
        );

        // Column order: [Incoming heading, row 1, Outgoing heading, row 2].
        // Row 1's (incoming) countdown must sit above the Outgoing heading's
        // top; row 2's (outgoing, the screen's last row) must fit INSIDE its
        // row.
        assert!(
            bottom(&counts[0]) <= top(&outgoing_h) + 0.5,
            "{w}x{h}: the incoming countdown bottom {:.1} crosses the Outgoing heading's top {:.1} (the spill)",
            bottom(&counts[0]),
            top(&outgoing_h)
        );
        if counts.len() == 2 {
            assert!(
                bottom(&counts[1]) <= bottom(&rows[1]) + 0.5,
                "{w}x{h}: the outgoing countdown bottom {:.1} runs past its row's bottom {:.1}",
                bottom(&counts[1]),
                bottom(&rows[1])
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

// ── P6-X130: the history ────────────────────────────────────────────────────

/// Pump the loop a tick: fire timers + change handlers so route and layout
/// settle.
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// The owner's rc3f: a section without a lock hides, and with none at all one
/// line says so; "See all" opens Activity with only futures on.
#[test]
fn empty_sections_hide_and_see_all_opens_only_futures() {
    const NONE: &str =
        "No actively locked futures transactions detected for the addresses in this wallet";
    let (app, vm) = app_on_futures();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    let shown = |label: &str| {
        pump();
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .is_some()
    };
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock()
        .expect("vm lock")
        .apply_futures(vec![], 105, Vec::new());
    assert!(shown(NONE));
    assert!(!shown("Incoming locks") && !shown("Outgoing locks"));
    assert!(!shown("See all"), "nothing to see");

    vm.lock().expect("vm lock").apply_futures(
        vec![lock(
            1,
            150_000_000,
            Some(10),
            None,
            Some(100),
            Some(now - 3_600),
        )],
        105,
        (0..7)
            .map(|i| hist_tx(9 - i, 1_700_000_009 - i64::from(i), 100))
            .collect(),
    );
    assert!(!shown(NONE));
    assert!(shown("Incoming locks") && !shown("Outgoing locks"));
    let rows =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details").count();
    assert_eq!(rows, 5, "the five newest");

    // An old search on Activity is cleared by "See all".
    vm.lock().expect("vm lock").nav_to(Screen::Activity);
    pump();
    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "Search labels")
        .next()
        .expect("the search box");
    type_into(app.as_ref(), &search, "old");
    assert_eq!(app.global::<rl_gui::Activity>().get_label_query(), "old");
    vm.lock().expect("vm lock").nav_to(Screen::Futures);
    pump();
    ElementHandle::find_by_accessible_label(app.as_ref(), "See all")
        .next()
        .expect("See all")
        .mock_single_click(PointerEventButton::Left);
    pump();
    let a = app.global::<rl_gui::Activity>();
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Activity);
    assert_eq!(
        (a.get_kind_rtm(), a.get_kind_futures(), a.get_kind_assets()),
        (false, true, false)
    );
    assert_eq!(a.get_label_query(), "", "no search");
}

/// P6-X130: the history rows render below the Outgoing section.
#[test]
fn history_rows_render_below_outgoing() {
    let (app, vm) = app_on_futures();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").apply_futures(
        vec![outgoing(
            4,
            400_000_000,
            Some(10),
            None,
            Some(100),
            Some(now - 3_600),
            "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh",
        )],
        105,
        vec![
            hist_tx(3, 1_700_000_003, 100),
            hist_tx(2, 1_700_000_002, -200),
            hist_tx(1, 1_700_000_001, 300),
        ],
    );
    pump();

    let rows: Vec<ElementHandle> =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details").collect();
    assert_eq!(rows.len(), 3, "the three history rows render");

    let out_y = ElementHandle::find_by_accessible_label(app.as_ref(), "Outgoing locks")
        .next()
        .expect("the Outgoing heading")
        .absolute_position()
        .y;
    for r in &rows {
        assert!(
            r.absolute_position().y > out_y,
            "a history row (top y {:.0}) sits above the Outgoing heading (top y {:.0})",
            r.absolute_position().y,
            out_y
        );
    }
}

/// P6-X130: an empty history reads "No futures yet" and shows no rows.
#[test]
fn empty_history_reads_no_futures_yet() {
    let (app, vm) = app_on_futures();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock()
        .expect("vm lock")
        .apply_futures(vec![], 105, Vec::new());
    pump();

    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No futures yet")
            .next()
            .is_some(),
        "the empty sentence"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
            .collect::<Vec<_>>()
            .is_empty(),
        "no history rows when the history is empty"
    );
}

/// P6-X130: clicking a history row opens the transaction page; Back returns
/// to Futures.
#[test]
fn history_row_click_opens_tx_detail_and_back_returns() {
    let (app, vm) = app_on_futures();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    vm.lock().expect("vm lock").handle_flush(&tip_flush(105));
    vm.lock()
        .expect("vm lock")
        .apply_futures(vec![], 105, vec![hist_tx(1, 1_700_000_001, 300)]);
    pump();

    let row = ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
        .next()
        .expect("the history row");
    click(app.as_ref(), &row);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the row opens the transaction page"
    );

    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Futures.discriminant(),
        "Back returns to Futures"
    );
}
