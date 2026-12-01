//! Activity screen UI test (P5-B1-2, PLAN §7.2): filters switch; a
//! `TxChanged` flush updates a row's badge; 450 fake history rows across
//! three pages with three shared timestamps load without duplicates; a
//! 5,000-row history stays fast at the VM level (the render frame budget is
//! P5-G's UI smoke); a future row shows its unlock countdown; an asset row
//! shows its asset name; the "Confirmed N" badge carries the confirmation
//! COUNT (Claude 11-10: Home leaves the label empty — this screen does not).
//!
//! Node-less: the activity screen never talks to a `Core` itself — pages
//! arrive through the pump's `VmResult`s, so the tests feed them straight
//! into the app VM via [`AppVm::apply_activity_page`] / [`AppVm::apply_aux`]
//! (exactly what the command thread delivers). No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use rl_core::api::{AssetBalance, FutureDirection, FutureLock, TxKind, TxStatus, TxSummary};
use rl_core::{AssetMeta, BlockHash, Txid};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};

use crate::support::input::{click as click_el, press_key};

// ── fixtures ────────────────────────────────────────────────────────────────

fn tx(id: u32, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
    tx_h(id, 1_000 + id, timestamp, status, net)
}

fn tx_h(id: u32, height: u32, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[(id & 0xff) as u8, ((id >> 8) & 0xff) as u8]),
        height: Some(height),
        timestamp,
        status,
        net_sats: net,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward: None,
        kind: Default::default(),
        issue: None,
    }
}

fn tx_label(id: u32, timestamp: i64, status: TxStatus, net: i64, label: &str) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[(id & 0xff) as u8, ((id >> 8) & 0xff) as u8]),
        height: Some(1_000 + id),
        timestamp,
        status,
        net_sats: net,
        label: Some(label.to_owned()),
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
            hash: BlockHash::of(&[9]),
            chainlocked: true,
        }),
        ..Default::default()
    }
}

/// A future lock: confirmed `confirmed_age` seconds ago, locked for
/// `lock_secs` (Core's `lockTime` is a DURATION from the confirming block).
fn future_lock(id: u32, confirmed_age: i64, lock_secs: i64) -> FutureLock {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    FutureLock {
        txid: Txid::of(&[(id & 0xff) as u8, ((id >> 8) & 0xff) as u8]),
        amount_sats: 2_000_000_000,
        maturity: None,
        lock_time: Some(lock_secs as i32),
        confirmed_height: Some(1_900),
        confirmed_time: Some(now - confirmed_age),
        spendable: false,
        direction: FutureDirection::Incoming,
        recipient: None,
    }
}

fn coin(asset_id: &str, name: &str) -> AssetBalance {
    AssetBalance {
        asset_id: asset_id.to_owned(),
        meta: Some(AssetMeta {
            name: name.to_owned(),
            decimals: 8,
            unique: false,
        }),
        balance: 5_000_000_000,
        unique_ids: vec![],
    }
}

/// The app on Activity with the VM wired (node-less: no `Core`).
fn app_on_activity() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Activity,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Activity.discriminant(),
        "the route mirror shows Activity"
    );
    (app, vm)
}

fn activity(app: &rl_gui::App) -> rl_gui::Activity<'_> {
    app.global::<rl_gui::Activity>()
}

// ── 1. empty state → page → the "Confirmed N" count badge ──────────────────

#[test]
fn activity_empty_then_confirmed_count_badge() {
    let (app, vm) = app_on_activity();

    // The empty state renders first (like Home: a line, never an error).
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_some(),
        "the empty state renders before any row"
    );

    // The tip arrives (drives the confirmation counts), then a page.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx(1, 300, TxStatus::Confirmed, -150_000_000),
            tx(2, 200, TxStatus::Final, 40_000_000),
            tx(3, 400, TxStatus::Unconfirmed, 25_000_000),
        ],
    );

    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 3, "the three rows render");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_none(),
        "rows replace the empty state"
    );
    // Newest first: t=400 leads. Mined under tip 2_000 at height 1_003 —
    // hundreds of blocks deep, so the count already reached six: "Confirmed".
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Confirmed,
        "six-plus confs → the Confirmed badge"
    );
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "Confirmed",
        "the bare word once confirmed"
    );

    // A mined tx at height 1_997 under tip 2_000: four confirmations —
    // still counting toward six → "Unconfirmed 4/6" (P6-BADGE-2 folds the
    // count into the badge word).
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[tx_h(7, 1_997, 350, TxStatus::Confirmed, 100_000_000)],
    );
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 4, "the new row upserts in");
    let confirmed = rows.row_data(1).expect("row 1").clone();
    assert_eq!(
        confirmed.badge_status,
        rl_gui::BadgeStatus::Pending,
        "four of six → still counting"
    );
    assert_eq!(
        confirmed.badge_label.as_str(),
        "Unconfirmed 4/6",
        "the badge carries the count (2000 − 1997 + 1)"
    );
}

// ── 2. a TxChanged flush updates the row's badge (upsert, no growth) ───────

/// Fable 031 (B4): an UNLABELLED row is titled by direction — a net gain
/// reads "Received", a net loss "Sent" (before: both read "Raptoreum", so a
/// send read exactly like a receive); a zero-net row (a coinbase) keeps the
/// neutral network name. Same `format::row_title` as Home.
#[test]
fn unlabelled_rows_are_titled_by_direction() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx(1, 300, TxStatus::Confirmed, 100_000_000),
            tx(2, 200, TxStatus::Confirmed, -50_000_000),
            tx(3, 100, TxStatus::Final, 0),
        ],
    );
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 3, "the three rows render");
    let titles: Vec<String> = (0..3)
        .map(|i| rows.row_data(i).expect("row").title.to_string())
        .collect();
    assert!(
        titles.iter().any(|t| t == "Received"),
        "a net gain reads Received: {titles:?}"
    );
    assert!(
        titles.iter().any(|t| t == "Sent"),
        "a net loss reads Sent: {titles:?}"
    );
    assert!(
        titles.iter().any(|t| t == "Raptoreum"),
        "a zero-net row keeps the neutral name: {titles:?}"
    );
}

/// P6-V27 (finding 039 "Afterwards", consolidation spec §3.4): a row Core
/// flags as an input consolidation is titled "Input consolidation" on the
/// Activity screen, over its destination's label; a self-send Core does
/// not flag (one input) keeps the label or the direction word.
#[test]
fn a_consolidation_row_reads_input_consolidation() {
    let (app, vm) = app_on_activity();
    let combine = TxSummary {
        consolidation: true,
        issue: None,
        ..tx_label(1, 300, TxStatus::Confirmed, -148_088, "Savings")
    };
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            combine,
            tx(2, 200, TxStatus::Confirmed, -296),
            tx_label(3, 100, TxStatus::Confirmed, -296, "Savings"),
        ],
    );
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 3, "the three rows render");
    let titles: Vec<String> = (0..3)
        .map(|i| rows.row_data(i).expect("row").title.to_string())
        .collect();
    assert_eq!(
        titles,
        ["Input consolidation", "Sent", "Savings"],
        "newest first: the consolidation, then the plain self-sends"
    );
}

#[test]
fn activity_tx_changed_updates_badge() {
    let (app, vm) = app_on_activity();

    // A mined-but-unconfirmed row: no tip yet, so the count cannot be
    // computed — the badge reads the bare word (P6-BADGE-2).
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx(1, 100, TxStatus::Unconfirmed, 10)]);
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 1);
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Pending
    );
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "Unconfirmed",
        "in a block, no tip yet → the bare word"
    );

    // The tip arrives (five blocks deep) WITHOUT a new page: the count
    // folds into the badge label (P6-BADGE-2 — 1_005 − 1_001 + 1).
    vm.lock().expect("vm lock").handle_flush(&tip_flush(1_005));
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 1, "the tip is not a new page");
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "Unconfirmed 5/6",
        "the count folds into the badge"
    );

    // InstantSend fires for that tx: the SAME row flips to "Confirmed"
    // (no count) WITH the lock icon — a locked payment confirms from its
    // first block (P6-BADGE-2; the ledger's `Instant` state signals the
    // lock).
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, 100, TxStatus::Instant, 10)],
        ..Default::default()
    });
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 1, "the upsert replaces, it does not grow");
    let r = rows.row_data(0).expect("row 0");
    assert_eq!(
        r.badge_status,
        rl_gui::BadgeStatus::Confirmed,
        "locked + in a block → Confirmed"
    );
    assert_eq!(r.badge_label.as_str(), "Confirmed", "the word, no count");
    assert!(r.instant_locked, "the lock icon rides the row");

    // The tip keeps advancing: a confirmed row stays "Confirmed" — the
    // count never appears after confirmation (P6-BADGE-2).
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_100));
    let rows = activity(&app).get_rows();
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Confirmed
    );
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "Confirmed",
        "the word stays; the count never appears after confirmation"
    );
}

// ── P6-BADGE-2 item 2: the legend behind the info button ──────────────────

/// One Escape keypress through the window (the testing backend has no
/// real keyboard — `window().dispatch_event(KeyPressed)`).
fn escape(app: &rl_gui::App) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
}

/// The element with `label` and `role` (the rail rows share their labels
/// with other texts, so the role picks the row).
fn by_label_role(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

/// P6-BADGE-2-F1 (BADGE-2-R F1, the reviewer's probe): the legend is hidden
/// by default on EVERY visit. Open it, leave Activity through the rail,
/// come back: it is closed again, and the first Escape goes back instead of
/// closing a legend nobody opened on this visit. (Every screen stays alive
/// in app.slint — visibility only — so the Activity global outlives the
/// route change unless the VM closes it.)
#[test]
fn legend_is_closed_again_on_the_next_visit() {
    let (app, _vm) = app_on_activity();
    // 1024 wide: above the 720 px breakpoint, the rail is in-flow.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    settle();
    let legend_open = |app: &rl_gui::App| {
        ElementHandle::find_by_accessible_label(app, "Close the status legend")
            .next()
            .is_some()
    };

    ElementHandle::find_by_accessible_label(app.as_ref(), "What the statuses mean")
        .next()
        .expect("the info button renders")
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert!(legend_open(&app), "the info press opens the legend");

    by_label_role(&app, "Home", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "at Home"
    );
    by_label_role(&app, "Activity", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Activity.discriminant(),
        "back at Activity"
    );

    assert!(
        !legend_open(&app),
        "the legend is closed again on the new visit (hidden by default)"
    );
}

/// P6-BADGE-2 item 2: the status legend is hidden by default; a press of
/// the info button reveals it (the three VM lines + Close); a SECOND press
/// or Escape hides it again — and that Escape does NOT pop the screen (the
/// legend is an overlay on Activity, not a screen of its own).
#[test]
fn activity_legend_hidden_until_info_press() {
    let (app, vm) = app_on_activity();
    let route = Screen::Activity.discriminant();

    // Hidden by default: no overlay, the info button alone renders.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Close the status legend")
            .next()
            .is_none(),
        "the legend overlay is hidden until the info press"
    );

    // First press: it shows — the card title, the three legend lines and
    // the Close button render.
    let info = ElementHandle::find_by_accessible_label(app.as_ref(), "What the statuses mean")
        .next()
        .unwrap_or_else(|| panic!("no info button renders"));
    info.mock_single_click(PointerEventButton::Left);
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Close the status legend")
            .next()
            .is_some(),
        "a press reveals the legend"
    );
    for line in rl_gui::vm::activity::LEGEND_LINES {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), line)
                .next()
                .is_some(),
            "legend line renders: {line}"
        );
    }

    // A second press hides it again (the toggle).
    let info = ElementHandle::find_by_accessible_label(app.as_ref(), "What the statuses mean")
        .next()
        .unwrap_or_else(|| panic!("info button gone"));
    info.mock_single_click(PointerEventButton::Left);
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Close the status legend")
            .next()
            .is_none(),
        "the second press hides the legend"
    );

    // Re-open, then Escape hides it — and the route STAYS on Activity
    // (the legend is an overlay; only a legend-closed Escape pops).
    let info = ElementHandle::find_by_accessible_label(app.as_ref(), "What the statuses mean")
        .next()
        .unwrap_or_else(|| panic!("info button gone"));
    info.mock_single_click(PointerEventButton::Left);
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Close the status legend")
            .next()
            .is_some(),
        "re-opened for the Escape check"
    );
    escape(&app);
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Close the status legend")
            .next()
            .is_none(),
        "Escape hides the legend"
    );
    assert_eq!(
        app.get_route_mirror(),
        route,
        "the legend-closing Escape does not pop the screen"
    );
    drop(vm);
}

