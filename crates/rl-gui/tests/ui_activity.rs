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

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::api::{AssetBalance, FutureLock, TxStatus, TxSummary};
use rl_core::{AssetMeta, BlockHash, Txid};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::PointerEventButton;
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
    // Newest first: t=400 leads.
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Pending,
        "unconfirmed → the Pending badge"
    );
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "",
        "Pending carries no count"
    );

    // A Confirmed tx at height 1_997 under tip 2_000 → the badge reads
    // "Confirmed 4" (2000 − 1997 + 1 — Claude 11-10: the badge shows the
    // COUNT; Home's empty label is NOT copied here).
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[tx_h(7, 1_997, 350, TxStatus::Confirmed, 100_000_000)],
    );
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 4, "the new row upserts in");
    let confirmed = rows.row_data(1).expect("row 1").clone();
    assert_eq!(
        confirmed.badge_status,
        rl_gui::BadgeStatus::Confirmed,
        "a mined-but-unfinal tx → the Confirmed badge"
    );
    assert_eq!(
        confirmed.badge_label.as_str(),
        "4",
        "the badge carries the confirmation count (2000 − 1997 + 1)"
    );
}

// ── 2. a TxChanged flush updates the row's badge (upsert, no growth) ───────

#[test]
fn activity_tx_changed_updates_badge() {
    let (app, vm) = app_on_activity();

    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[tx(1, 100, TxStatus::Unconfirmed, 10)]);
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 1);
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Pending
    );

    // InstantSend fires for that tx: the SAME row flips to the Instant
    // badge (PLAN §7.2), and the first-sight note explains it.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, 100, TxStatus::Instant, 10)],
        ..Default::default()
    });
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 1, "the upsert replaces, it does not grow");
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Instant,
        "the badge flips to Instant"
    );
    assert!(
        !activity(&app).get_note().as_str().is_empty(),
        "the InstantSend note explains the new badge"
    );

    // Then the block lands (height 2000): Confirmed — no tip yet, so the
    // count is still empty.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx_h(1, 2_000, 100, TxStatus::Confirmed, 10)],
        ..Default::default()
    });
    let rows = activity(&app).get_rows();
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Confirmed
    );
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "",
        "no tip yet → no count"
    );
    // The tip arrives: the count appears without any new page.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_100));
    let rows = activity(&app).get_rows();
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "101",
        "2100 − 2000 + 1 confirmations"
    );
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
        ],
    );
    assert_eq!(activity(&app).get_rows().row_count(), 3);

    // The search field filters by label (`HistoryQuery.label` is an EXACT
    // match in Core — both sides see the same string).
    vm.lock()
        .expect("vm lock")
        .on_activity_label("alice".to_owned());
    let rows = activity(&app).get_rows();
    assert_eq!(rows.row_count(), 2, "only the labelled rows match");
    assert_eq!(rows.row_data(0).expect("row 0").title.as_str(), "alice");
    assert!(activity(&app).get_label_active(), "the search is active");

    // Clearing returns to the chip filter (All).
    vm.lock().expect("vm lock").on_activity_label(String::new());
    assert_eq!(activity(&app).get_rows().row_count(), 3);
    assert!(!activity(&app).get_label_active(), "the search clears");
}
