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
use rl_core::api::{AssetBalance, FutureDirection, FutureLock, TxStatus, TxSummary};
use rl_core::{AssetMeta, BlockHash, Txid};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};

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

    // Received (chip 1): only the positive-net rows.
    ElementHandle::find_by_accessible_label(app.as_ref(), "Received filter")
        .next()
        .expect("the Received chip")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(
        activity(&app).get_selected_filter(),
        1,
        "the chip selects itself"
    );
    let recv = activity(&app).get_rows();
    assert_eq!(
        recv.row_count(),
        3,
        "Received keeps only the positive-net rows"
    );
    assert!(recv.iter().all(|r| r.trailing.as_str().starts_with('+')));

    // Futures (chip 3): the lock row with its countdown.
    ElementHandle::find_by_accessible_label(app.as_ref(), "Futures filter")
        .next()
        .expect("the Futures chip")
        .mock_single_click(PointerEventButton::Left);
    let fut = activity(&app).get_rows();
    assert_eq!(fut.row_count(), 1, "Futures shows the lock row");
    assert!(
        fut.row_data(0)
            .expect("row 0")
            .countdown
            .as_str()
            .starts_with("in "),
        "the unlock countdown renders ({})",
        fut.row_data(0).expect("row 0").countdown.as_str()
    );

    // Assets (chip 4): the per-asset rows, titled by the asset name.
    ElementHandle::find_by_accessible_label(app.as_ref(), "Assets filter")
        .next()
        .expect("the Assets chip")
        .mock_single_click(PointerEventButton::Left);
    let assets = activity(&app).get_rows();
    assert_eq!(assets.row_count(), 1, "Assets shows the coin's history");
    assert_eq!(
        assets.row_data(0).expect("row 0").title.as_str(),
        "Coin A",
        "the row is titled by the asset name"
    );

    // Back to All.
    ElementHandle::find_by_accessible_label(app.as_ref(), "All filter")
        .next()
        .expect("the All chip")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(activity(&app).get_rows().row_count(), 5);
}

// ── 4. paging: 450 rows across three pages, three shared timestamps ────────

#[test]
fn activity_paging_450_rows_no_dupe() {
    let (app, vm) = app_on_activity();
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    // Timestamps within the last day of the wall clock: the subtitles then
    // read "… ago" (older rows would render a calendar date instead).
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
    assert!(
        rows.row_data(0)
            .expect("row 0")
            .subtitle
            .as_str()
            .contains("ago")
    );
    assert!(
        rows.row_data(449)
            .expect("row 449")
            .subtitle
            .as_str()
            .contains("ago")
    );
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

/// P6-UI2c: a long label ends in an ellipsis BEFORE the amount column — the
/// title box is constrained to the space before the fixed 112 px column
/// (before, the long labels clipped hard at the row edge — P6-FSHOTS-R:
/// activity-long). The rendered "…" glyph itself is pinned by the
/// activity-long scene's shot; headless, this pins the geometry that makes
/// the elide room exist: the title box ends before the column, the column is
/// 112 px wide, right-aligned in the row. The row ids (`row-title`,
/// `row-amount`) exist for exactly this test.
#[test]
fn activity_long_label_elides_before_the_amount_column() {
    let (app, vm) = app_on_activity();

    let long = "AlphaBetaGammaDeltaEpsilonZetaEtaThetaIotaKappaLambdaMuNuXiOmicronPiRho";
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx_label(7, 1_000, TxStatus::Final, 10, long)]);
    vm.lock().expect("vm lock").handle_flush(&tip_flush(50));
    settle();

    // The title text carries the FULL label (no truncation of the data —
    // the elide is render-side only; a Text exposes its text as its
    // accessible label). The match itself is the check.
    let _title_data = ElementHandle::find_by_accessible_label(app.as_ref(), long)
        .next()
        .expect("the row renders, full label intact");

    // The row's rectangle (by id — the cell's accessible label is the
    // concatenated readout, so the exact-title lookup above lands on the
    // title text, not the row).
    let cell = ElementHandle::find_by_element_id(app.as_ref(), "ActivityScreen::cell")
        .next()
        .expect("the row's cell (by id)");

    let title = ElementHandle::find_by_element_id(app.as_ref(), "ActivityScreen::row-title")
        .next()
        .expect("the row's title text (by id)");
    let amount = ElementHandle::find_by_element_id(app.as_ref(), "ActivityScreen::row-amount")
        .next()
        .expect("the row's amount column (by id — its role is none)");

    let t = title.absolute_position();
    let ts = title.size();
    let a = amount.absolute_position();
    let as_ = amount.size();

    // 1. The title box ends BEFORE the amount column — no overlap.
    assert!(
        t.x + ts.width <= a.x + 1.0,
        "the title ({:.1}..{:.1}) must end before the amount column starts ({:.1}) — the label elides, it does not overlap the column",
        t.x,
        t.x + ts.width,
        a.x
    );
    // 2. The column is 112 px wide (the fixed amount column).
    assert!(
        (as_.width - 112.0).abs() <= 1.0,
        "the amount column is 112 px wide (got {:.1})",
        as_.width
    );
    // 3. Right-aligned: the column's right edge sits at the row content's
    // right edge (cell minus its s3 padding).
    let c = cell.absolute_position();
    let cs = cell.size();
    assert!(
        (a.x + as_.width - (c.x + cs.width - 12.0)).abs() <= 1.0,
        "the amount column is right-aligned in the row (column right edge {:.1} vs row content right edge {:.1})",
        a.x + as_.width,
        c.x + cs.width - 12.0
    );
    // 4. The long label actually filled its constrained box (a short label
    //    would leave it empty — this is the long-label case).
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

    let search = ElementHandle::find_by_accessible_label(app.as_ref(), "field")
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
    assert_eq!(vm.lock().expect("vm lock").activity().label(), "bo");
    assert_eq!(activity(&app).get_rows().row_count(), 1, "bob");
    assert_eq!(search.accessible_value().as_deref(), Some("bo"));
}