/// The visible focus rings' boxes (x, y, w, h). The testing backend has no
/// focus query, so the focus is read as a user sees it (the ui_focus way):
/// element queries skip hidden items, and `KitFocusRing` is visible only
/// while its control holds keyboard focus.
fn rings(app: &rl_gui::App) -> Vec<(f32, f32, f32, f32)> {
    ElementHandle::find_by_element_type_name(app, "KitFocusRing")
        .map(|e| {
            let (p, s) = (e.absolute_position(), e.size());
            (p.x, p.y, s.width, s.height)
        })
        .filter(|b| b.2 > 0.0 && b.3 > 0.0)
        .collect()
}

/// A ring is drawn around `el` (its box holds the element's).
fn ring_on(app: &rl_gui::App, el: &ElementHandle) -> bool {
    const T: f32 = 0.75;
    let (p, s) = (el.absolute_position(), el.size());
    rings(app).iter().any(|&(x, y, w, h)| {
        p.x >= x - T && p.y >= y - T && p.x + s.width <= x + w + T && p.y + s.height <= y + h + T
    })
}

/// Who holds the focus: the visible rings, and whether the app's root scope
/// (the Escape KeyBinding) holds it.
fn focus_state(app: &rl_gui::App) -> (Vec<(f32, f32, f32, f32)>, bool) {
    (rings(app), app.get_root_focused())
}

/// The legend card's Close button (the title bar's window control shares
/// the label; the card's button sits below the card's title).
fn legend_close(app: &rl_gui::App) -> ElementHandle {
    let title_y = by_label_role(app, "What the statuses mean", AccessibleRole::Text)
        .absolute_position()
        .y;
    ElementHandle::find_by_accessible_label(app, "Close")
        .find(|e| {
            e.accessible_role() == Some(AccessibleRole::Button) && e.absolute_position().y > title_y
        })
        .unwrap_or_else(|| panic!("the legend's Close button renders"))
}

/// P6-W35: the legend's focus return follows the kit's ring rule (P6-V28:
/// the ring is KEYBOARD focus only). A pointer close — a click on Close or
/// on the backdrop — leaves the focus where the clicks left it (a click
/// never focuses the info button) and draws no ring on the info button; a
/// keyboard close — Escape, or Space on Close — gives the focus to the info
/// button with its ring. Red: the V28 focus return (every close moved the
/// focus to the info button and its ring showed).
#[test]
fn a_pointer_close_of_the_legend_draws_no_ring_and_a_key_close_does() {
    let (app, vm) = app_on_activity();
    settle();
    let info = by_label_role(&app, "What the statuses mean", AccessibleRole::Button);
    let legend_open = |app: &rl_gui::App| {
        ElementHandle::find_by_accessible_label(app, "Close the status legend")
            .next()
            .is_some()
    };
    let before = focus_state(&app);
    assert!(!ring_on(&app, &info), "no ring on the info button at first");

    // By pointer: the info button opens the legend, Close closes it.
    click_el(app.as_ref(), &info);
    settle();
    assert!(legend_open(&app), "a click opens the legend");
    click_el(app.as_ref(), &legend_close(&app));
    settle();
    assert!(!legend_open(&app), "Close closes it");
    assert!(
        !ring_on(&app, &info),
        "no ring on the info button after a click on Close"
    );
    assert_eq!(
        focus_state(&app),
        before,
        "the focus stays where the clicks left it (Close)"
    );

    // By pointer: a click on the backdrop closes it.
    click_el(app.as_ref(), &info);
    settle();
    assert!(legend_open(&app));
    click_el(
        app.as_ref(),
        &by_label_role(&app, "Close the status legend", AccessibleRole::Button),
    );
    settle();
    assert!(!legend_open(&app), "the backdrop closes it");
    assert!(
        !ring_on(&app, &info),
        "no ring on the info button after a click on the backdrop"
    );
    assert_eq!(
        focus_state(&app),
        before,
        "the focus stays where the clicks left it (backdrop)"
    );

    // By keyboard: Escape closes a legend the pointer opened; the focus goes
    // to the info button, with its ring.
    click_el(app.as_ref(), &info);
    settle();
    assert!(legend_open(&app));
    escape(&app);
    settle();
    assert!(!legend_open(&app), "Escape closes it");
    assert_eq!(rings(&app).len(), 1, "one ring after the Escape close");
    assert!(ring_on(&app, &info), "the ring is on the info button");
    assert!(!app.get_root_focused(), "the info button holds the focus");

    // By keyboard: Space on the info button opens it; Tab to Close and Space
    // closes it; the focus comes back to the info button, with its ring.
    press_key(app.as_ref(), Key::Space);
    settle();
    assert!(legend_open(&app), "Space on the info button opens it");
    let close = legend_close(&app);
    let mut reached = false;
    for _ in 0..40 {
        press_key(app.as_ref(), Key::Tab);
        settle();
        let r = rings(&app);
        assert!(r.len() <= 1, "two rings at once: {r:?}");
        if ring_on(&app, &close) {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches the legend's Close button");
    press_key(app.as_ref(), Key::Space);
    settle();
    assert!(!legend_open(&app), "Space on Close closes it");
    assert_eq!(rings(&app).len(), 1, "one ring after the Close by Space");
    assert!(ring_on(&app, &info), "the ring is back on the info button");
    assert!(!app.get_root_focused(), "the info button holds the focus");
    drop(vm);
}

// ── 3. the filter chips switch views ───────────────────────────────────────

#[test]
fn activity_filters_switch() {
    let (app, vm) = app_on_activity();

    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    // Wallet history: two receives, one send, one pending, one future tx.
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx(1, 900, TxStatus::Final, 50_000_000),          // receive
            tx(2, 800, TxStatus::Final, -40_000_000),         // send
            tx(3, 700, TxStatus::Final, 30_000_000),          // receive
            tx(4, 600, TxStatus::Unconfirmed, 20_000_000),    // pending receive
            tx(90, 450, TxStatus::Confirmed, -2_000_000_000), // the future tx
        ],
    );
    // Aux: one future lock (1 h since confirmation, locked for 1 h → the
    // countdown is ~50 min left) + one held asset; the asset's own page.
    vm.lock().expect("vm lock").apply_aux(
        vec![future_lock(90, 3_600, 3_600)],
        vec![coin("aaaa1111", "Coin A")],
    );
    vm.lock().expect("vm lock").apply_activity_page(
        Some("aaaa1111".to_owned()),
        &[tx(5, 500, TxStatus::Final, -1_000_000)],
    );

    // All (chip 0): the wallet rows (asset rows are NOT part of All).
    let all = activity(&app).get_rows();
    assert_eq!(all.row_count(), 5, "All shows the wallet history");

    // Received (chip 1): only the positive-net rows. P6-V35 (Fable 059): a
    // chip is a new question — the old rows go and Core's answer (the
    // server-filtered page) is what shows.
    ElementHandle::find_by_accessible_label(app.as_ref(), "Received filter")
        .next()
        .expect("the Received chip")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(
        activity(&app).get_selected_filter(),
        1,
        "the chip selects itself"
    );
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx(1, 900, TxStatus::Final, 50_000_000),
            tx(3, 700, TxStatus::Final, 30_000_000),
            tx(4, 600, TxStatus::Unconfirmed, 20_000_000),
        ],
    );
    let recv = activity(&app).get_rows();
    assert_eq!(
        recv.row_count(),
        3,
        "Received keeps only the positive-net rows"
    );
    assert!(recv.iter().all(|r| r.trailing.as_str().starts_with('+')));

    // Only futures (P6-X142: the RTM and Assets switches off): the lock row
    // with its countdown. The last switch left on cannot go off.
    click(&app, "All filter");
    click(&app, "RTM filter");
    click(&app, "Assets filter");
    click(&app, "Futures filter");
    assert!(activity(&app).get_kind_futures(), "the last one stays on");
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[TxSummary {
            kind: TxKind::Future,
            ..tx(90, 450, TxStatus::Confirmed, -2_000_000_000)
        }],
    );
    let fut = activity(&app).get_rows();
    assert_eq!(fut.row_count(), 1, "Futures shows the lock row");
    // P6-X111: the lock row carries its badge in the countdown slot.
    let row0 = fut.row_data(0).expect("row 0");
    let word = row0.badge_word.as_str().to_owned();
    assert_eq!(
        row0.badge_kind.as_str(),
        "future",
        "the lock row's badge kind ({word})"
    );
    assert!(
        word.starts_with("Locked"),
        "the unlock badge renders ({word})"
    );

    // Only assets: the per-asset rows, titled by the asset name.
    click(&app, "Assets filter");
    click(&app, "Futures filter");
    vm.lock().expect("vm lock").apply_activity_page(
        Some("aaaa1111".to_owned()),
        &[tx(5, 500, TxStatus::Final, -1_000_000)],
    );
    let assets = activity(&app).get_rows();
    assert_eq!(assets.row_count(), 1, "Assets shows the coin's history");
    assert_eq!(
        assets.row_data(0).expect("row 0").title.as_str(),
        "Coin A",
        "the row is titled by the asset name"
    );

    // Back to everything.
    click(&app, "RTM filter");
    click(&app, "Futures filter");
    assert!(!activity(&app).get_narrowed());
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx(1, 900, TxStatus::Final, 50_000_000),
            tx(2, 800, TxStatus::Final, -40_000_000),
            tx(3, 700, TxStatus::Final, 30_000_000),
            tx(4, 600, TxStatus::Unconfirmed, 20_000_000),
            tx(90, 450, TxStatus::Confirmed, -2_000_000_000),
        ],
    );
    assert_eq!(activity(&app).get_rows().row_count(), 5);
}

// ── 4. paging: 450 rows across three pages, three shared timestamps ────────

#[test]
fn activity_paging_450_rows_no_dupe() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    // Timestamps about a day back on the wall clock: the subtitles read a
    // day and a local time, "Yesterday - 3:42 PM" or "Nov 24 - 3:42 PM"
    // (P6-X37: no relative "… ago" times on the rows).
    let base = rl_gui::vm::home::unix_now() - 100_000;
    // Page 1 (200 rows): ts 450…254 (197) + THREE rows sharing ts 251.
    let mut p1 = Vec::with_capacity(200);
    for i in 0..197u32 {
        p1.push(tx(1 + i, base + 450 - i as i64, TxStatus::Final, 1));
    }
    for i in 0..3u32 {
        p1.push(tx(10_000 + i, base + 251, TxStatus::Final, 1));
    }
    assert_eq!(
        p1.iter().filter(|t| t.timestamp == base + 251).count(),
        3,
        "page 1 ends with three rows sharing a timestamp"
    );
    vm.lock().expect("vm lock").apply_activity_page(None, &p1);
    assert_eq!(activity(&app).get_rows().row_count(), 200);

    // Page 2 (the server's `to: base+251` reply): the SAME three ts-251 rows
    // (identical txids — the boundary overlap) plus 200 newer-old rows
    // ts 250…51.
    let mut p2 = p1
        .iter()
        .filter(|t| t.timestamp == base + 251)
        .cloned()
        .collect::<Vec<_>>();
    for i in 0..200u32 {
        p2.push(tx(20_000 + i, base + 250 - i as i64, TxStatus::Final, 1));
    }
    assert_eq!(p2.len(), 203);
    vm.lock().expect("vm lock").apply_activity_page(None, &p2);
    let rows = activity(&app).get_rows();
    assert_eq!(
        rows.row_count(),
        400,
        "the three boundary rows are dropped as duplicates (200 + 203 − 3)"
    );

    // Page 3 (50 rows — a PARTIAL page): ts 50…1.
    let mut p3 = Vec::with_capacity(50);
    for i in 0..50u32 {
        p3.push(tx(30_000 + i, base + 50 - i as i64, TxStatus::Final, 1));
    }
    vm.lock().expect("vm lock").apply_activity_page(None, &p3);
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 450, "450 unique rows, none duplicated");
    for i in [0, 449] {
        let line = rows.row_data(i).expect("row").subtitle.to_string();
        let (day, clock) = line.split_once(" - ").expect("a day - time line");
        assert!(!day.is_empty() && !day.contains("ago"), "row {i}: {line}");
        assert!(
            clock.ends_with(" AM") || clock.ends_with(" PM"),
            "row {i}: a 12-hour local time: {line}"
        );
    }
}

// ── 5. 5,000 rows: the VM path stays fast (the render budget is P5-G) ──────

#[test]
fn activity_5000_rows_stay_fast() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(5_100));

    // 25 pages of 200 rows each, every page overlapping the previous one by
    // its oldest row (the natural `to: oldest_ts` boundary dupe).
    let mut oldest = 5_001i64;
    let mut last_id = 0u32;
    let t0 = std::time::Instant::now();
    for page in 0..25u32 {
        let fresh = if page == 0 { 200 } else { 199 };
        let mut fed = Vec::with_capacity(200);
        if page > 0 {
            fed.push(tx(last_id, oldest, TxStatus::Final, 1));
        }
        for i in 0..fresh {
            oldest -= 1;
            let id = page * 200 + i;
            last_id = id;
            fed.push(tx(id, oldest, TxStatus::Final, 1));
        }
        vm.lock().expect("vm lock").apply_activity_page(None, &fed);
    }
    let elapsed = t0.elapsed();
    let rows = activity(&app).get_rows();
    assert_eq!(
        rows.row_count(),
        4_976,
        "4,976 unique rows (5,000 sent − 24 boundary dupes)"
    );
    eprintln!(
        "activity: 25 pages → {} unique rows in {} (VM model rebuild incl.; \
         the render frame budget is P5-G's UI smoke)",
        rows.row_count(),
        elapsed.as_millis()
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the VM path must not stall scrolling (took {})",
        elapsed.as_millis()
    );
}

// ── 6. the label search filters by the row's label ─────────────────────────

#[test]
fn activity_label_search() {
    let (app, vm) = app_on_activity();

    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx_label(1, 300, TxStatus::Final, 1, "alice"),
            tx_label(2, 200, TxStatus::Final, 1, "bob"),
            tx_label(3, 100, TxStatus::Final, 1, "alice"),
            tx_label(4, 50, TxStatus::Final, 1, "Alice Smith"),
        ],
    );
    assert_eq!(activity(&app).get_rows().row_count(), 4);

    // The search field filters by label — a case-insensitive SUBSTRING
    // (Fable 020 item 2; Core's `queries::history` matches the same way, so
    // both sides see the same rows): "ali" finds Alice.
    vm.lock()
        .expect("vm lock")
        .on_activity_label("ali".to_owned());
    // P6-V35 (Fable 059): a search is a new question — Core's answer shows.
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx_label(1, 300, TxStatus::Final, 1, "alice"),
            tx_label(3, 100, TxStatus::Final, 1, "alice"),
            tx_label(4, 50, TxStatus::Final, 1, "Alice Smith"),
        ],
    );
    let rows = activity(&app).get_rows();
    assert_eq!(
        rows.row_count(),
        3,
        "the substring finds alice, alice and Alice Smith"
    );
    assert!(activity(&app).get_label_active(), "the search is active");

    // Clearing inside the 200 ms window PARKS the value (the search is
    // debounced — Fable 020 item 2; the view keeps the last committed text)…
    vm.lock().expect("vm lock").on_activity_label(String::new());
    assert_eq!(
        activity(&app).get_rows().row_count(),
        3,
        "the parked clear does not apply yet"
    );
    // …and the app's tick commits it once the window opens (the
    // pump_results trailing edge — the P5-FX-014 check_words shape).
    std::thread::sleep(rl_gui::vm::activity::LABEL_DEBOUNCE + Duration::from_millis(10));
    let _ = vm.lock().expect("vm lock").pump_results();
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx_label(1, 300, TxStatus::Final, 1, "alice"),
            tx_label(2, 200, TxStatus::Final, 1, "bob"),
            tx_label(3, 100, TxStatus::Final, 1, "alice"),
            tx_label(4, 50, TxStatus::Final, 1, "Alice Smith"),
        ],
    );
    assert_eq!(
        activity(&app).get_rows().row_count(),
        4,
        "the search clears"
    );
    assert!(!activity(&app).get_label_active(), "the search clears");
}

// ── P5-V-F6 (F1): the title sits at the same y as every other page ─────────

/// One full pass over pending frames — a window-size change and a route
/// change both settle through the platform's update pass.
fn settle() {
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
}

/// P5-V-F6 (F1): the page-title TOP sits at the same y on Home, Activity,
/// Assets and Futures (±2 px, at 1024×700 and 480×360). Measured BY ELEMENT
/// ID and compared AGAINST EACH OTHER, not against a fixed 16: at ≥720 px
/// the nav rail sits in-flow beside the content (tops unchanged), below
/// that the top bar's menu row pushes the whole content area down — either
/// way all four pages share one top. The old lookup by accessible label
/// "Activity" also matches the rail's same-labelled row, so the id is used.
/// Before the P5-V-F6 fix, Activity's title sat ~29 px lower (y = 45): the
/// unlabelled search KitField reserved a label slot (Theme.s4) and the fixed
/// 64 px header row bottom-aligned the title. Now the row is the title's own
/// line (`height: title-t.preferred-height`) and the search box CENTRES on
/// it — the field takes the box height only (s6 + s2 = 40 px, no reserved
/// label slot — the measured field height below pins the field.slint branch).
#[test]
fn activity_title_top_matches_the_page_titles() {
    let (app, _vm) = app_on_activity();
    for (w, h) in [(1024.0_f32, 700.0), (480.0_f32, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        settle();
        let narrow = w < 720.0;
        let pages: [(&str, &str, Screen); 4] = [
            ("Home", "HomeScreen::title-t", Screen::Home),
            ("Activity", "ActivityScreen::title-t", Screen::Activity),
            ("Assets", "AssetsScreen::title-t", Screen::Assets),
            ("Futures", "FuturesScreen::title-t", Screen::Futures),
        ];
        let mut tops: Vec<(Screen, f32)> = Vec::new();
        for (label, title_id, want) in pages {
            // Reach the page the way a user would: the rail row at ≥720 px,
            // the menu panel's row below (no vm.navigate).
            if app.get_route_mirror() != want.discriminant() {
                if narrow && !app.global::<rl_gui::Nav>().get_open() {
                    ElementHandle::find_by_accessible_label(app.as_ref(), "Menu")
                        .next()
                        .expect("the Menu button")
                        .mock_single_click(PointerEventButton::Left);
                    settle();
                }
                let row = ElementHandle::find_by_accessible_label(app.as_ref(), label)
                    .find(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
                    .unwrap_or_else(|| panic!("no {label} row renders"));
                row.mock_single_click(PointerEventButton::Left);
                settle();
                assert_eq!(
                    app.get_route_mirror(),
                    want.discriminant(),
                    "{label} reached"
                );
            }
            let title = ElementHandle::find_by_element_id(app.as_ref(), title_id)
                .next()
                .unwrap_or_else(|| panic!("no {title_id} renders"));
            let ty = title.absolute_position().y;
            tops.push((want, ty));
            if want.discriminant() == Screen::Activity.discriminant() {
                // The search field (KitField root, by element id): the
                // unlabelled no-error-line box only — s6 + s2 = 40 px
                // (before: 56, the reserved label slot), and it centres on
                // the title's line.
                let field =
                    ElementHandle::find_by_element_id(app.as_ref(), "ActivityScreen::search")
                        .next()
                        .expect("the search field");
                let fy = field.absolute_position().y;
                let fh = field.size().height;
                assert!(
                    (fh - 40.0).abs() <= 0.5,
                    "field height {fh:.1} px — the reserved label slot is gone (box only)"
                );
                let field_c = fy + fh / 2.0;
                let title_c = ty + title.size().height / 2.0;
                assert!(
                    (field_c - title_c).abs() <= 1.0,
                    "search centre {field_c:.1} px vs title centre {title_c:.1} px — centred on the title's line"
                );
                // P6-BADGE-2 item 2: the legend moved behind the header's
                // info button — hidden by default, so only the "i" glyph
                // renders (the overlay's card stays off until a press).
                assert!(
                    ElementHandle::find_by_accessible_label(app.as_ref(), "What the statuses mean")
                        .next()
                        .is_some(),
                    "the info button renders (the legend hides behind it)"
                );
                assert!(
                    ElementHandle::find_by_accessible_label(
                        app.as_ref(),
                        "Close the status legend"
                    )
                    .next()
                    .is_none(),
                    "the legend overlay is hidden by default"
                );
            }
        }
        let min = tops.iter().map(|&(_, t)| t).fold(f32::INFINITY, f32::min);
        let max = tops
            .iter()
            .map(|&(_, t)| t)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            (max - min) <= 2.0,
            "title tops {tops:?} — Home/Activity/Assets/Futures share one top at {w}×{h}"
        );
    }
}

// ── P6-UI2c: kit-chip filters, the elided long label ───────────────────────

/// P6-UI2c: the filter chips use the KIT chip shape — the same height as
/// KitChip itself (chip.slint: `Theme.s6`). Measured against a REAL KitChip
/// rendered alongside (via `ChipHost`), not a constant, so a kit token change
/// is caught here too. The radius and text size travel with the same tokens
/// (`r-md`, `t-body` 500) and are carried by the activity scene's shots.
#[test]
fn activity_filter_chips_match_the_kit_chip() {
    // `app_on_activity()` initialises the testing platform (thread-local);
    // the chip host reuses it — a second init would panic.
    let (app, _vm) = app_on_activity();

    // The reference: a KitChip from chip.slint (the hosts.slint re-export).
    let kit = Rc::new(rl_gui::ChipHost::new().expect("chip host"));
    kit.show().expect("the chip host renders");
    settle();
    let kit_h = ElementHandle::find_by_accessible_label(kit.as_ref(), "Solo")
        .next()
        .expect("the kit chip renders")
        .size()
        .height;

    // The activity filter chips: the same height.
    for label in ["All filter", "Received filter", "Sent filter"] {
        let chip = ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("{label:?} renders"));
        assert_eq!(
            chip.size().height,
            kit_h,
            "{label:?} height {:.1} must equal KitChip's {:.1}",
            chip.size().height,
            kit_h
        );
    }
}

/// P6-UI2c, reworked by P6-V35 (Fable 036): a long label ends in an ellipsis
/// BEFORE the amount, and every row's amount ends on ONE right edge — the
/// row's s3 padding — without the old fixed 112 px column (which cut the
/// amounts off). The rendered "…" glyph itself is pinned by the
/// activity-long scene's shot; headless, this pins the geometry: the title
/// box ends before the amount starts, a short and a long amount share the
/// right edge, and that edge is the row's right edge minus its padding.
#[test]
fn activity_long_label_elides_and_amounts_share_one_right_edge() {
    let (app, vm) = app_on_activity();
    let _wide = EightPlaces::set();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    let long = "AlphaBetaGammaDeltaEpsilonZetaEtaThetaIotaKappaLambdaMuNuXiOmicronPiRho";
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx_label(7, 1_000, TxStatus::Final, -89_999_999_774, long),
            tx(8, 900, TxStatus::Final, 1),
        ],
    );
    vm.lock().expect("vm lock").handle_flush(&tip_flush(50));
    settle();

    // The title text carries the FULL label (the elide is render-side only;
    // a Text exposes its text as its accessible label).
    let title = ElementHandle::find_by_accessible_label(app.as_ref(), long)
        .next()
        .expect("the row renders, full label intact");
    let long_amount = ElementHandle::find_by_accessible_label(app.as_ref(), "-899.99999774 RTM")
        .next()
        .expect("the long amount");
    let short_amount = ElementHandle::find_by_accessible_label(app.as_ref(), "+0.00000001 RTM")
        .next()
        .expect("the short amount");
    // The row: its full-row tap area (KitHistoryRow's `touch`).
    let row = ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
        .next()
        .expect("the row's tap area");

    let t = title.absolute_position();
    let ts = title.size();
    let a = long_amount.absolute_position();
    let as_ = long_amount.size();
    let s = short_amount.absolute_position();
    let ss = short_amount.size();
    let r = row.absolute_position();
    let rs = row.size();

    // 1. The title box ends BEFORE the amount starts — no overlap.
    assert!(
        t.x + ts.width <= a.x + 1.0,
        "the title ({:.1}..{:.1}) must end before the amount starts ({:.1})",
        t.x,
        t.x + ts.width,
        a.x
    );
    // 2. One right edge for both amounts (no fixed column needed).
    assert!(
        (a.x + as_.width - (s.x + ss.width)).abs() <= 0.5,
        "the right edges differ: {:.1} vs {:.1}",
        a.x + as_.width,
        s.x + ss.width
    );
    // 3. That edge is the row's right edge minus its s3 padding.
    assert!(
        (a.x + as_.width - (r.x + rs.width - 12.0)).abs() <= 1.0,
        "amount right edge {:.1} vs row content right edge {:.1}",
        a.x + as_.width,
        r.x + rs.width - 12.0
    );
    // 4. The long label filled its constrained box (it elides).
    assert!(
        ts.width >= 80.0,
        "the title box took its constrained space (got {:.1})",
        ts.width
    );
}

// ── P6-V01 (Fable 007 / MF-8): the search box, typed for real ──────────────

/// MF-8: type a search that matches nothing, let it commit, then delete it
/// with three quick Backspaces (inside one 200 ms debounce window) — after
/// the window the list is the unfiltered list again, the box is empty and
/// the search is off. Typed through the window (key events into the
/// focused box). Before P6-V01 the sync wrote the COMMITTED text back into
/// the box's property after every keystroke; the box's report then echoed
/// that old text, which replaced the newer keystroke parked in the debounce,
/// and the filter stayed on "zz" behind an empty box ("No activity yet").
#[test]
fn quick_backspaces_in_the_search_leave_no_stale_filter() {
    use crate::support::input::{backspace_in, type_into};
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx_label(1, 300, TxStatus::Final, 1, "alice"),
            tx_label(2, 200, TxStatus::Final, 1, "bob"),
            tx_label(3, 100, TxStatus::Final, 1, "carol"),
        ],
    );
    assert_eq!(activity(&app).get_rows().row_count(), 3);
    let wait_window = || {
        std::thread::sleep(rl_gui::vm::activity::LABEL_DEBOUNCE + Duration::from_millis(20));
        let _ = vm.lock().expect("vm lock").pump_results();
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
        }
    };

    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "Search labels")
        .next()
        .expect("the search box");
    type_into(app.as_ref(), &search, "zzz");
    wait_window();
    assert_eq!(
        activity(&app).get_rows().row_count(),
        0,
        "\"zzz\" matches nothing"
    );
    assert!(activity(&app).get_label_active());

    // Three quick Backspaces — one debounce window.
    backspace_in(app.as_ref(), &search, 3);
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
    }
    // Read now, asserted at the end (the stale filter is the main check).
    let active_at_once = activity(&app).get_label_active();
    wait_window();
    // P6-V35 (Fable 059): the cleared search is a new question — All's page.
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx_label(1, 300, TxStatus::Final, 1, "alice"),
            tx_label(2, 200, TxStatus::Final, 1, "bob"),
            tx_label(3, 100, TxStatus::Final, 1, "carol"),
        ],
    );
    assert_eq!(
        search.accessible_value().as_deref(),
        Some(""),
        "the box is empty"
    );
    assert_eq!(
        vm.lock().expect("vm lock").activity().label(),
        "",
        "no stale filter is left"
    );
    assert_eq!(
        activity(&app).get_rows().row_count(),
        3,
        "the whole list is back"
    );
    assert!(!activity(&app).get_label_active());
    assert!(
        !active_at_once,
        "the chips' search state followed the box at once"
    );

    // Fast typing commits the FINAL text, never an intermediate one.
    type_into(app.as_ref(), &search, "bo");
    wait_window();
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx_label(2, 200, TxStatus::Final, 1, "bob")]);
    assert_eq!(vm.lock().expect("vm lock").activity().label(), "bo");
    assert_eq!(activity(&app).get_rows().row_count(), 1, "bob");
    assert_eq!(search.accessible_value().as_deref(), Some("bo"));
}

// ── P6-V35 (Fable 059): paging per question, through the real chips ────────

/// A wallet of `n` txs, newest first: alternating received / sent, every
/// third labelled "alice".
fn wallet_rows(n: u32) -> Vec<TxSummary> {
    (0..n)
        .map(|i| {
            let net = if i % 2 == 0 { 1_000 } else { -1_000 };
            let mut t = tx(i, 100_000 - i64::from(i), TxStatus::Final, net);
            if i % 3 == 0 {
                t.label = Some("alice".into());
            }
            t
        })
        .collect()
}

/// Core's answer (`queries::history`): time DESC, txid DESC, the filter,
/// rows strictly after the keyset cursor, one 200-row page.
fn core_page(
    wallet: &[TxSummary],
    keep: impl Fn(&TxSummary) -> bool,
    before: Option<(i64, Txid)>,
) -> Vec<TxSummary> {
    let mut out: Vec<TxSummary> = wallet
        .iter()
        .filter(|t| keep(t) && before.is_none_or(|b| (t.timestamp, t.txid) < b))
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| b.txid.cmp(&a.txid))
    });
    out.truncate(rl_gui::vm::activity::PAGE_SIZE as usize);
    out
}

fn cursor_of(page: &[TxSummary]) -> Option<(i64, Txid)> {
    page.last().map(|t| (t.timestamp, t.txid))
}

fn click(app: &rl_gui::App, label: &str) {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("no {label} renders"))
        .mock_single_click(PointerEventButton::Left);
    settle();
}

/// The search box's 200 ms window passes and the app's tick commits.
fn commit_search(vm: &Rc<Mutex<AppVm>>) {
    std::thread::sleep(rl_gui::vm::activity::LABEL_DEBOUNCE + Duration::from_millis(20));
    let _ = vm.lock().expect("vm lock").pump_results();
    settle();
}

/// Fable 059 item 1, on screen: All → Received (two pages) → All. All's
/// first page is 200 rows the old cache already held, so it "added nothing"
/// and All never paged again. Now All pages on from its own 200th row.
#[test]
fn chip_round_trip_pages_all_from_its_own_last_row() {
    let (app, vm) = app_on_activity();
    let wallet = wallet_rows(450);
    let all = core_page(&wallet, |_| true, None);
    vm.lock().expect("vm lock").apply_activity_page(None, &all);

    click(&app, "Received filter");
    let r1 = core_page(&wallet, |t| t.net_sats > 0, None);
    vm.lock().expect("vm lock").apply_activity_page(None, &r1);
    let r2 = core_page(&wallet, |t| t.net_sats > 0, cursor_of(&r1));
    vm.lock().expect("vm lock").apply_activity_page(None, &r2);

    click(&app, "All filter");
    vm.lock().expect("vm lock").apply_activity_page(None, &all);
    let plan = vm.lock().expect("vm lock").activity().next_page_plan();
    assert_eq!(plan.len(), 1, "All may page again after the round trip");
    assert_eq!(plan[0].1, cursor_of(&all), "from All's own last row");
    assert_eq!(activity(&app).get_rows().row_count(), 200, "All's own rows");
}

/// Fable 059 item 1, the search: a search, then the box cleared. All's
/// first page lands again and All pages on from its own last row.
#[test]
fn search_then_clear_pages_all_from_its_own_last_row() {
    use crate::support::input::{backspace_in, type_into};
    let (app, vm) = app_on_activity();
    let wallet = wallet_rows(450);
    let all = core_page(&wallet, |_| true, None);
    vm.lock().expect("vm lock").apply_activity_page(None, &all);

    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "Search labels")
        .next()
        .expect("the search box");
    type_into(app.as_ref(), &search, "ali");
    commit_search(&vm);
    let found = core_page(&wallet, |t| t.label.as_deref() == Some("alice"), None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &found);
    assert_eq!(
        activity(&app).get_rows().row_count(),
        150,
        "every alice row"
    );

    backspace_in(app.as_ref(), &search, 3);
    commit_search(&vm);
    vm.lock().expect("vm lock").apply_activity_page(None, &all);
    let plan = vm.lock().expect("vm lock").activity().next_page_plan();
    assert_eq!(plan.len(), 1, "All may page again after the search");
    assert_eq!(plan[0].1, cursor_of(&all), "from All's own last row");
    assert_eq!(activity(&app).get_rows().row_count(), 200);
}

/// Fable 059 item 3, on screen: the Received page is still in flight when the
/// user taps All; it lands after All's page and is dropped (an older
/// generation): All's rows and paging state stay as they were.
#[test]
fn a_late_page_of_the_previous_chip_is_dropped() {
    let (app, vm) = app_on_activity();
    let wallet = wallet_rows(450);
    let all = core_page(&wallet, |_| true, None);
    vm.lock().expect("vm lock").apply_activity_page(None, &all);

    click(&app, "Received filter");
    let stale_gen = vm.lock().expect("vm lock").activity().generation();
    // Its answer: three old rows the All page does not hold.
    let late: Vec<TxSummary> = wallet[300..303].to_vec();

    click(&app, "All filter");
    vm.lock().expect("vm lock").apply_activity_page(None, &all);
    let plan = vm.lock().expect("vm lock").activity().next_page_plan();

    vm.lock()
        .expect("vm lock")
        .apply_activity_page_at(stale_gen, None, &late);
    assert_eq!(
        activity(&app).get_rows().row_count(),
        200,
        "the late rows never show under All"
    );
    assert_eq!(
        vm.lock().expect("vm lock").activity().next_page_plan(),
        plan,
        "All's paging state is untouched"
    );
}

/// Fable 059 item 4, on screen: one asset transfer listed under two held
/// assets, loaded unconfirmed; its `TxChanged` (a zero-net flush — it moves
/// no RTM) confirms BOTH rows.
#[test]
fn asset_rows_sharing_a_txid_both_confirm_on_a_zero_net_flush() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").apply_aux(
        Vec::new(),
        vec![coin("aaaa1111", "Coin A"), coin("bbbb2222", "Coin B")],
    );
    click(&app, "RTM filter");
    let mut t = tx(7, 500, TxStatus::Unconfirmed, 0);
    t.height = None;
    for id in ["aaaa1111", "bbbb2222"] {
        vm.lock()
            .expect("vm lock")
            .apply_activity_page(Some(id.into()), std::slice::from_ref(&t));
    }
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 2);
    assert!(
        rows.iter()
            .all(|r| r.badge_status != rl_gui::BadgeStatus::Confirmed),
        "both start unconfirmed"
    );

    t.status = TxStatus::Final;
    t.height = Some(1_990);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![t],
        ..Default::default()
    });
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 2, "updated in place, nothing added");
    for r in rows.iter() {
        assert_eq!(
            r.badge_status,
            rl_gui::BadgeStatus::Confirmed,
            "{} takes the new status",
            r.title
        );
    }
}

/// Fable 059 item 5: a label saved on a transaction past page one (row 501
/// of 600 loaded). The by-id re-read relabels that row; the three loaded
/// pages and the paging state stay.
#[test]
fn a_label_save_relabels_a_row_past_page_one_and_keeps_the_pages() {
    let (app, vm) = app_on_activity();
    let wallet = wallet_rows(800);
    let mut before = None;
    for _ in 0..3 {
        let page = core_page(&wallet, |_| true, before);
        before = cursor_of(&page);
        vm.lock().expect("vm lock").apply_activity_page(None, &page);
    }
    assert_eq!(activity(&app).get_rows().row_count(), 600);
    let plan = vm.lock().expect("vm lock").activity().next_page_plan();

    let target = wallet[500].clone();
    let hex = target.txid.to_display_hex();
    let detail = |summary: TxSummary| rl_core::api::TxDetail {
        summary,
        inputs: Vec::new(),
        outputs: Vec::new(),
        miner_fee_sats: None,
        special_fee_sats: None,
    };
    vm.lock().expect("vm lock").open_tx_detail(hex.clone());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(target.clone())));
    vm.lock().expect("vm lock").apply_tx_label(Ok(()));
    let mut reread = target;
    reread.label = Some("Rent".into());
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(detail(reread)));

    vm.lock().expect("vm lock").navigate(Screen::Activity);
    settle();
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 600, "no loaded page is dropped");
    let row = rows
        .iter()
        .find(|r| r.txid.as_str() == hex)
        .expect("the row stays loaded");
    assert_eq!(row.title.as_str(), "Rent", "the re-read relabels the row");
    assert_eq!(
        vm.lock().expect("vm lock").activity().next_page_plan(),
        plan,
        "the paging state is untouched"
    );
}

// ── P6-V35 (Fable 036): amounts are never cut off ──────────────────────────

/// The natural width of `text` at the row amount's font (body 600, Inter).
/// P6-X37: the amount-layout tests pin the WIDEST browsed amounts, at 8
/// places (the full amount; the default 2 is always shorter). The pick is
/// process-wide (the binary runs serially); set after the app VM starts
/// (`AppVm::new` resets it) and put back when the test ends.
struct EightPlaces;

impl EightPlaces {
    fn set() -> Self {
        rl_gui::vm::format::set_rtm_decimals(8);
        Self
    }
}

impl Drop for EightPlaces {
    fn drop(&mut self) {
        rl_gui::vm::format::reset_rtm_decimals();
    }
}

fn amount_natural_width(text: &str) -> f32 {
    let probe = rl_gui::AmountProbeHost::new().expect("probe builds");
    probe.set_text(text.into());
    probe.get_natural_width()
}

/// Reach `label`'s page the way a user does (the rail row at ≥720 px, the
/// menu panel's row below).
fn go_to(app: &rl_gui::App, label: &str, want: Screen, narrow: bool) {
    if app.get_route_mirror() == want.discriminant() {
        return;
    }
    if narrow && !app.global::<rl_gui::Nav>().get_open() {
        click(app, "Menu");
    }
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
        .unwrap_or_else(|| panic!("no {label} row renders"))
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(
        app.get_route_mirror(),
        want.discriminant(),
        "{label} reached"
    );
}

/// Every rendered `amount` text is at least its natural width (nothing
/// clipped) and ends inside the window's row padding.
fn assert_amount_whole(app: &rl_gui::App, amount: &str, window_w: f32, at: &str) {
    let natural = amount_natural_width(amount);
    let hits: Vec<ElementHandle> = ElementHandle::find_by_accessible_label(app, amount).collect();
    assert!(!hits.is_empty(), "{at}: {amount} renders");
    for e in hits {
        let x = e.absolute_position().x;
        let w = e.size().width;
        assert!(
            w >= natural - 0.5,
            "{at}: {amount} is {w:.1} px wide, its text needs {natural:.1} px (clipped)"
        );
        assert!(
            x >= 0.0 && x + w <= window_w - 12.0 + 0.5,
            "{at}: {amount} spans {x:.1}..{:.1}, past the row (window {window_w})",
            x + w
        );
    }
}

/// Fable 036: the longest amount an i64 can carry, on a long-labelled row,
/// shows whole on Home and Activity at 1024×700, 785×700 and 480×360.
#[test]
fn the_longest_amount_shows_whole_on_home_and_activity() {
    let (app, vm) = app_on_activity();
    // P6-W27: the peers pill (on by default) stacks under the sync pill
    // (finding 024), so at 480x360 Home's first row starts below the fold
    // and the testing API finds only items in view. This test pins the
    // amount's width, so it runs with the pill off (a gui.toml that says
    // false); the next test scrolls to the row with the pill on.
    let mut off = rl_gui::config::GuiConfig::defaults(
        std::env::temp_dir().join(format!("rl-gui-longest-{}", std::process::id())),
    );
    off.show_peers_on_home = false;
    vm.lock().expect("vm lock").apply_gui_config(off);
    let _wide = EightPlaces::set();
    let long = "Transfer to the long-named cold-storage vault account";
    let big = tx_label(9, 5_000, TxStatus::Final, -i64::MAX, long);
    let small = tx(8, 4_000, TxStatus::Final, 1);
    let amount = rl_gui::vm::format::browse_net(-i64::MAX);
    assert_eq!(amount, "-92,233,720,368.54775807 RTM");
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![big.clone(), small.clone()],
        ..Default::default()
    });
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[big, small]);
    for (w, h) in [(1024.0_f32, 700.0), (785.0, 700.0), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        settle();
        for (label, screen) in [("Activity", Screen::Activity), ("Home", Screen::Home)] {
            go_to(&app, label, screen, w < 720.0);
            assert_amount_whole(&app, &amount, w, &format!("{label} at {w}x{h}"));
        }
    }
}

/// P6-W27: with the peers pill on (the default) Home's header is one pill
/// taller, so at 480x360 the longest-amount row starts below the fold. The page
/// scrolls (P6-MT1b): a wheel step on the page, the user's gesture, brings the
/// amount into view, whole.
#[test]
fn the_longest_amount_shows_whole_after_a_scroll_with_the_peers_pill() {
    let (app, vm) = app_on_activity();
    let _wide = EightPlaces::set();
    let long = "Transfer to the long-named cold-storage vault account";
    let big = tx_label(9, 5_000, TxStatus::Final, -i64::MAX, long);
    let small = tx(8, 4_000, TxStatus::Final, 1);
    let amount = rl_gui::vm::format::browse_net(-i64::MAX);
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![big.clone(), small.clone()],
        ..Default::default()
    });
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[big, small]);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    settle();
    go_to(&app, "Home", Screen::Home, true);
    assert!(
        app.global::<rl_gui::Home>().get_peers_visible(),
        "the peers pill is on by default (P6-W27)"
    );
    for _ in 0..6 {
        if ElementHandle::find_by_accessible_label(app.as_ref(), &amount)
            .next()
            .is_some()
        {
            break;
        }
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(240.0, 200.0),
            delta_x: 0.0,
            delta_y: -120.0,
        });
        settle();
    }
    assert_amount_whole(&app, &amount, 480.0, "Home at 480x360, pill on, scrolled");
}

/// Fable 036's property: random amounts up to 21 billion RTM with eight
/// decimals are never clipped on Activity at 480×360.
#[test]
fn random_amounts_never_clip_at_480() {
    let (app, vm) = app_on_activity();
    let _wide = EightPlaces::set();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    settle();
    let mut s = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    const MAX_SATS: u64 = 2_100_000_000_000_000_000; // 21 billion RTM
    for round in 0..12u32 {
        let rows: Vec<TxSummary> = (0..2)
            .map(|k| {
                let id = 100 + round * 2 + k;
                let mag = (next() % MAX_SATS) as i64;
                let net = if next() & 1 == 0 { mag } else { -mag };
                tx(id, 10_000 + i64::from(id), TxStatus::Final, net)
            })
            .collect();
        vm.lock().expect("vm lock").apply_activity_page(None, &rows);
        settle();
        for t in &rows {
            let amount = rl_gui::vm::format::browse_net(t.net_sats);
            assert_amount_whole(&app, &amount, 480.0, &format!("round {round}"));
        }
    }
}

// ── P6-V35 (Fable 062 item 7): the search's empty line and chips ───────────

/// An empty search result names the search, not an empty wallet.
#[test]
fn an_empty_search_says_no_transaction_matches() {
    use crate::support::input::type_into;
    let (app, vm) = app_on_activity();
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &wallet_rows(5));
    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "Search labels")
        .next()
        .expect("the search box");
    type_into(app.as_ref(), &search, "zzz");
    commit_search(&vm);
    vm.lock().expect("vm lock").apply_activity_page(None, &[]);
    settle();
    assert_eq!(activity(&app).get_rows().row_count(), 0);
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No transactions match this search")
            .next()
            .is_some(),
        "the empty line names the search"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_none(),
        "not the empty-wallet line"
    );
}

/// The chips do not apply while a search is active (a search covers every
/// transaction): they dim, report disabled, and a tap changes nothing.
#[test]
fn chips_dim_and_ignore_taps_while_searching() {
    use crate::support::input::{backspace_in, type_into};
    let (app, vm) = app_on_activity();
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &wallet_rows(5));
    let chip = || {
        ElementHandle::find_by_accessible_label(app.as_ref(), "Sent filter")
            .next()
            .expect("the Sent chip")
    };
    assert_eq!(
        chip().accessible_enabled(),
        Some(true),
        "live before a search"
    );

    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "Search labels")
        .next()
        .expect("the search box");
    type_into(app.as_ref(), &search, "ali");
    commit_search(&vm);
    assert!(activity(&app).get_label_active());
    assert!(
        chip().computed_opacity() < 1.0,
        "the chip dims (opacity {})",
        chip().computed_opacity()
    );
    assert_eq!(
        chip().accessible_enabled(),
        Some(false),
        "reported disabled"
    );
    chip().mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(
        activity(&app).get_selected_filter(),
        0,
        "the tap changes nothing"
    );

    backspace_in(app.as_ref(), &search, 3);
    commit_search(&vm);
    assert_eq!(chip().accessible_enabled(), Some(true), "live again");
    assert!((chip().computed_opacity() - 1.0).abs() < 0.01);
}

/// P6-W35-R: Tab to the legend's Close, then a POINTER close (Close or the
/// backdrop). The focus must not die with the overlay: it goes back to the
/// info button, and Escape still reaches the root scope afterwards.
fn tab_to_close_then_pointer_close(backdrop: bool) {
    let (app, vm) = app_on_activity();
    settle();
    let info = by_label_role(&app, "What the statuses mean", AccessibleRole::Button);
    let legend_open = |app: &rl_gui::App| {
        ElementHandle::find_by_accessible_label(app, "Close the status legend")
            .next()
            .is_some()
    };
    click_el(app.as_ref(), &info);
    settle();
    assert!(legend_open(&app), "a click opens the legend");
    let close = legend_close(&app);
    let mut reached = false;
    for _ in 0..40 {
        press_key(app.as_ref(), Key::Tab);
        settle();
        if ring_on(&app, &close) {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches Close");
    if backdrop {
        click_el(
            app.as_ref(),
            &by_label_role(&app, "Close the status legend", AccessibleRole::Button),
        );
    } else {
        click_el(app.as_ref(), &legend_close(&app));
    }
    settle();
    assert!(!legend_open(&app), "the pointer closes it");
    let (r, root) = focus_state(&app);
    assert_eq!(
        r.len() + usize::from(root),
        1,
        "the focus was dropped (rings {r:?}, root {root})"
    );
    click_el(app.as_ref(), &info);
    settle();
    assert!(legend_open(&app));
    escape(&app);
    settle();
    assert!(!legend_open(&app), "Escape still closes the legend");
    drop(vm);
}

#[test]
fn a_click_on_close_after_tab_keeps_the_focus() {
    tab_to_close_then_pointer_close(false);
}

#[test]
fn a_click_on_the_backdrop_after_tab_keeps_the_focus() {
    tab_to_close_then_pointer_close(true);
}

// ── P6-X46: the list keeps asking for pages until the history ends ─────────

/// The screen's load-more wiring swapped for a counter (node-less: the VM
/// has no Core to ask), so the test plays Core: every request the list makes
/// is answered with the VM's own next page after the input returned, as the
/// command thread's answer lands.
fn count_load_more(app: &rl_gui::App) -> Rc<std::cell::Cell<u32>> {
    let asked = Rc::new(std::cell::Cell::new(0u32));
    let a = asked.clone();
    activity(app).on_load_more_requested(move || a.set(a.get() + 1));
    asked
}

/// Answer the VM's next-page plan from `wallet` (the base view, `keep` = the
/// chip's rule); false when the VM plans nothing.
fn answer_next(
    vm: &Rc<Mutex<AppVm>>,
    wallet: &[TxSummary],
    keep: impl Fn(&TxSummary) -> bool,
) -> bool {
    let plan = vm.lock().expect("vm lock").activity().next_page_plan();
    let Some((_, before)) = plan.first().cloned() else {
        return false;
    };
    let page = core_page(wallet, keep, before);
    vm.lock().expect("vm lock").apply_activity_page(None, &page);
    settle();
    true
}

/// One fast spin of the wheel, far past the end of the list, then the
/// wheel's smooth-scroll animation (180 ms in slint 1.18) runs out. Slint
/// reports the scroll when the spin STARTS, with the list still at its old
/// place; the list reaches the end afterwards, with no further event.
fn fling_to_the_end(app: &rl_gui::App) {
    let s = app.window().size().to_logical(app.window().scale_factor());
    app.window().dispatch_event(WindowEvent::PointerScrolled {
        position: slint::LogicalPosition::new(s.width / 2.0, s.height * 0.6),
        delta_x: 0.0,
        delta_y: -1_000_000.0,
    });
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(50));
        settle();
    }
}

/// Fling to the end until the list stops asking; every request is answered
/// with Core's next page. `between` runs after each answered page.
fn fling_through(
    app: &rl_gui::App,
    vm: &Rc<Mutex<AppVm>>,
    wallet: &[TxSummary],
    keep: impl Fn(&TxSummary) -> bool + Copy,
    mut between: impl FnMut(u32),
) -> u32 {
    let asked = count_load_more(app);
    let mut answered = 0u32;
    let mut pages = 0u32;
    for _ in 0..12 {
        fling_to_the_end(app);
        if asked.get() == answered {
            break;
        }
        answered = asked.get();
        if answer_next(vm, wallet, keep) {
            pages += 1;
            between(pages);
        }
        answered = asked.get().max(answered);
    }
    pages
}

/// P6-X46: a 650-row wallet (three full pages and a partial one). The user
/// spins the wheel to the end of the list, again after each page lands. The
/// list must reach the last row. Before the fix the list checked "near the
/// end" only at the moment of a scroll event: a fast spin was reported while
/// the list was still far from the end, the animation then carried it to the
/// end with no further event, and a wheel turn at the very end moves
/// nothing, so no page was ever asked for and Activity "ended" there.
#[test]
fn wheel_scrolls_to_the_end_load_every_page_of_650_rows() {
    let (app, vm) = app_on_activity();
    let wallet = wallet_rows(650);
    let first = core_page(&wallet, |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &first);
    settle();

    let pages = fling_through(&app, &vm, &wallet, |_| true, |_| {});
    assert_eq!(pages, 3, "three more pages after the first");
    assert_eq!(
        activity(&app).get_rows().row_count(),
        650,
        "the list reaches the history's last row"
    );
}

/// P6-X46, a chip and a live row: Received over a 1,300-row wallet (650
/// received rows = three full pages and a partial one), with a new payment
/// arriving at the top after the second page. Paging goes on to the end and
/// the new row is shown once.
#[test]
fn wheel_scrolls_page_received_to_the_end_with_a_new_row_between_pages() {
    let (app, vm) = app_on_activity();
    let wallet = wallet_rows(1_300);
    let received = |t: &TxSummary| t.net_sats > 0;
    click(&app, "Received filter");
    let first = core_page(&wallet, received, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &first);
    settle();

    let live = tx(900_000, 200_000, TxStatus::Unconfirmed, 5_000);
    let pages = fling_through(&app, &vm, &wallet, received, |page| {
        if page == 1 {
            let flush = UiFlush {
                txs: vec![live.clone()],
                ..Default::default()
            };
            vm.lock().expect("vm lock").handle_flush(&flush);
            settle();
        }
    });
    assert_eq!(pages, 3, "three more pages after the first");
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 651, "650 received rows and the new one");
    let live_id = live.txid.to_display_hex();
    assert_eq!(
        rows.iter().filter(|r| r.txid.as_str() == live_id).count(),
        1,
        "the new row is shown once"
    );
}

/// P6-X46, the trigger itself: the list comes to rest near its end with no
/// scroll event there, and must still ask for the next page. Headless, a
/// wheel event moves the list at once (the real wheel's animation needs the
/// winit phase), so the test gets the list there the other way a user can:
/// scrolled to just short of the end zone, then the window made taller.
/// Before the fix "near the end" was read only inside a scroll event, so the
/// list sat at its end and never asked.
#[test]
fn the_list_asks_for_more_when_it_rests_near_the_end_without_a_scroll() {
    let (app, vm) = app_on_activity();
    app.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(1024.0, 400.0),
    });
    settle();
    let wallet = wallet_rows(650);
    let first = core_page(&wallet, |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &first);
    settle();
    let (asked, sent) = send_load_more(&app, &vm);

    scroll_short_of_the_end(&app);
    assert_eq!(asked.get(), 0, "not near the end yet: nothing asked");

    // The window grows by 600 px: the list now shows through to its end.
    resize(&app, 1000.0);
    assert_eq!(
        asked.get(),
        1,
        "the list rests near its end and asks for the next page, once"
    );
    assert_eq!(sent.get(), 1, "the page goes out");
    assert!(
        activity(&app).get_loading_more(),
        "the page is in flight: the list shows it loading"
    );

    // Core's page lands; the list is far from the end again and stays quiet.
    assert!(answer_next(&vm, &wallet, |_| true));
    settle();
    assert!(!activity(&app).get_loading_more(), "the page landed");
    assert_eq!(activity(&app).get_rows().row_count(), 400);
    assert_eq!(asked.get(), 1, "one page per arrival at the end");
}

// ── P6-X48: the X46 trigger's edges, and a failed page ─────────────────────

/// The screen's load-more wiring as the app runs it, with the test as Core
/// (node-less, the VM has no Core to ask): every ask the list makes is
/// counted (`asked`); an ask the VM would send (its next-page plan is not
/// empty) goes in flight the way `issue_history` puts it there, so
/// `loading-more` turns true, and is counted too (`sent`). The test answers
/// it later with [`answer_next`] or an error result.
fn send_load_more(
    app: &rl_gui::App,
    vm: &Rc<Mutex<AppVm>>,
) -> (Rc<std::cell::Cell<u32>>, Rc<std::cell::Cell<u32>>) {
    let asked = Rc::new(std::cell::Cell::new(0u32));
    let sent = Rc::new(std::cell::Cell::new(0u32));
    let (a, s, v) = (asked.clone(), sent.clone(), vm.clone());
    activity(app).on_load_more_requested(move || {
        a.set(a.get() + 1);
        // A held lock here would be a deadlock in the app too: fail loudly.
        let mut g = v.try_lock().expect("the VM is free when the list asks");
        if !g.activity().next_page_plan().is_empty() {
            s.set(s.get() + 1);
            g.note_activity_page_in_flight();
        }
    });
    (asked, sent)
}

/// Resize the window to 1024 x `height` and let the list settle.
fn resize(app: &rl_gui::App, height: f32) {
    app.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(1024.0, height),
    });
    settle();
}

/// 200 rows of 48 px = 9,600 px. Scroll 8,640 px down: at a 400 px window
/// the end zone (half the list's height) is still more than 300 px away.
fn scroll_short_of_the_end(app: &rl_gui::App) {
    let at = slint::LogicalPosition::new(512.0, 300.0);
    for _ in 0..18 {
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position: at,
            delta_x: 0.0,
            delta_y: -480.0,
        });
        settle();
    }
}

/// A 400 px window on Activity with page 1 (200 rows) of `wallet` loaded.
fn page_one_at_400px(n: u32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, Vec<TxSummary>) {
    let (app, vm) = app_on_activity();
    resize(&app, 400.0);
    let wallet = wallet_rows(n);
    let first = core_page(&wallet, |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &first);
    settle();
    (app, vm, wallet)
}

/// P6-X48 (X46 review C2): a page that lands while the list still rests at
/// its end asks exactly once more (`loading-more` really goes true, then
/// false), and at the history's end a resize asks nothing.
#[test]
fn a_page_landing_at_the_end_asks_once_and_the_history_end_stays_quiet() {
    // 202 rows: page 2 is two rows, so the list stays at its end.
    let (app, vm, wallet) = page_one_at_400px(202);
    let (asked, sent) = send_load_more(&app, &vm);
    scroll_short_of_the_end(&app);
    resize(&app, 1000.0);
    assert_eq!((asked.get(), sent.get()), (1, 1), "one ask, one page out");
    assert!(activity(&app).get_loading_more(), "page 2 is in flight");
    settle();
    assert_eq!(
        asked.get(),
        1,
        "nothing more is asked while it is in flight"
    );

    // The last two rows land: the list is still at its end and asks once;
    // the VM has nothing left to send.
    assert!(answer_next(&vm, &wallet, |_| true));
    assert!(!activity(&app).get_loading_more(), "page 2 landed");
    assert_eq!(activity(&app).get_rows().row_count(), 202);
    assert_eq!(
        asked.get(),
        2,
        "the landing leaves the list at its end: one ask"
    );
    assert_eq!(sent.get(), 1, "the history ended: nothing goes out");

    // The history's end: a taller window asks nothing.
    resize(&app, 1200.0);
    settle();
    assert_eq!(asked.get(), 2, "no ask at the history's end after a resize");
    assert_eq!(sent.get(), 1);
}

/// P6-X48 (X46 review C1): the Activity screen stays alive while another
/// screen is shown, so its resting-at-the-end trigger must not ask from
/// there; coming back to Activity asks.
#[test]
fn a_hidden_activity_list_asks_nothing_until_it_is_shown_again() {
    let (app, vm, _wallet) = page_one_at_400px(650);
    let (asked, sent) = send_load_more(&app, &vm);
    scroll_short_of_the_end(&app);
    vm.lock().expect("vm lock").navigate(Screen::Home);
    settle();
    // The window grows while Home is shown: the hidden list reaches its end.
    resize(&app, 1000.0);
    assert_eq!(asked.get(), 0, "a hidden list asks nothing");
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    settle();
    assert_eq!(
        (asked.get(), sent.get()),
        (1, 1),
        "back on Activity it asks"
    );
}

/// P6-X48: a history page that fails. The user sees the activity toast,
/// "Loading older activity…" clears (before the fix the in-flight count
/// stayed up, so the list never asked again until a chip or search change),
/// the list resting at its end asks nothing more by itself (error, ask,
/// error, ... would loop), and the next visit to Activity asks for the same
/// page, which lands.
#[test]
fn a_failed_page_toasts_frees_the_list_and_the_next_visit_lands_it() {
    let (app, vm, wallet) = page_one_at_400px(650);
    let (asked, sent) = send_load_more(&app, &vm);
    scroll_short_of_the_end(&app);
    resize(&app, 1000.0);
    assert_eq!(sent.get(), 1, "page 2 goes out");
    assert!(activity(&app).get_loading_more());

    // Core's answer is an error, through the app's result channel.
    {
        let mut v = vm.lock().expect("vm lock");
        let generation = v.activity().generation();
        v.results_sender()
            .send(vm::VmResult::ActivityPageError {
                generation,
                asset_id: None,
            })
            .expect("result channel");
        assert!(v.pump_results(), "the error result is applied");
    }
    settle();
    assert!(app.get_toast_visible(), "the error toast is on screen");
    assert_eq!(
        app.get_toast_message().as_str(),
        "Failed to load activity history"
    );
    assert!(
        !activity(&app).get_loading_more(),
        "the list is not stuck loading"
    );
    for _ in 0..3 {
        settle();
    }
    assert_eq!(sent.get(), 1, "one failure asks nothing more by itself");
    let asks = asked.get();

    // The next visit asks for the same page, and it lands.
    vm.lock().expect("vm lock").navigate(Screen::Home);
    settle();
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    settle();
    assert_eq!(asked.get(), asks + 1, "back on Activity the list asks");
    assert_eq!(sent.get(), 2, "the failed page goes out again");
    assert!(answer_next(&vm, &wallet, |_| true));
    assert!(!activity(&app).get_loading_more(), "page 2 landed");
    assert_eq!(activity(&app).get_rows().row_count(), 400);
}

/// The screen's line when a page failed and nothing shows (P6-X48 review
/// C2, the owner, 11-26).
const LOAD_FAILED: &str = "Couldn't load activity. Open Activity page again to retry.";

/// One history page answered with an error through the app's result
/// channel, under `generation` (`None` = the current question's).
fn fail_page(vm: &Rc<Mutex<AppVm>>, generation: Option<u64>, asset_id: Option<&str>) {
    {
        let mut v = vm.lock().expect("vm lock");
        let generation = generation.unwrap_or_else(|| v.activity().generation());
        v.results_sender()
            .send(vm::VmResult::ActivityPageError {
                generation,
                asset_id: asset_id.map(str::to_owned),
            })
            .expect("result channel");
        let _ = v.pump_results();
    }
    settle();
}

/// Whether an element with this accessible label (a Text's text) renders.
fn shows(app: &rl_gui::App, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .is_some()
}

/// P6-X48 review C2 (the owner, 11-26): page 1 fails, so the list is empty.
/// The screen says the load failed and how to retry, not "No activity yet"
/// (the toast still shows, but it goes away). Entering Activity again
/// clears the line with the retry, and the page lands.
#[test]
fn a_failed_first_page_says_the_load_failed_until_the_next_visit() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").note_activity_page_in_flight();
    settle();
    assert!(shows(&app, "Loading activity…"), "page 1 is in flight");

    fail_page(&vm, None, None);
    assert!(activity(&app).get_load_failed());
    assert!(shows(&app, LOAD_FAILED), "the failure line shows");
    assert!(
        !shows(&app, "No activity yet"),
        "not the empty wallet's line"
    );
    assert!(app.get_toast_visible(), "the toast shows too");
    assert_eq!(
        app.get_toast_message().as_str(),
        "Failed to load activity history"
    );

    vm.lock().expect("vm lock").navigate(Screen::Home);
    settle();
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    settle();
    assert!(!activity(&app).get_load_failed(), "the visit retries");
    assert!(!shows(&app, LOAD_FAILED));
    vm.lock().expect("vm lock").note_activity_page_in_flight();
    settle();
    assert!(shows(&app, "Loading activity…"), "the retry is in flight");
    let wallet = wallet_rows(450);
    let first = core_page(&wallet, |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &first);
    settle();
    assert_eq!(activity(&app).get_rows().row_count(), 200, "page 1 landed");
    assert!(!shows(&app, LOAD_FAILED));
}

/// P6-X153 (the owner, 12-01): while the wallet's first scan runs the screen
/// says that the list is not whole yet, where "Loading activity" and the
/// empty line stand, with and without rows; a failed page still says so.
#[test]
fn activity_says_that_the_first_scan_still_runs() {
    let note = "The wallet is still syncing. All your activity appears once it is synced.";
    let (app, vm) = app_on_activity();
    let scan = |on: bool| {
        let mut v = vm.lock().expect("vm lock");
        v.set_first_scan_seam(Some(on));
        v.on_auto_lock_tick();
        drop(v);
        settle();
    };
    vm.lock().expect("vm lock").note_activity_page_in_flight();
    settle();
    assert!(shows(&app, "Loading activity…"));
    assert!(!shows(&app, note));

    scan(true);
    assert!(shows(&app, note), "a page in flight");
    assert!(!shows(&app, "Loading activity…"));

    fail_page(&vm, None, None);
    assert!(shows(&app, LOAD_FAILED), "a failure says so");
    assert!(!shows(&app, note));

    vm.lock().expect("vm lock").navigate(Screen::Home);
    settle();
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    settle();
    let wallet = wallet_rows(3);
    let first = core_page(&wallet, |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &first);
    settle();
    assert_eq!(activity(&app).get_rows().row_count(), 3);
    assert!(shows(&app, note), "rows found so far, and the note");
    let empty = core_page(&[], |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &empty);
    settle();

    // The next wallet's scan state reaches a hidden Activity too.
    vm.lock().expect("vm lock").navigate(Screen::Home);
    scan(false);
    vm.lock().expect("vm lock").navigate(Screen::Activity);
    settle();
    assert!(!shows(&app, note), "the scan is through");
}

/// P6-X48 review (missing case 1): on the Assets chip both assets' first
/// pages are in flight and Coin B's fails. The in-flight count goes 2 -> 1,
/// so "Loading activity…" stays on for Coin A, the screen does not say the
/// load failed, and once Coin A's full page lands only Coin A pages on, from
/// its own last row.
#[test]
fn one_failing_asset_leaves_the_other_loading_and_paging() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").apply_aux(
        Vec::new(),
        vec![coin("aaaa1111", "Coin A"), coin("bbbb2222", "Coin B")],
    );
    click(&app, "RTM filter");
    {
        let mut v = vm.lock().expect("vm lock");
        v.note_activity_page_in_flight();
        v.note_activity_page_in_flight();
        assert_eq!(v.activity().outstanding(), 2, "one page 1 per asset");
    }
    settle();

    fail_page(&vm, None, Some("bbbb2222"));
    assert_eq!(vm.lock().expect("vm lock").activity().outstanding(), 1);
    assert!(activity(&app).get_loading_more(), "Coin A is still loading");
    assert!(!activity(&app).get_load_failed());
    assert!(shows(&app, "Loading activity…"));
    assert!(!shows(&app, LOAD_FAILED));

    let wallet = wallet_rows(450);
    let page = core_page(&wallet, |_| true, None);
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(Some("aaaa1111".into()), &page);
    settle();
    assert!(!activity(&app).get_loading_more());
    assert_eq!(activity(&app).get_rows().row_count(), 200, "Coin A's page");
    assert!(!shows(&app, LOAD_FAILED));
    let plan = vm.lock().expect("vm lock").activity().next_page_plan();
    let plan: Vec<_> = plan
        .into_iter()
        .map(|(ctx, before)| (ctx.map(|a| a.asset_id), before))
        .collect();
    assert_eq!(
        plan,
        vec![(Some("aaaa1111".to_owned()), cursor_of(&page))],
        "only Coin A pages on, from its own last row"
    );
}

/// P6-X48 review (missing case 2): All's page 1 is in flight when the user
/// taps Received, then All's request fails. The failure belongs to the old
/// question, so it shows no toast and no failure line, and Received's page
/// stays in flight. A failure of Received's own page does both.
#[test]
fn a_failure_of_the_previous_chip_shows_nothing() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").note_activity_page_in_flight();
    let old = vm.lock().expect("vm lock").activity().generation();
    click(&app, "Received filter");
    vm.lock().expect("vm lock").note_activity_page_in_flight();
    settle();
    assert!(!app.get_toast_visible(), "no toast before the failure");

    fail_page(&vm, Some(old), None);
    assert!(
        !app.get_toast_visible(),
        "the old question's failure is quiet"
    );
    assert!(!activity(&app).get_load_failed());
    assert!(!shows(&app, LOAD_FAILED));
    assert_eq!(
        vm.lock().expect("vm lock").activity().outstanding(),
        1,
        "Received's page is still in flight"
    );
    assert!(shows(&app, "Loading activity…"));

    fail_page(&vm, None, None);
    assert!(
        app.get_toast_visible(),
        "the current question's failure toasts"
    );
    assert_eq!(
        app.get_toast_message().as_str(),
        "Failed to load activity history"
    );
    assert!(shows(&app, LOAD_FAILED));
}

// ── P6-X76b: the future row's lock badge ────────────────────────────────────

/// A long time-locked future's row carries the badge (closed padlock words,
/// the short form, the time left); a non-future row carries none; Core's
/// `spendable` flip opens the padlock and keeps "Spendable".
#[test]
fn future_row_carries_the_lock_badge() {
    let (app, vm) = app_on_activity();

    // Newest first: tx 90 (t=450) leads — it is the future.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[
            tx(1, 300, TxStatus::Confirmed, 40_000_000),
            tx(90, 450, TxStatus::Confirmed, -2_000_000_000),
        ],
    );
    for r in 0..activity(&app).get_rows().row_count() {
        assert_eq!(
            activity(&app)
                .get_rows()
                .row_data(r)
                .expect("row")
                .badge_kind
                .as_str(),
            "",
            "no badge before the locks arrive"
        );
    }

    // The locks land through the same read the Futures page shows.
    vm.lock()
        .expect("vm lock")
        .apply_aux(vec![future_lock(90, 0, 10_000)], vec![]);

    let r0 = activity(&app).get_rows().row_data(0).expect("row 0");
    assert_eq!(r0.badge_kind.as_str(), "future");
    assert!(!r0.badge_unlocked, "the closed padlock");
    // P6-X111: the pill says the state with the time left.
    assert_eq!(r0.badge_word.as_str(), "Locked: 2 h 46 min");
    let r1 = activity(&app).get_rows().row_data(1).expect("row 1");
    assert_eq!(r1.badge_kind.as_str(), "", "a non-future row has no badge");
    assert_eq!(r1.badge_word.as_str(), "");
    assert!(!r1.badge_unlocked);

    // Core's flag flips: the padlock opens, and the mature INCOMING coin
    // keeps "Spendable" (the rows' established word, in the detail's badge
    // line; the pill reads the state only).
    let mut mature = future_lock(90, 0, 10_000);
    mature.spendable = true;
    vm.lock().expect("vm lock").apply_aux(vec![mature], vec![]);
    let r0 = activity(&app).get_rows().row_data(0).expect("row 0");
    assert_eq!(r0.badge_kind.as_str(), "future");
    assert!(r0.badge_unlocked);
    assert_eq!(r0.badge_word.as_str(), "Unlocked");
}

/// The owner's case (P6-X111): an UNCONFIRMED outgoing future (5 blocks +
/// 1 hour, -20 RTM) carries its lock badge in the countdown slot — at the
/// card's widths (480, 560, 757 and 1280 px) the amount stays whole and
/// inside the row, the long title keeps a positive width, and the pill
/// overlaps neither of them (the review measured the long sentence pushing
/// "-20.00000000 RTM" about 110 px past the row edge and squeezing the title
/// to nothing); under the row's 560 px width the pill shows its icon only.
#[test]
fn the_unconfirmed_future_row_fits_its_row_at_480_560_757_and_1280() {
    let (app, vm) = app_on_activity();
    let _wide = EightPlaces::set();
    let amount = "-20.00000000 RTM";
    let title = "Transfer to the long-named cold-storage vault account";
    let row = tx_label(90, 450, TxStatus::Unconfirmed, -2_000_000_000, title);
    // The lock must carry the SAME txid as the row (tx_label(90)'s bytes).
    let txid = row.txid;
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[row]);

    // The lock lands through the badge read — unconfirmed (no confirming
    // height, no confirming time), both triggers present: the pill says the
    // rule.
    let unconfirmed = FutureLock {
        txid,
        amount_sats: 2_000_000_000,
        maturity: Some(5),
        lock_time: Some(3_600),
        confirmed_height: None,
        confirmed_time: None,
        spendable: false,
        direction: FutureDirection::Outgoing,
        recipient: Some("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh".to_owned()),
    };
    vm.lock()
        .expect("vm lock")
        .apply_aux(vec![unconfirmed], vec![]);

    let r0 = activity(&app).get_rows().row_data(0).expect("row 0");
    assert_eq!(r0.badge_kind.as_str(), "future");
    assert!(!r0.badge_unlocked);
    assert_eq!(r0.badge_word.as_str(), "Locked: 5 blocks / 1 h");

    let rect = |e: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, s.width, s.height)
    };
    // The 2-D overlap of two rects, per axis (0 when apart).
    let overlap = |(ax, ay, aw, ah): (f32, f32, f32, f32),
                   (bx, by, bw, bh): (f32, f32, f32, f32)| {
        (
            (ax + aw).min(bx + bw) - ax.max(bx),
            (ay + ah).min(by + bh) - ay.max(by),
        )
    };

    // The card's widths: 480 (the minimum window), 560 (the row breakpoint,
    // the row still under 560 px wide), 757 and 1280.
    for (w, h) in [
        (480.0_f32, 360.0),
        (560.0, 360.0),
        (757.0, 500.0),
        (1280.0, 700.0),
    ] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        settle();
        let at = format!("Activity at {w}x{h}");

        // The row itself: its touch area spans the row exactly (tappable).
        let row_box =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
                .next()
                .unwrap_or_else(|| panic!("{at}: the future row renders"));
        let row = rect(&row_box);
        let title_el = ElementHandle::find_by_accessible_label(app.as_ref(), title)
            .next()
            .unwrap_or_else(|| panic!("{at}: the title renders"));
        let amount_el = ElementHandle::find_by_accessible_label(app.as_ref(), amount)
            .next()
            .unwrap_or_else(|| panic!("{at}: {amount} renders"));
        // The pill reads its full word even when it shows the icon only
        // (narrow), so the accessible label finds it at every width.
        let pill = ElementHandle::find_by_accessible_label(app.as_ref(), "Locked: 5 blocks / 1 h")
            .next()
            .unwrap_or_else(|| panic!("{at}: the row badge renders"));
        let (title_r, amount_r, pill_r) = (rect(&title_el), rect(&amount_el), rect(&pill));

        // Under the row's 560 px width the pill shows its icon ONLY — its
        // box stays small; above it the word joins the icon (a wide box).
        let narrow_row = row.2 < 560.0;
        assert_eq!(
            (pill_r.2 < 40.0),
            narrow_row,
            "{at}: the pill is {:.1} px wide ({})",
            pill_r.2,
            if narrow_row {
                "icon-only expected"
            } else {
                "word expected"
            }
        );

        // The amount: whole (not clipped) and inside the row.
        let (ax, ay, aw, ah) = amount_r;
        assert!(
            aw >= amount_natural_width(amount) - 0.5,
            "{at}: {amount} clipped"
        );
        assert!(
            ax >= row.0 - 0.5 && ax + aw <= row.0 + row.2 + 0.5,
            "{at}: the amount spans {ax:.1}..{:.1}, past the row ({:.1}..{:.1})",
            ax + aw,
            row.0,
            row.0 + row.2
        );
        let _ = ay + ah; // vertical bounds: centred in the 48 px row
        // The title keeps a positive width (the long sentence squeezed it
        // to nothing).
        assert!(
            title_r.2 > 0.5,
            "{at}: the title is {:.1} px wide",
            title_r.2
        );
        // The pill overlaps neither: a 1 px antialiasing touch is not a
        // collision; the review's C6 case (~57 px into the title column)
        // is far above the tolerance.
        for (ox, oy) in [overlap(pill_r, title_r), overlap(pill_r, amount_r)] {
            assert!(
                !(ox > 1.5 && oy > 1.5),
                "{at}: the pill overlaps by {ox:.1}x{oy:.1} px"
            );
        }
    }
}

// ── 15. The dates filter (P6-X143): the drop-down, the custom-day card, the row ─

/// Open the "Dates" drop-down and click the named option.
fn pick_dates_option(app: &rl_gui::App, option: &str) {
    click(app, "Dates");
    settle();
    click(app, option);
    settle();
}

/// The element labelled `label` as an (x, y, w, h) box, or `None` when it
/// does not render.
fn box_of(app: &rl_gui::App, label: &str) -> Option<(f32, f32, f32, f32)> {
    let el = ElementHandle::find_by_accessible_label(app, label).next()?;
    let (p, s) = (el.absolute_position(), el.size());
    Some((p.x, p.y, s.width, s.height))
}

/// Walk the keyboard focus ring (Tab presses from where it is now) until
/// exactly one ring sits on `el`.
fn tab_to(app: &rl_gui::App, el: &ElementHandle, what: &str, max: usize) {
    for _ in 0..max {
        press_key(app, Key::Tab);
        settle();
        if rings(app).len() == 1 && ring_on(app, el) {
            return;
        }
    }
    panic!("Tab never reached {what} (rings {:?})", rings(app));
}

/// Pick "Past 7 days": the next page query carries the `from` bound, both
/// older-than-7-days rows are gone from the list, and the empty list says
/// "No transactions match these filters" (not "No activity yet").
#[test]
fn activity_dates_past7_narrows_the_query_and_the_empty_list_says_so() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    // Both rows are older than 7 days.
    let now = rl_gui::vm::home::unix_now();
    let wallet = [
        tx(1, now - 10 * 86_400, TxStatus::Final, 50_000_000),
        tx(2, now - 30 * 86_400, TxStatus::Final, -40_000_000),
    ];
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &core_page(&wallet, |_| true, None));
    assert_eq!(activity(&app).get_rows().row_count(), 2, "both rows show");

    pick_dates_option(&app, "Past 7 days");

    let q = vm
        .lock()
        .expect("vm lock")
        .activity()
        .page_query(&None::<rl_gui::vm::activity::AssetRef>, None);
    let from = q.from.expect("the Past 7 days choice carries a from bound");
    assert!(
        from > now - 8 * 86_400 && from <= now,
        "from is ~7 days back (from {from}, now {now})"
    );
    assert_eq!(
        vm.lock()
            .expect("vm lock")
            .activity()
            .dates()
            .discriminant(),
        1,
        "the VM holds Past7"
    );
    assert_eq!(
        vm.lock().expect("vm lock").activity().dates_text(),
        "Past 7 days",
        "the drop-down shows the choice"
    );

    // Core's narrowed answer: neither row survives the 7-day window.
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &core_page(&wallet, |t| t.timestamp >= from, None));
    assert_eq!(
        activity(&app).get_rows().row_count(),
        0,
        "both rows are older than 7 days"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "No transactions match these filters"
        )
        .next()
        .is_some(),
        "the narrowed empty state"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_none(),
        "not the un-narrowed empty state"
    );
}

/// Pick "Custom", open the From side, roll the month wheel back a month with
/// the keyboard, Done: the button shows the day and the query carries it.
/// Escape closes the card without a change; the ✕ clears the day.
#[test]
fn activity_dates_custom_picks_from_with_the_wheel_escapes_and_clears() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    // Today rolls to the real date — otherwise the wheels are pinned to the
    // genesis day (the export test's rule) and there is nowhere to roll.
    vm.lock().expect("vm lock").on_auto_lock_tick();
    let now = rl_gui::vm::home::unix_now();
    let wallet = [tx(1, now - 3 * 86_400, TxStatus::Final, 50_000_000)];
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &core_page(&wallet, |_| true, None));

    pick_dates_option(&app, "Custom");

    // While open the sides read their default words.
    assert!(
        box_of(&app, "From: First transaction").is_some(),
        "the From button"
    );
    assert!(box_of(&app, "To: Today").is_some(), "the To button");

    // Open From; the keyboard focus walks to the month wheel; one press
    // rolls it back a month (the row's day keeps its day number).
    click(&app, "From: First transaction");
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Start date")
            .next()
            .is_some(),
        "the card opens over the list"
    );
    tab_to(
        &app,
        &by_label_role(&app, "Month", AccessibleRole::Spinbox),
        "the month wheel",
        80,
    );
    press_key(app.as_ref(), Key::UpArrow);
    settle();

    click(&app, "Done");
    settle();

    // The button shows the picked day; the next query carries it.
    let dates = vm.lock().expect("vm lock").activity().dates();
    let picked = match dates {
        rl_gui::vm::activity::Dates::Custom {
            from: Some(day), ..
        } => day,
        other => panic!("Done set the From day (got {other:?})"),
    };
    let shown = rl_gui::vm::export::day_text(picked);
    assert!(
        box_of(&app, &format!("From: {shown}")).is_some(),
        "the From button reads \"{shown}\""
    );
    let q = vm
        .lock()
        .expect("vm lock")
        .activity()
        .page_query(&None::<rl_gui::vm::activity::AssetRef>, None);
    let from_secs = q.from.expect("the Custom choice carries a from bound");
    assert!(
        from_secs <= now,
        "the From day ({from_secs}) is not in the future"
    );

    // The row is newer than the From day, so Core's narrowed page keeps it.
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &core_page(&wallet, |t| t.timestamp >= from_secs, None),
    );
    assert_eq!(
        activity(&app).get_rows().row_count(),
        1,
        "the row is newer than the From day"
    );

    // "Custom" picked again keeps the day.
    pick_dates_option(&app, "Custom");
    assert!(
        box_of(&app, &format!("From: {shown}")).is_some(),
        "the day is kept"
    );

    // The day's button opens the card on it.
    click(&app, &format!("From: {shown}"));
    settle();
    assert_eq!(
        vm.lock().expect("vm lock").activity().picking(),
        1,
        "the From side is picked again"
    );

    // Escape closes the card without a change.
    escape(&app);
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Start date")
            .next()
            .is_none(),
        "the card is gone"
    );
    assert_eq!(
        vm.lock().expect("vm lock").activity().picking(),
        0,
        "nothing is being picked"
    );
    assert!(
        box_of(&app, &format!("From: {shown}")).is_some(),
        "the day is kept"
    );

    // The ✕ clears the day: no card, the side is open again.
    click(&app, "Clear start date");
    settle();
    assert_eq!(vm.lock().expect("vm lock").activity().picking(), 0);
    assert!(
        box_of(&app, "From: First transaction").is_some(),
        "the side is open again"
    );
    let q = vm
        .lock()
        .expect("vm lock")
        .activity()
        .page_query(&None::<rl_gui::vm::activity::AssetRef>, None);
    assert_eq!(q.from, None, "no bound is left");
}

/// The drop-down by keyboard: Space opens it, the arrows move, Return picks,
/// Escape closes without a change; the focus ring is on the button after.
#[test]
fn activity_dates_by_keyboard() {
    let (app, vm) = app_on_activity();
    let button = by_label_role(&app, "Dates", AccessibleRole::Combobox);
    let chosen = || {
        vm.lock()
            .expect("vm lock")
            .activity()
            .dates()
            .discriminant()
    };
    tab_to(&app, &button, "the dates drop-down", 80);
    press_key(app.as_ref(), Key::Space);
    settle();
    assert!(activity(&app).get_dates_open(), "Space opens the list");
    press_key(app.as_ref(), Key::DownArrow);
    press_key(app.as_ref(), Key::DownArrow);
    press_key(app.as_ref(), Key::Return);
    settle();
    assert!(!activity(&app).get_dates_open());
    assert_eq!(chosen(), 2, "Past 30 days");
    assert!(ring_on(&app, &button), "the focus is back on the button");

    press_key(app.as_ref(), Key::Space);
    settle();
    press_key(app.as_ref(), Key::DownArrow);
    press_key(app.as_ref(), Key::Escape);
    settle();
    assert!(!activity(&app).get_dates_open(), "Escape closes the list");
    assert_eq!(chosen(), 2, "and changes nothing");
    assert!(ring_on(&app, &button), "the focus is back on the button");

    // A press outside closes it too.
    click(&app, "Dates");
    settle();
    assert!(activity(&app).get_dates_open());
    click(&app, "Activity");
    settle();
    assert!(!activity(&app).get_dates_open());
    assert_eq!(chosen(), 2);
}

/// From after To: the side just set wins, and both buttons show the same
/// day.
#[test]
fn activity_dates_custom_from_after_to_takes_the_same_day() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").on_auto_lock_tick();
    let now = rl_gui::vm::home::unix_now();
    let wallet = [tx(1, now - 3 * 86_400, TxStatus::Final, 50_000_000)];
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &core_page(&wallet, |_| true, None));
    pick_dates_option(&app, "Custom");
    // Core's page for the Custom range arrives: the From side's default is
    // the oldest row's day (the wallet's first transaction).
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &core_page(&wallet, |_| true, None));

    // From: roll the month FORWARD → a day after the To side's.
    click(&app, "From: First transaction");
    settle();
    tab_to(
        &app,
        &by_label_role(&app, "Month", AccessibleRole::Spinbox),
        "the month wheel",
        80,
    );
    press_key(app.as_ref(), Key::DownArrow);
    settle();
    click(&app, "Done");
    settle();

    // To: today's day; roll the month back two → before the From day.
    click(&app, "To: Today");
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "End date")
            .next()
            .is_some(),
        "the To card opens"
    );
    tab_to(
        &app,
        &by_label_role(&app, "Month", AccessibleRole::Spinbox),
        "the month wheel",
        80,
    );
    press_key(app.as_ref(), Key::UpArrow);
    settle();
    press_key(app.as_ref(), Key::UpArrow);
    settle();
    click(&app, "Done");
    settle();

    // The side just set wins: both sides show the same day.
    let dates = vm.lock().expect("vm lock").activity().dates();
    let (from_d, to_d) = match dates {
        rl_gui::vm::activity::Dates::Custom {
            from: Some(f),
            to: Some(t),
        } => (f, t),
        other => panic!("both sides are set (got {other:?})"),
    };
    assert_eq!(from_d, to_d, "From took the To day");
    let shown = rl_gui::vm::export::day_text(from_d);
    assert!(
        box_of(&app, &format!("From: {shown}")).is_some(),
        "the From button reads \"{shown}\""
    );
    assert!(
        box_of(&app, &format!("To: {shown}")).is_some(),
        "the To button reads \"{shown}\""
    );
}

/// While the wallet locks, the picker card closes.
#[test]
fn activity_dates_picker_closes_when_the_wallet_locks() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").on_auto_lock_tick();
    let now = rl_gui::vm::home::unix_now();
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &core_page(
            &[tx(1, now - 3 * 86_400, TxStatus::Final, 1)],
            |_| true,
            None,
        ),
    );
    pick_dates_option(&app, "Custom");
    click(&app, "From: First transaction");
    settle();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Start date")
            .next()
            .is_some(),
        "the card is open"
    );

    // The lock lands through the app's result channel.
    {
        let mut v = vm.lock().expect("vm lock");
        v.results_sender()
            .send(vm::VmResult::Lock)
            .expect("the result channel");
        assert!(v.pump_results(), "the lock result is applied");
    }
    settle();
    assert_eq!(
        vm.lock().expect("vm lock").activity().picking(),
        0,
        "the picker closed"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Start date")
            .next()
            .is_none(),
        "the card is gone"
    );
}

/// At 480 × 700 and 1024 × 700 the chips, the switches (with aux) and the
/// drop-down all fit inside the window and none of them overlaps.
#[test]
fn activity_filter_row_fits_480_and_1024_with_and_without_switches() {
    // One app, five window states: the testing backend's platform is
    // thread-local and a second init in the same test would panic, so the
    // wallet grows (aux appears once) while the window shrinks and grows
    // around it.
    let (app, vm) = app_on_activity();
    let base = ["All filter", "Received filter", "Sent filter", "Dates"];
    let auxed = [
        "All filter",
        "Received filter",
        "Sent filter",
        "RTM filter",
        "Futures filter",
        "Assets filter",
        "Dates",
    ];
    let check = |width: f32, labels: &[&str]| {
        app.window().dispatch_event(WindowEvent::Resized {
            size: slint::LogicalSize::new(width, 700.0),
        });
        settle();
        let boxes: Vec<_> = labels.iter().filter_map(|l| box_of(&app, l)).collect();
        assert_eq!(
            boxes.len(),
            labels.len(),
            "every part is on screen at {width} px"
        );
        check_filter_layout(width, 700.0, &boxes);
    };
    // 480 and 1024 without aux: three chips and the drop-down only.
    check(480.0, &base);
    check(1024.0, &base);
    // All three switches show.
    vm.lock().expect("vm lock").apply_aux(
        vec![future_lock(90, 3_600, 3_600)],
        vec![coin("aaaa1111", "Coin A")],
    );
    settle();
    // 1024 and 480 with the switches.
    check(1024.0, &auxed);
    check(480.0, &auxed);
}

/// Every box is inside the window (a 1 px antialiasing touch is not a
/// collision) and no two boxes overlap.
fn check_filter_layout(width: f32, height: f32, boxes: &[(f32, f32, f32, f32)]) {
    let overlap = |(ax, ay, aw, ah): (f32, f32, f32, f32),
                   (bx, by, bw, bh): (f32, f32, f32, f32)| {
        (
            (ax + aw).min(bx + bw) - ax.max(bx),
            (ay + ah).min(by + bh) - ay.max(by),
        )
    };
    for (i, (x, y, w, h)) in boxes.iter().enumerate() {
        assert!(
            *x >= -0.5 && *y >= -0.5 && x + w <= width + 0.5 && y + h <= height + 0.5,
            "part {i} ({x:.1}, {y:.1}, {w:.1} x {h:.1}) is inside the {width}x{height:.0} window"
        );
    }
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let (ox, oy) = overlap(boxes[i], boxes[j]);
            assert!(
                !(ox > 1.5 && oy > 1.5),
                "parts {i} and {j} overlap by {ox:.1}x{oy:.1} px"
            );
        }
    }
}
