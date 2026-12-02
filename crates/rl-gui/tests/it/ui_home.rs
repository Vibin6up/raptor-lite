//! Home screen UI test (P5-B1-1 decision 5): Home with a fake snapshot; a
//! `BalanceChanged` event updates it; Send/Receive navigate.
//!
//! Node-less: the home screen never talks to a `Core` itself — everything
//! arrives through the pump's flushes (src/events.rs), so the tests feed
//! [`rl_gui::events::UiFlush`]es (including one built from a fake
//! `Snapshot`) straight into the app VM. No network, no wallet.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use crate::support::input::press_key;
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    Balances, FutureDirection, FutureLock, PeerSummary, Snapshot, SyncPhase, SyncProgress,
    TxStatus, TxSummary, WalletInfo,
};
use rl_core::spv::ScanState;
use rl_core::{BlockHash, Txid};
use rl_gui::events::{TipInfo, UiFlush, snapshot_to_flush};
use rl_gui::vm::home::UNSETTLED_NOTE;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model};

fn tx(id: u8, timestamp: i64, status: TxStatus, net: i64) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[id]),
        height: Some(100 + id as u32),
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

/// The fake snapshot (decision 5): steady state at a known tip, a mixed
/// balance, three peers.
fn fake_snapshot(balances: Balances) -> Snapshot {
    Snapshot {
        balances,
        sync: SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 1_458_817,
            target_height: 1_458_817,
            peers: 3,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        },
        tip_height: 1_458_817,
        tip_hash: BlockHash::of(&[1]),
        tip_chainlocked: true,
        peers: PeerSummary {
            connected: 3,
            limit: 8,
            distinct_subnets: 2,
        },
    }
}

/// The app on Home with the VM wired (the same shape as tests/ui_lock.rs,
/// without a `Core`).
fn app_on_home() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    // P6-X90: the testing backend is per-thread and one process installs one
    // platform (the toast geometry test builds two apps — one per Home state —
    // in a thread): init once, like ui_send_window's `init_platform`.
    thread_local! {
        static PLATFORM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if !PLATFORM.with(|p| p.replace(true)) {
        init_no_event_loop();
    }
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Home,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    (app, vm)
}

#[test]
fn home_fake_snapshot_then_balance_changed() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    // Empty state first (decision 3): no wallet / no rows → the line shows,
    // never an error.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_some(),
        "the empty state renders before any row"
    );
    assert_eq!(
        home().get_sync_text().as_str(),
        "Syncing 0 %",
        "the pill starts at 0 %"
    );

    // 1. The fake snapshot (through the pump's lag-recovery path).
    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
            confirmed_sats: 1_250_000_000,
            unconfirmed_sats: 50_000_000,
            future_locked_sats: 200_000_000,
            maturing_sats: 300_000_000,
        })));
    // Decision 1: Available/Pending/Locked = confirmed/unconfirmed/future_locked;
    // P6-X36: Maturing = maturing_sats, apart from Locked (futures). P6-X37:
    // all four at the default 2 decimal places.
    assert_eq!(home().get_available_text().as_str(), "12.50 RTM");
    assert_eq!(home().get_pending_text().as_str(), "0.50 RTM");
    assert_eq!(home().get_locked_text().as_str(), "2.00 RTM");
    assert_eq!(home().get_maturing_text().as_str(), "3.00 RTM");
    // Decision 2: "Synced · #h" only in SteadyState.
    assert_eq!(home().get_sync_text().as_str(), "Synced · #1,458,817");
    assert!(!home().get_syncing(), "the dot turns success when synced");
    // Decision 1: no fiat_price result → the fiat line stays hidden.
    assert!(!home().get_fiat_visible());
    assert_eq!(home().get_fiat_text().as_str(), "");

    // 2. A BalanceChanged flush updates the card (coalesced latest value).
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: 1_200_000_000,
            unconfirmed_sats: 30_000_000,
            future_locked_sats: 200_000_000,
            maturing_sats: 0,
        }),
        ..Default::default()
    });
    assert_eq!(home().get_available_text().as_str(), "12.00 RTM");
    assert_eq!(home().get_pending_text().as_str(), "0.30 RTM");
    // The flush didn't touch the locked balance — it stays where the
    // snapshot left it (latest value wins, per field).
    assert_eq!(home().get_locked_text().as_str(), "2.00 RTM");
    // P6-X36: the flush's 0 maturing reaches the Maturing line.
    assert_eq!(home().get_maturing_text().as_str(), "0.00 RTM");
}

#[test]
fn home_recent_rows_refresh_on_tx_changed() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    // Six txs arrive out of order across two flushes; five newest survive.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![
            tx(1, 100, TxStatus::Final, 10),
            tx(6, 600, TxStatus::Confirmed, -500_000_000),
        ],
        ..Default::default()
    });
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![
            tx(3, 300, TxStatus::Unconfirmed, 250_000_000),
            tx(5, 500, TxStatus::Instant, -100),
            tx(2, 200, TxStatus::Final, 1),
            tx(4, 400, TxStatus::Conflicted, -2),
        ],
        ..Default::default()
    });
    let rows = home().get_rows();
    assert_eq!(rows.row_count(), 5, "the six newest cap at five");
    // Newest first: t=600 leads with its badge + signed net. No tip yet in
    // this world, so the mined row cannot count — it reads "Unconfirmed".
    assert_eq!(
        rows.row_data(0).expect("row 0").trailing.as_str(),
        "-5.00 RTM"
    );
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Pending,
        "mined, no tip yet → still counting"
    );
    // t=200, +1 sat: the oldest of the five survives.
    assert_eq!(
        rows.row_data(4).expect("row 4").trailing.as_str(),
        "+< 0.01 RTM",
        "P6-X37: one sat at 2 places"
    );

    // A later TxChanged for an EXISTING tx upserts (no duplicate row).
    let updated = tx(6, 700, TxStatus::Final, -500_000_000);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![updated],
        ..Default::default()
    });
    let rows = home().get_rows();
    assert_eq!(rows.row_count(), 5, "the upsert replaces, it does not grow");
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_status,
        rl_gui::BadgeStatus::Confirmed,
        "the ledger's Final reads Confirmed"
    );

    // Tree level: the empty-state line is gone; the section title remains.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_none(),
        "rows replace the empty state"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Recent activity")
            .next()
            .is_some()
    );
}

#[test]
fn unlabelled_recent_rows_are_titled_by_direction() {
    // Fable 031 (B4): an unlabelled row is titled "Received" for a net gain
    // and "Sent" for a net loss (a zero-net row keeps "Raptoreum") — through
    // the full app wiring, so the Slint row shows what the VM computes.
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![
            tx(1, 100, TxStatus::Confirmed, 150_000_000),
            tx(2, 200, TxStatus::Confirmed, -50_000_000),
            tx(3, 300, TxStatus::Final, 0),
        ],
        ..Default::default()
    });
    let rows = home().get_rows();
    assert_eq!(rows.row_count(), 3);
    // Newest first: t=300 zero-net → "Raptoreum"; t=200 loss → "Sent";
    // t=100 gain → "Received".
    assert_eq!(rows.row_data(0).expect("row 0").title.as_str(), "Raptoreum");
    assert_eq!(rows.row_data(1).expect("row 1").title.as_str(), "Sent");
    assert_eq!(rows.row_data(2).expect("row 2").title.as_str(), "Received");
    drop(app);
}

#[test]
fn home_confirmed_rows_carry_the_confirmation_count() {
    // P6-BADGE-2: the Home rows use the same badge words as Activity — the
    // tip is the reference (snapshot_to_flush carries it); "Confirmed" once
    // six deep (or locked), "Unconfirmed n/6" until then.
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances::default())));
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![
            tx(6, 600, TxStatus::Confirmed, -500_000_000),
            TxSummary {
                // Three blocks under the tip (1_458_817): still counting.
                txid: Txid::of(&[3]),
                height: Some(1_458_815),
                timestamp: 300,
                status: TxStatus::Unconfirmed,
                net_sats: 250_000_000,
                label: None,
                instant_locked: false,
                consolidation: false,
                reward: None,
                kind: Default::default(),
                issue: None,
            },
        ],
        ..Default::default()
    });
    let rows = home().get_rows();
    assert_eq!(rows.row_count(), 2);
    // Confirmed (six-plus deep) → the bare word; the count never appears
    // after confirmation.
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_label.as_str(),
        "Confirmed",
        "the confirmed badge is the bare word"
    );
    // Unconfirmed, three deep → "Unconfirmed 3/6" (1_458_817 − 1_458_815 + 1).
    assert_eq!(
        rows.row_data(1).expect("row 1").badge_label.as_str(),
        "Unconfirmed 3/6",
        "the unconfirmed badge counts toward six"
    );
}

#[test]
fn home_send_receive_navigate() {
    let (app, vm) = app_on_home();

    // Send: the button's click pushes Screen::Send (forward navigation — the
    // screen's own action; Escape pops back to Home).
    ElementHandle::find_by_accessible_label(app.as_ref(), "Send")
        .next()
        .expect("the Send button")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Send.discriminant(),
        "Send navigates"
    );
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        Screen::Send,
        "the VM's router agrees"
    );
    // Back home (Escape pops the stack).
    vm.lock().expect("vm lock").escape();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());

    // Receive: the same path to Screen::Receive.
    ElementHandle::find_by_accessible_label(app.as_ref(), "Receive")
        .next()
        .expect("the Receive button")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Receive.discriminant(),
        "Receive navigates"
    );
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Receive);
}

/// Fable 020 item 4 (card test): the pill shows a REAL percent from
/// height / target — the 62 % case.
#[test]
fn sync_pill_shows_the_real_percent() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::Scanning,
            height: 624,
            target_height: 1_000,
            peers: 2,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        ..Default::default()
    });
    assert_eq!(
        home().get_sync_text().as_str(),
        "Syncing 25 %",
        "P6-X110: the sync bar's number; the scan starts at 25 % (the steps before it)"
    );
    assert!(home().get_syncing(), "the dot stays instant while scanning");
    assert_eq!(
        home().get_sync_detail().as_str(),
        "",
        "no detail line for the plain percent"
    );
}

/// Fable 020 item 4 (card test): during a backoff the pill counts down —
/// "Retrying in N s" with `last_error` in the detail line.
#[test]
fn sync_pill_backoff_counts_down_with_the_error() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::Scanning,
            height: 300,
            target_height: 1_000,
            peers: 1,
            eta_secs: None,
            last_error: Some("peers unreachable".into()),
            next_retry_secs: Some(42),
            uncovered_below: None,
        }),
        ..Default::default()
    });
    assert_eq!(home().get_sync_text().as_str(), "Retrying in 42 s");
    assert!(home().get_syncing(), "the dot stays instant while retrying");
    assert_eq!(
        home().get_sync_detail().as_str(),
        "No peers connected",
        "the error rides the detail line in user words (P6-X59)"
    );
}

/// Fable 020 item 4 (card test): while `uncovered_below` is set the pill
/// reports the incomplete range — even in a leftover `SteadyState`.
#[test]
fn sync_pill_incomplete_reports_the_uncovered_range() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 900,
            target_height: 900,
            peers: 1,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: Some(1_458_000),
        }),
        ..Default::default()
    });
    assert_eq!(
        home().get_sync_text().as_str(),
        "incomplete: history below 1458000 not scanned yet",
        "nothing reports synced while the range is uncovered"
    );
    assert!(home().get_syncing());
    assert_eq!(home().get_sync_detail().as_str(), "");
}

/// Fable 020 item 4 (card test): "Scan paused" while the ONE `paused_scan`
/// flag is set (P5-FX-020d merged it with the banner's flag) — a paused
/// scan exits to `SteadyState`, so without the flag the pill would read
/// "Synced" for a paused wallet.
#[test]
fn sync_pill_paused_beats_a_steady_state_phase() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    // The wallet reaches steady state…
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 500,
            target_height: 500,
            peers: 1,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        ..Default::default()
    });
    assert_eq!(home().get_sync_text().as_str(), "Synced · #500");

    // …then the scan pauses (in production the cancel that kept the wallet
    // raises the same flag through `converge_on_paused_wallet` — P5-FX-004b;
    // the test seam sets the VM flag directly). The paused scan exits to
    // `SteadyState` at its STOP height — below its target, so the flush is
    // not "settled" and the settle-clear leaves the flag up.
    vm.lock().expect("vm lock").home_mut().set_paused_scan(true);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 300,
            target_height: 500,
            peers: 1,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        ..Default::default()
    });
    assert_eq!(
        home().get_sync_text().as_str(),
        "Scan paused",
        "the pause beats the leftover steady-state phase"
    );
    assert!(!home().get_syncing(), "the dot goes idle while paused");
    assert_eq!(home().get_sync_detail().as_str(), "");

    // Unpausing returns the pill to the phase text.
    vm.lock()
        .expect("vm lock")
        .home_mut()
        .set_paused_scan(false);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 500,
            target_height: 500,
            peers: 1,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        ..Default::default()
    });
    assert_eq!(home().get_sync_text().as_str(), "Synced · #500");
}

/// P5-FX-020d (card test): the ONE `paused_scan` flag drives the banner and
/// the sync pill together. A cancel that keeps the wallet converges Home
/// with the "Scan paused — Resume" banner AND the pill reading "Scan paused"
/// (the paused scan exits to `SteadyState`, which alone would read "Synced");
/// the unsettled steady state must NOT auto-clear the flag; Resume clears
/// both at once; the resumed scan settling leaves both clear.
#[test]
fn one_paused_flag_drives_banner_and_pill_together() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingRestore,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    let home = || app.global::<rl_gui::Home>();

    // A sync flush with one phase at a known height / target.
    let flush_sync = |phase: SyncPhase, height: u32, target: u32| {
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase,
                height,
                target_height: target,
                peers: 1,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
    };

    // 1. A restore is in flight and its first scan is running — the
    // production drain applies the same two VM calls (`apply_restore(Ok)`
    // on a request that is still in flight keeps the screen up through the
    // scan, P5-FX-004b item 2).
    {
        let mut v = vm.lock().expect("vm lock");
        let o = v.onboarding_restore_mut();
        o.words_edited(
            "abandon abandon abandon abandon abandon abandon abandon abandon \
             abandon abandon abandon about",
        );
        let check_gen = o.begin_check().expect("a 12-word phrase checks");
        o.apply_check_words(check_gen, Ok(()));
        assert!(
            o.begin_restore("paused-test", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
                .is_some()
        );
        assert_eq!(
            o.apply_restore(Ok(WalletInfo {
                name: "paused-test".to_owned(),
                created_at: 0,
                words: None,
                xpub: None,
                warnings: vec![],
            })),
            vm::onboarding_restore::RestoreOutcome::ScanRunning,
            "the screen stays up through the first scan"
        );
    }
    // The scan reports 300 of a 500 target. P6-V41b (finding 069 item 1):
    // Home is hidden behind the restore screen, so the Home VM takes the
    // progress and its global waits for Home's entry (step 2).
    let pill0 = home().get_sync_text();
    flush_sync(SyncPhase::Scanning, 300, 500);
    {
        let v = vm.lock().expect("vm lock");
        let s = v.home().sync().expect("the Home VM holds the progress");
        assert_eq!((s.height, s.target_height), (300, 500));
    }
    assert_eq!(home().get_sync_text(), pill0, "hidden Home: no write");
    assert!(!home().get_scan_paused(), "no banner before the cancel");

    // 2. Cancel KEEPS the wallet (D5): converge Home with the banner. The
    // paused scan exits to `SteadyState` at its stop height — below its
    // target, so the settle-clear must NOT fire.
    vm.lock().expect("vm lock").cancel_restore();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the convergence routes Home"
    );
    {
        let v = vm.lock().expect("vm lock");
        assert!(v.home().paused_scan(), "the ONE flag is raised");
    }
    flush_sync(SyncPhase::SteadyState, 300, 500);
    assert!(home().get_scan_paused(), "the banner is up");
    assert_eq!(
        home().get_sync_text().as_str(),
        "Scan paused",
        "the pill says paused, not 'Synced · #300'"
    );
    assert!(!home().get_syncing(), "the dot goes idle while paused");
    {
        let v = vm.lock().expect("vm lock");
        assert!(
            v.home().paused_scan(),
            "the unsettled steady state must not auto-clear the flag"
        );
    }

    // 3. Resume (the banner's button fires exactly this — wire()): the flag
    // clears and the banner and the pill come back together; the scan
    // continues from its persisted batch.
    vm.lock().expect("vm lock").resume_scan();
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.home().paused_scan(), "the flag cleared");
    }
    assert!(!home().get_scan_paused(), "the banner is gone");
    flush_sync(SyncPhase::Scanning, 400, 500);
    assert_eq!(
        home().get_sync_text().as_str(),
        "Syncing 25 %",
        "the resumed scan's progress is back (P6-X110: the sync bar's number)"
    );

    // 4. The resumed scan settles: "Synced · #500", the flag stays clear
    // (the settle-clear is the belt-and-braces path).
    flush_sync(SyncPhase::SteadyState, 500, 500);
    assert_eq!(home().get_sync_text().as_str(), "Synced · #500");
    assert!(!home().get_scan_paused(), "no banner once settled");
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.home().paused_scan(), "the flag stays clear");
    }
}

/// P6-X69f (X69c review C2): a paused scan reports steady at the tip too, so
/// the banner also asks the scan-state slot: it stays while the first scan or
/// the re-check is owed, and goes once the scan is settled.
#[test]
fn the_paused_banner_stays_while_the_scan_is_owed() {
    let (_app, vm) = app_on_home();
    let steady = || {
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::SteadyState,
                height: 500,
                target_height: 500,
                peers: 1,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
        vm.lock().expect("vm lock").home().paused_scan()
    };
    vm.lock().expect("vm lock").home_mut().set_paused_scan(true);
    for owed in [ScanState::Initial, ScanState::Recheck] {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().set_scan_state(Some(owed));
        drop(v);
        assert!(steady(), "{owed:?}: the banner stays");
    }
    vm.lock()
        .expect("vm lock")
        .home_mut()
        .set_scan_state(Some(ScanState::Settled));
    assert!(!steady(), "settled: the banner goes");
}

// ── P6-UI2c: the balance card row, the See-all link, the Receive action ───

/// P6-UI2c: Pending and Locked (futures) lie INSIDE the Available balance
/// card as a second row — both values' boxes sit inside the card's rectangle
/// (before, they were a separate block under the card). P6-X36: Maturing too.
#[test]
fn home_pending_locked_live_inside_the_balance_card() {
    let (app, vm) = app_on_home();
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: 1_200_000_000,
            unconfirmed_sats: 30_000_000,
            future_locked_sats: 200_000_000,
            maturing_sats: 70_000_000,
        }),
        ..Default::default()
    });

    // By ELEMENT ID (find_by_accessible_label is an exact match — the card's
    // label is "Available <amount>", not "Available").
    let card = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::available")
        .next()
        .expect("the balance card");
    let cp = card.absolute_position();
    let cs = card.size();

    // P6-G33: the names now carry the value, so build the expected names from
    // the same getters the screen binds them to.
    let home_labels = [
        format!(
            "Pending balance {}",
            app.global::<rl_gui::Home>().get_pending_text()
        ),
        format!(
            "Locked futures balance {}",
            app.global::<rl_gui::Home>().get_locked_text()
        ),
        format!(
            "Maturing balance {}",
            app.global::<rl_gui::Home>().get_maturing_text()
        ),
    ];
    for label in &home_labels {
        let el = ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("{label:?} renders"));
        let p = el.absolute_position();
        let s = el.size();
        assert!(
            p.x >= cp.x
                && p.y >= cp.y
                && p.x + s.width <= cp.x + cs.width
                && p.y + s.height <= cp.y + cs.height,
            "{label:?} box ({:.1},{:.1} {:.1}x{:.1}) must lie inside the card ({:.1},{:.1} {:.1}x{:.1})",
            p.x,
            p.y,
            s.width,
            s.height,
            cp.x,
            cp.y,
            cs.width,
            cs.height
        );
        // The value sits on the card's SECOND row — below the Available
        // number, not beside it (same y band as the other small balance).
        assert!(
            p.y > cp.y + 24.0,
            "{label:?} at y {:.1} — the card's top row is the Available block",
            p.y
        );
    }
}

/// P6-X36 (the owner, 11-26, his mock-up): the card's second row reads, left to
/// right, Locked (futures) left-aligned, Maturing centred on the card,
/// Pending right-aligned — and all three always show, "0.00 RTM" when empty
/// (P6-X37's default 2 places), so the card never jumps. At 1024x700 and at the 480x360 minimum (short
/// amounts fit one row there too): Locked's left edge = the card's content
/// edge, Maturing's centre = the card's centre, Pending's right edge = the
/// big amount's right edge (±1 px), one shared row band, all inside the card.
#[test]
fn home_locked_maturing_pending_one_row_always_shown() {
    let (app, vm) = app_on_home();
    let settle = || {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    };
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        // Empty: every line still shows its "0.00 RTM".
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            balances: Some(Balances {
                confirmed_sats: 1_250_000_000,
                ..Balances::default()
            }),
            ..Default::default()
        });
        settle();
        let [locked, maturing, pending] = small_balances(app.as_ref())
            .unwrap_or_else(|| panic!("{w}x{h}: all three lines show at zero"));
        let card = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::available")
            .next()
            .expect("the balance card");
        let amount = ElementHandle::find_by_element_id(app.as_ref(), "AvailableCard::amount-t")
            .next()
            .expect("the amount text");
        let (cp, cs) = (card.absolute_position(), card.size());
        let left = |e: &ElementHandle| e.absolute_position().x;
        let right = |e: &ElementHandle| e.absolute_position().x + e.size().width;
        let centre = |e: &ElementHandle| e.absolute_position().x + e.size().width / 2.0;
        // The card's content edge: its 24 px padding (Theme.s5).
        assert!(
            (left(&locked) - (cp.x + 24.0)).abs() <= 1.0,
            "{w}x{h}: Locked starts at the content edge: {:.1} vs {:.1}",
            left(&locked),
            cp.x + 24.0
        );
        assert!(
            (centre(&maturing) - (cp.x + cs.width / 2.0)).abs() <= 1.0,
            "{w}x{h}: Maturing is centred: {:.1} vs {:.1}",
            centre(&maturing),
            cp.x + cs.width / 2.0
        );
        assert!(
            (right(&pending) - right(&amount)).abs() <= 1.0,
            "{w}x{h}: Pending's right edge {:.1} = the amount's {:.1}",
            right(&pending),
            right(&amount)
        );
        let y = locked.absolute_position().y;
        for (name, e) in [("Maturing", &maturing), ("Pending", &pending)] {
            assert!(
                (e.absolute_position().y - y).abs() <= 1.0,
                "{w}x{h}: {name} shares Locked's row"
            );
        }
        for e in [&locked, &maturing, &pending] {
            let (p, s) = (e.absolute_position(), e.size());
            assert!(
                p.x >= cp.x
                    && p.y >= cp.y
                    && p.x + s.width <= cp.x + cs.width
                    && p.y + s.height <= cp.y + cs.height,
                "{w}x{h}: {:?} lies inside the card",
                e.accessible_label()
            );
        }
        // Left to right, no overlap.
        assert!(right(&locked) < left(&maturing) && right(&maturing) < left(&pending));
    }
}

/// P6-X36: where the three do not fit with Maturing centred (long amounts at
/// the 480x360 minimum), they stack in the same order — Locked, Maturing,
/// Pending, top to bottom — each fully inside the card, none cut off or
/// overlapping; the window widens again and they go back to one row.
/// P6-X37: at 8 decimal places (the widest browsed amounts; the default 2
/// would shorten them until they fit one row).
#[test]
fn home_small_balances_stack_in_order_when_they_do_not_fit() {
    let (app, vm) = app_on_home();
    // After the app VM starts (it resets the pick); put back on drop.
    let _places = EightPlaces::set();
    let settle = || {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    };
    let long = 1_003_212_345_678_u64; // "10,032.12345678 RTM"
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: 1_250_000_000,
            unconfirmed_sats: long + 1,
            future_locked_sats: long + 2,
            maturing_sats: long,
        }),
        ..Default::default()
    });
    assert_eq!(
        app.global::<rl_gui::Home>().get_maturing_text().as_str(),
        "10,032.12345678 RTM"
    );
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    settle();
    let [locked, maturing, pending] =
        small_balances(app.as_ref()).expect("all three lines at 480x360");
    let card = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::available")
        .next()
        .expect("the balance card");
    let (cp, cs) = (card.absolute_position(), card.size());
    let top = |e: &ElementHandle| e.absolute_position().y;
    let bottom = |e: &ElementHandle| e.absolute_position().y + e.size().height;
    assert!(
        bottom(&locked) <= top(&maturing) && bottom(&maturing) <= top(&pending),
        "stacked in order: Locked {:.1}-{:.1}, Maturing {:.1}-{:.1}, Pending {:.1}-{:.1}",
        top(&locked),
        bottom(&locked),
        top(&maturing),
        bottom(&maturing),
        top(&pending),
        bottom(&pending)
    );
    for e in [&locked, &maturing, &pending] {
        let (p, s) = (e.absolute_position(), e.size());
        assert!(
            p.x >= cp.x
                && p.y >= cp.y
                && p.x + s.width <= cp.x + cs.width
                && p.y + s.height <= cp.y + cs.height,
            "480x360: {:?} lies inside the card ({:.1},{:.1} {:.1}x{:.1})",
            e.accessible_label(),
            p.x,
            p.y,
            s.width,
            s.height
        );
    }

    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    settle();
    let [locked, maturing, pending] = small_balances(app.as_ref()).expect("all three at 1024");
    assert!(
        (top(&locked) - top(&maturing)).abs() <= 1.0
            && (top(&maturing) - top(&pending)).abs() <= 1.0,
        "1024x700: one row again"
    );
}

/// P6-X36: a wallet with one maturing reward and one future shows each on its
/// own line with its amount (Maturing no longer hides inside Locked
/// (futures)); the reward reaching 101 confirmations moves it to Available
/// and Maturing reads "0.00 RTM" again (P6-X37's default 2 places).
#[test]
fn home_maturing_reward_and_future_each_on_their_own_line() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();
    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
            confirmed_sats: 500_000_000,
            unconfirmed_sats: 0,
            future_locked_sats: 200_000_000,
            maturing_sats: 1_003_200_000_000,
        })));
    assert_eq!(home().get_available_text().as_str(), "5.00 RTM");
    assert_eq!(home().get_locked_text().as_str(), "2.00 RTM");
    assert_eq!(home().get_maturing_text().as_str(), "10,032.00 RTM");
    for label in [
        "Locked futures balance 2.00 RTM",
        "Maturing balance 10,032.00 RTM",
        "Pending balance 0.00 RTM",
    ] {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .is_some(),
            "{label:?} renders"
        );
    }

    // 101 confirmations: the reward is spendable — Available, not Maturing.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        balances: Some(Balances {
            confirmed_sats: 1_003_700_000_000,
            unconfirmed_sats: 0,
            future_locked_sats: 200_000_000,
            maturing_sats: 0,
        }),
        ..Default::default()
    });
    assert_eq!(home().get_available_text().as_str(), "10,037.00 RTM");
    assert_eq!(home().get_maturing_text().as_str(), "0.00 RTM");
    assert_eq!(home().get_locked_text().as_str(), "2.00 RTM");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Maturing balance 0.00 RTM")
            .next()
            .is_some(),
        "the Maturing line stays, at 0.00 RTM"
    );
}

// ── P6-X71: the balance tips (hover or keyboard focus, no "i" icon) ─────────

/// The owner, 11-27: one short sentence for each balance, shown when the pointer
/// is on its title or amount (or Tab reaches it). These node-less tests show
/// no ≈ line, so Available's sentence is its first half (ui_home_price shows
/// the whole one beside a figure).
const TIP_AVAILABLE_NO_FIAT: &str = "Coins you can spend now.";
const TIP_LOCKED: &str = "Coins in futures that unlock after a set number of blocks or a set time.";
const TIP_MATURING: &str =
    "Mining or smartnode rewards. They can be spent after 101 confirmations.";
const TIP_PENDING: &str = "Incoming coins in transactions that are not in a block yet.";

/// A balance of every kind, so each amount reads non-zero.
fn tip_balances(vm: &Rc<Mutex<AppVm>>) {
    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
            confirmed_sats: 1_250_000_000,
            unconfirmed_sats: 50_000_000,
            future_locked_sats: 200_000_000,
            maturing_sats: 70_000_000,
        })));
}

/// The four explained items, Available first, as (name, tip). The name
/// carries the amount (P6-G33), built from the getters the screen binds.
fn tip_items(app: &rl_gui::App) -> [(String, &'static str); 4] {
    let h = app.global::<rl_gui::Home>();
    assert_eq!(h.get_fiat_text().as_str(), "", "node-less: no ≈ line");
    [
        (
            format!("Available {}", h.get_available_text()),
            TIP_AVAILABLE_NO_FIAT,
        ),
        (
            format!("Locked futures balance {}", h.get_locked_text()),
            TIP_LOCKED,
        ),
        (
            format!("Maturing balance {}", h.get_maturing_text()),
            TIP_MATURING,
        ),
        (
            format!("Pending balance {}", h.get_pending_text()),
            TIP_PENDING,
        ),
    ]
}

/// The item's hover zone: the element named `name` that carries its tip as
/// the accessible description (a screen reader hears the same sentence).
fn tip_zone(app: &rl_gui::App, name: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, name)
        .find(|e| e.accessible_description().is_some_and(|d| !d.is_empty()))
        .unwrap_or_else(|| panic!("{name:?}: no element carries a tip"))
}

/// Home's tip box while it is on screen (the search skips hidden items).
fn home_tip(app: &rl_gui::App) -> Option<ElementHandle> {
    ElementHandle::find_by_element_id(app, "HomeScreen::balance-tip").next()
}

/// The text `id` element whose box lies inside `zone` (the item's title or
/// amount — each figure draws its own).
fn text_in(app: &rl_gui::App, id: &str, zone: &ElementHandle) -> ElementHandle {
    let (zp, zs) = (zone.absolute_position(), zone.size());
    ElementHandle::find_by_element_id(app, id)
        .find(|e| {
            let (p, s) = (e.absolute_position(), e.size());
            p.x >= zp.x - 0.5
                && p.y >= zp.y - 0.5
                && p.x + s.width <= zp.x + zs.width + 0.5
                && p.y + s.height <= zp.y + zs.height + 0.5
        })
        .unwrap_or_else(|| panic!("no {id} inside {:?}", zone.accessible_label()))
}

fn point_at(app: &rl_gui::App, e: &ElementHandle) {
    let (p, s) = (e.absolute_position(), e.size());
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0),
    });
}

fn set_window(app: &rl_gui::App, w: f32, h: f32) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    for _ in 0..6 {
        mock_elapsed_time(Duration::from_millis(10));
    }
}

/// P6-X71: the pointer on each balance's title, then on its amount, shows that
/// balance's sentence after the kit's 300 ms, in a box that stays inside the
/// window and clear of the item, at the design size and at the 480x360
/// minimum; the pointer leaving takes it away at once. Red on base: the
/// amounts carried no tip and Home drew no tip box.
#[test]
fn home_balance_tips_show_on_hover() {
    let (app, vm) = app_on_home();
    tip_balances(&vm);
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        set_window(&app, w, h);
        for (name, tip) in tip_items(&app) {
            let zone = tip_zone(&app, &name);
            assert_eq!(
                zone.accessible_description().as_deref(),
                Some(tip),
                "{w}x{h}: {name:?} is described by its sentence"
            );
            let (title_id, amount_id) = if name.starts_with("Available") {
                ("AvailableCard::title-t", "AvailableCard::amount-t")
            } else {
                ("BalanceFigure::label-t", "BalanceFigure::amount-t")
            };
            for (what, id) in [("title", title_id), ("amount", amount_id)] {
                let at = format!("{w}x{h}: {name:?} {what}");
                let spot = text_in(&app, id, &zone);
                app.window().dispatch_event(WindowEvent::PointerExited);
                mock_elapsed_time(Duration::from_millis(10));
                assert!(home_tip(&app).is_none(), "{at}: no tip at rest");
                point_at(&app, &spot);
                mock_elapsed_time(Duration::from_millis(10));
                assert!(home_tip(&app).is_none(), "{at}: the kit's 300 ms first");
                mock_elapsed_time(Duration::from_millis(300));
                let t = home_tip(&app).unwrap_or_else(|| panic!("{at}: the tip shows"));
                assert_eq!(t.accessible_label().as_deref(), Some(tip), "{at}");
                let (tp, ts) = (t.absolute_position(), t.size());
                assert!(
                    tp.x >= 0.0 && tp.y >= 0.0 && tp.x + ts.width <= w && tp.y + ts.height <= h,
                    "{at}: the tip ({tp:?} {ts:?}) stays inside the window"
                );
                let (zp, zs) = (zone.absolute_position(), zone.size());
                assert!(
                    tp.y >= zp.y + zs.height || tp.y + ts.height <= zp.y,
                    "{at}: the tip ({tp:?} {ts:?}) leaves the item ({zp:?} {zs:?}) readable"
                );
                // P6-X109: beside the item — its left edge (Available's whole-row
                // zone: the part the pointer is on), moved left only to keep 8 px
                // to the window's edge; 8 px below it or above it.
                // P6-X170 (the owner, 12-02): Maturing's box centres under its
                // figure (the middle column), Pending's ends at its right edge.
                let item_x = if id == "AvailableCard::amount-t" {
                    spot.absolute_position().x
                } else if name.starts_with("Maturing") {
                    zp.x + (zs.width - ts.width) / 2.0
                } else if name.starts_with("Pending") {
                    zp.x + zs.width - ts.width
                } else {
                    zp.x
                };
                let want_x = item_x.min(w - 8.0 - ts.width).max(8.0);
                assert!(
                    (tp.x - want_x).abs() < 1.0,
                    "{at}: the tip opens at x {} (want {want_x})",
                    tp.x
                );
                assert!(
                    (tp.y - (zp.y + zs.height + 8.0)).abs() < 1.0
                        || (tp.y + ts.height + 8.0 - zp.y).abs() < 1.0,
                    "{at}: 8 px from the item ({tp:?} {ts:?}, item {zp:?} {zs:?})"
                );
                let label = ElementHandle::find_by_element_id(app.as_ref(), "KitHoverTip::label")
                    .next()
                    .unwrap_or_else(|| panic!("{at}: the tip's text"));
                let (lp, ls) = (label.absolute_position(), label.size());
                assert!(
                    lp.x >= tp.x
                        && lp.y >= tp.y
                        && lp.x + ls.width <= tp.x + ts.width + 0.5
                        && lp.y + ls.height <= tp.y + ts.height + 0.5,
                    "{at}: the text ({lp:?} {ls:?}) wraps inside the box ({tp:?} {ts:?})"
                );
            }
            app.window().dispatch_event(WindowEvent::PointerExited);
            mock_elapsed_time(Duration::from_millis(10));
            assert!(home_tip(&app).is_none(), "{w}x{h}: {name:?}: gone at once");
        }
    }
}

/// P6-X71: Tab walks the four balances (Available, Locked, Maturing, Pending)
/// and each shows its sentence while it holds the keyboard focus, with the
/// kit focus ring; the next Tab (Send) takes the tip away. A pointer press on
/// a balance focuses nothing (no ring, no tip once the pointer leaves). Red on
/// base: the amounts were no tab stops (only Maturing's "i" was).
#[test]
fn home_balance_tips_follow_the_keyboard() {
    let (app, vm) = app_on_home();
    tip_balances(&vm);
    set_window(&app, 1024.0, 700.0);
    let tip_text = || home_tip(&app).and_then(|t| t.accessible_label().map(|s| s.to_string()));
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..40 {
        press_key(app.as_ref(), Key::Tab);
        mock_elapsed_time(Duration::from_millis(310));
        match tip_text() {
            Some(t) if seen.last() != Some(&t) => {
                assert_eq!(
                    crate::ui_focus::rings(app.as_ref()).len(),
                    1,
                    "{t:?}: the focused balance shows the ring"
                );
                seen.push(t);
            }
            Some(_) => {}
            None if !seen.is_empty() => break,
            None => {}
        }
    }
    let want: Vec<String> = tip_items(&app).iter().map(|(_, t)| t.to_string()).collect();
    assert_eq!(
        seen, want,
        "Tab reaches each balance, in order, with its tip"
    );
    assert!(
        home_tip(&app).is_none(),
        "the Tab after Pending takes it away"
    );

    // A pointer press is not keyboard use: no focus, so no tip once it leaves.
    let pending = tip_zone(&app, &tip_items(&app)[3].0);
    pending.mock_single_click(PointerEventButton::Left);
    app.window().dispatch_event(WindowEvent::PointerExited);
    mock_elapsed_time(Duration::from_millis(310));
    assert!(home_tip(&app).is_none(), "a click leaves no tip behind");
}

/// P6-X71: no "i" icon on Home's balance card (the tips replace it, and the
/// note it opened is gone), and Maturing's title centres over its amount like
/// the others. Red on base: the "i" sat after the title and pushed it left.
#[test]
fn home_has_no_info_icon_and_maturing_centres() {
    let (app, vm) = app_on_home();
    tip_balances(&vm);
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        set_window(&app, w, h);
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), "What Maturing means")
                .next()
                .is_none(),
            "{w}x{h}: no Maturing info button"
        );
        let card = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::available")
            .next()
            .expect("the balance card");
        let (cp, cs) = (card.absolute_position(), card.size());
        let icons_in_card = ElementHandle::find_by_element_type_name(app.as_ref(), "KitIconButton")
            .filter(|e| {
                let (p, s) = (e.absolute_position(), e.size());
                p.x + s.width > cp.x
                    && p.x < cp.x + cs.width
                    && p.y + s.height > cp.y
                    && p.y < cp.y + cs.height
            })
            .count();
        assert_eq!(icons_in_card, 0, "{w}x{h}: no icon button on the card");
    }
    // One row at the design size: the title's centre is the figure's centre,
    // which is the card's.
    set_window(&app, 1024.0, 700.0);
    let zone = tip_zone(&app, &tip_items(&app)[2].0);
    let title = text_in(&app, "BalanceFigure::label-t", &zone);
    let amount = text_in(&app, "BalanceFigure::amount-t", &zone);
    let mid = |e: &ElementHandle| e.absolute_position().x + e.size().width / 2.0;
    let card = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::available")
        .next()
        .expect("the balance card");
    assert!(
        (mid(&title) - mid(&zone)).abs() <= 1.0 && (mid(&zone) - mid(&card)).abs() <= 1.0,
        "Maturing's title centres: title {:.1}, figure {:.1}, card {:.1}",
        mid(&title),
        mid(&zone),
        mid(&card)
    );
    assert!(
        (amount.absolute_position().y - title.absolute_position().y) > 0.0,
        "the amount sits under the title"
    );
}

/// P6-X37: browsed amounts at 8 decimal places for one test (the pick is
/// process-wide and the binary runs serially; ui_activity's pattern). Set it
/// after the app VM starts (`AppVm` resets it); the default 2 comes back on
/// drop, pass or fail.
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

/// The three small-balance amount elements, Locked, Maturing, Pending — found
/// by the names the screen gives them (the name carries the amount).
fn small_balances(app: &rl_gui::App) -> Option<[ElementHandle; 3]> {
    let home = app.global::<rl_gui::Home>();
    let find = |label: String| ElementHandle::find_by_accessible_label(app, &label).next();
    Some([
        find(format!("Locked futures balance {}", home.get_locked_text()))?,
        find(format!("Maturing balance {}", home.get_maturing_text()))?,
        find(format!("Pending balance {}", home.get_pending_text()))?,
    ])
}

/// P6-UI2c: "See all" is a text link beside the "Recent activity" heading,
/// and it is HIDDEN while there are no rows (the empty state has nothing to
/// see all of) — one row arrives and it renders as a pressable button again.
#[test]
fn home_see_all_link_follows_the_rows() {
    let (app, vm) = app_on_home();

    let see_all = || {
        ElementHandle::find_by_accessible_label(app.as_ref(), "See all")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
    };

    // Zero rows: the empty state line shows and the link is hidden.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "No activity yet")
            .next()
            .is_some(),
        "the empty state renders"
    );
    assert!(see_all().is_none(), "zero rows: the link is hidden");

    // One row arrives: the link renders (still on the heading's row).
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![tx(1, 100, TxStatus::Final, 10)],
        ..Default::default()
    });
    let link = see_all().expect("one row: the link renders");
    assert!(
        link.accessible_enabled().unwrap_or(false),
        "the link is pressable (a look, never disabled)"
    );
    // The heading itself still renders beside it.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Recent activity")
            .next()
            .is_some(),
        "the Recent activity heading renders"
    );
}

/// P6-UI2c: Send stays PRIMARY and Receive becomes the SECONDARY action.
/// Headless, the fill contrast itself is the component contract pinned in
/// tests/it/ui_components.rs (primary = accent fill, secondary = surface +
/// outline) and carried by the home scene's shots; here both actions must
/// still render as enabled buttons with their labels — the navigation
/// itself is covered by `home_send_receive_navigate` (the callbacks are
/// unchanged).
#[test]
fn home_send_is_primary_receive_is_secondary() {
    let (app, _vm) = app_on_home();

    for label in ["Send", "Receive"] {
        let btn = ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("no Button labelled {label:?} renders"));
        assert!(
            btn.accessible_enabled().unwrap_or(false),
            "the {label:?} action is enabled"
        );
    }
}

/// P6-M15 (the owner, 11-21, FINDINGS.md M15): at the tip the wallet checks
/// each new block — a header round, then a scan round. Once it has settled,
/// the pill stays green on "Synced · #h" through those rounds (the height
/// following the blocks) instead of flipping to a purple "Syncing 100 %";
/// a real gap still reads "Syncing".
#[test]
fn sync_pill_stays_synced_through_a_routine_round_at_the_tip() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();
    let round = |phase, height, target| UiFlush {
        sync: Some(SyncProgress {
            phase,
            height,
            target_height: target,
            peers: 3,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        ..Default::default()
    };

    // Settled at the tip (the fake snapshot is SteadyState at 1,458,817).
    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances::default())));
    assert_eq!(home().get_sync_text().as_str(), "Synced · #1,458,817");
    assert!(!home().get_syncing());

    // A new block lands: the header round…
    vm.lock()
        .expect("vm lock")
        .handle_flush(&round(SyncPhase::Headers, 1_458_817, 1_458_818));
    assert_eq!(home().get_sync_text().as_str(), "Synced · #1,458,817");
    assert!(
        !home().get_syncing(),
        "the dot stays the success colour during the header round"
    );
    // …then the scan round reaches it.
    vm.lock()
        .expect("vm lock")
        .handle_flush(&round(SyncPhase::Scanning, 1_458_818, 1_458_818));
    assert_eq!(home().get_sync_text().as_str(), "Synced · #1,458,818");
    assert!(
        !home().get_syncing(),
        "the dot stays the success colour during the scan round"
    );
    assert_eq!(home().get_sync_detail().as_str(), "");

    // Back from sleep, well behind: Syncing with the real percentage (P6-X110:
    // the sync bar's: a new round, half of its scan done).
    vm.lock()
        .expect("vm lock")
        .handle_flush(&round(SyncPhase::Scanning, 1_458_618, 1_458_818));
    assert_eq!(home().get_sync_text().as_str(), "Syncing 25 %");
    vm.lock()
        .expect("vm lock")
        .handle_flush(&round(SyncPhase::Scanning, 1_458_718, 1_458_818));
    assert_eq!(home().get_sync_text().as_str(), "Syncing 60 %");
    assert!(
        home().get_syncing(),
        "behind: the dot is the syncing colour"
    );
}

/// P6-V15 (finding 024): the peers pill. On by default (P6-W27) ⇒ the pill;
/// off ⇒ no pill; on ⇒ it sits UNDER the sync pill and right-aligned with it, at 1024x700
/// and at the 480x360 minimum, and follows the peer flushes ("Connecting…"
/// before the first report, then the count with its accessible sentence).
#[test]
fn home_peers_pill_on_by_default_then_under_the_sync_pill() {
    let (app, vm) = app_on_home();
    let settle = || {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    };
    let pill_by =
        |app: &rl_gui::App, label: &str| ElementHandle::find_by_accessible_label(app, label).next();
    settle();
    assert!(
        pill_by(app.as_ref(), "Connecting to peers").is_some(),
        "on by default (P6-W27) ⇒ the peers pill, Connecting…"
    );

    let dir = std::env::temp_dir().join(format!("rl-gui-home-peers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut off = rl_gui::config::GuiConfig::defaults(dir.clone());
    assert!(off.show_peers_on_home, "gui.toml's default is on (P6-W27)");
    off.show_peers_on_home = false;
    vm.lock().expect("vm lock").apply_gui_config(off);
    settle();
    assert!(
        pill_by(app.as_ref(), "Connecting to peers").is_none(),
        "setting off ⇒ no peers pill"
    );
    let mut cfg = rl_gui::config::GuiConfig::defaults(dir.clone());
    cfg.show_peers_on_home = true;
    vm.lock().expect("vm lock").apply_gui_config(cfg);
    settle();
    assert!(
        pill_by(app.as_ref(), "Connecting to peers").is_some(),
        "on, no report yet ⇒ Connecting…"
    );
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        peers: Some(PeerSummary {
            connected: 8,
            limit: 8,
            distinct_subnets: 5,
        }),
        ..Default::default()
    });
    assert_eq!(
        app.global::<rl_gui::Home>().get_peers_text().as_str(),
        "8/8 Peers - 5 Subnets"
    );
    assert_eq!(
        app.global::<rl_gui::Home>().get_peers_tone(),
        rl_gui::StatusTone::Good
    );
    let label = "8 of 8 peers connected, 5 subnets";
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        settle();
        let peers = pill_by(app.as_ref(), label).expect("the peers pill");
        let sync = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::pill")
            .next()
            .expect("the sync pill");
        let title = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::title-t")
            .next()
            .expect("the title");
        let right = |e: &ElementHandle| e.absolute_position().x + e.size().width;
        assert!(
            (right(&peers) - right(&sync)).abs() <= 1.0,
            "{w}x{h}: right-aligned with the sync pill ({:.1} vs {:.1})",
            right(&peers),
            right(&sync)
        );
        assert!(
            peers.absolute_position().y >= sync.absolute_position().y + sync.size().height,
            "{w}x{h}: under the sync pill"
        );
        assert!(
            right(&title) < peers.absolute_position().x,
            "{w}x{h}: the pill does not overlap the title"
        );
        assert!(
            right(&peers) <= w,
            "{w}x{h}: the pill fits the window ({:.1})",
            right(&peers)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X59 (rc.1 polish item 1, `home-error-*`): an offline wallet's backoff
/// shows user words, never Core's raw error — rc.1 showed "headers: spv phase
/// `headers` failed: no peer completed a handshake", backticks and all. A
/// no-peer error reads "No peers connected" (the peers pill's own sentence).
/// At the 480x360 minimum the sync pill stays beside the title and inside
/// the window — eliding its words when they are wider than the room — and
/// the "No peers" pill keeps its full width inside the window (rc.1: the
/// pill ran off the right edge and pushed the chip out to its dot). Red
/// before: the detail was the raw text and the pills ended past x = 480.
#[test]
fn home_offline_backoff_says_no_peers_and_fits_the_minimum_window() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();
    let settle = || {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    };
    let (w, h) = (480.0_f32, 360.0_f32);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    let progress = |last_error: Option<&str>, uncovered_below: Option<u64>| SyncProgress {
        phase: SyncPhase::Headers,
        height: 0,
        target_height: 0,
        peers: 0,
        eta_secs: None,
        last_error: last_error.map(str::to_owned),
        next_retry_secs: last_error.map(|_| 8),
        uncovered_below,
    };
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(progress(
            Some("headers: spv phase `headers` failed: no peer completed a handshake"),
            None,
        )),
        peers: Some(PeerSummary {
            connected: 0,
            limit: 8,
            distinct_subnets: 0,
        }),
        ..Default::default()
    });
    settle();
    assert_eq!(home().get_sync_text().as_str(), "Retrying in 8 s");
    assert_eq!(
        home().get_sync_detail().as_str(),
        "No peers connected",
        "user words on the detail line, not the raw error"
    );

    let rect = |e: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, s.width, s.height)
    };
    let check = |what: &str| {
        let sync = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::pill")
            .next()
            .expect("the sync pill");
        let title = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::title-t")
            .next()
            .expect("the title");
        let label = sync.accessible_label().unwrap_or_default();
        assert!(
            !label.contains('`') && !label.contains("spv phase"),
            "{what}: no raw error in the pill ({label:?})"
        );
        let (sx, _, sw, _) = rect(&sync);
        let (tx, _, tw, _) = rect(&title);
        assert!(
            sx + sw <= w + 0.5,
            "{what}: the sync pill ends inside the window ({:.1})",
            sx + sw
        );
        assert!(tx + tw < sx, "{what}: the sync pill stays beside the title");
        // The detail line is hidden (not queryable) while the VM sets none.
        let mut ids = vec!["KitStatusPill::text-t"];
        if !home().get_sync_detail().is_empty() {
            ids.push("KitStatusPill::detail-t");
        }
        for id in ids {
            let t = sync
                .query_descendants()
                .match_id(id)
                .find_first()
                .unwrap_or_else(|| panic!("{what}: the sync pill's {id}"));
            let (x, _, tw, _) = rect(&t);
            assert!(
                x + tw <= sx + sw + 0.5,
                "{what}: the pill's {id} stays inside the pill ({:.1} vs {:.1})",
                x + tw,
                sx + sw
            );
        }
    };
    check("offline backoff");

    // The "No peers" pill: inside the window at its full width — its words
    // whole inside it, never shrunk to the dot.
    let peers = ElementHandle::find_by_accessible_label(app.as_ref(), "No peers connected")
        .next()
        .expect("the No peers pill is on screen");
    let (px, _, pw, _) = rect(&peers);
    assert!(
        px + pw <= w + 0.5,
        "the No peers pill ends inside the window ({:.1})",
        px + pw
    );
    let words = peers
        .query_descendants()
        .match_id("KitStatusPill::text-t")
        .find_first()
        .expect("the No peers pill's words");
    let (wx, _, ww, _) = rect(&words);
    assert!(
        ww > 0.0 && wx + ww <= px + pw + 0.5,
        "the pill's words fit inside it ({wx:.1}+{ww:.1} vs {px:.1}+{pw:.1})"
    );

    // The longest phase text the pill shows (the incomplete range) fits too.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(progress(None, Some(1_458_817))),
        ..Default::default()
    });
    settle();
    assert_eq!(
        home().get_sync_text().as_str(),
        "incomplete: history below 1458817 not scanned yet"
    );
    check("incomplete range");
}

/// P6-V15 (finding 024): every dot tone the pill can show is ≥ 3:1 against
/// the pill background, in every scheme, light and dark (the dot is a
/// non-text graphic, WCAG 1.4.11). The tones map to these Theme tokens in
/// ui/components/status-pill.slint.
#[test]
fn peers_pill_dot_tones_contrast() {
    // Scheme and theme reach the window the product way: clicking the
    // Settings chips (finding 010 click-rules; no global write, no invoke).
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Settings,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    let dir = std::env::temp_dir().join(format!("rl-gui-pill-tones-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    vm.lock()
        .expect("vm lock")
        .apply_gui_config(rl_gui::config::GuiConfig::defaults(dir.clone()));
    // The chip rows sit down the Settings form: a pointer scroll (the
    // user's gesture) brings a clipped chip into view first.
    let click = |label: &str| {
        let find = || {
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        };
        let mut chip = find();
        for _ in 0..12 {
            if chip.is_some() {
                break;
            }
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                    position: slint::LogicalPosition::new(600.0, 400.0),
                    delta_x: 0.0,
                    delta_y: -120.0,
                });
            slint::platform::update_timers_and_animations();
            chip = find();
        }
        chip.unwrap_or_else(|| panic!("no {label} chip"))
            .mock_single_click(PointerEventButton::Left);
        for _ in 0..4 {
            slint::platform::update_timers_and_animations();
        }
    };
    let theme = app.global::<rl_gui::Theme>();
    let lum = |c: slint::Color| {
        let lin = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.red()) + 0.7152 * lin(c.green()) + 0.0722 * lin(c.blue())
    };
    let ratio = |a: slint::Color, b: slint::Color| {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    };
    for (scheme, scheme_label) in [(0, "Raptoreum Classic"), (1, "Blue"), (2, "Ink")] {
        click(scheme_label);
        for dark in [false, true] {
            click(if dark { "Dark" } else { "Light" });
            assert_eq!(theme.get_dark(), dark, "the chip reached the theme");
            assert_eq!(theme.get_scheme(), scheme);
            let bg = theme.get_surface();
            for (name, dot) in [
                ("good", theme.get_success()),
                ("warn", theme.get_warning()),
                ("bad", theme.get_danger()),
                ("off", theme.get_muted()),
            ] {
                let r = ratio(dot, bg);
                assert!(
                    r >= 3.0,
                    "scheme {scheme} dark={dark}: {name} dot {r:.2}:1 < 3:1"
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-X76b: the recent row's future badge ─────────────────────────────────

/// The recent row of a future tx carries the lock badge and time left (the
/// same `futures::badge` as Activity and the detail); a non-future row
/// carries none.
#[test]
fn home_recent_row_shows_the_futures_badge() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    // Tip 1_458_817 with two rows; tx 1 (t=600) leads — it is the future,
    // confirmed at the tip with a 10-block maturity.
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        tip: Some(TipInfo {
            height: 1_458_817,
            hash: BlockHash::of(&[9]),
            chainlocked: true,
        }),
        txs: vec![
            tx(1, 600, TxStatus::Confirmed, 150_000_000),
            tx(2, 500, TxStatus::Final, -100),
        ],
        ..Default::default()
    });
    let rows = home().get_rows();
    assert_eq!(rows.row_count(), 2, "two rows");
    assert_eq!(
        rows.row_data(0).expect("row 0").badge_kind.as_str(),
        "",
        "no badge before the locks arrive"
    );

    // The lock lands through the badge read (the Futures page's read).
    vm.lock()
        .expect("vm lock")
        .apply_future_badges(vec![FutureLock {
            txid: Txid::of(&[1]),
            amount_sats: 150_000_000,
            maturity: Some(10),
            lock_time: None,
            confirmed_height: Some(1_458_817),
            confirmed_time: Some(1_700_000_000),
            spendable: false,
            direction: FutureDirection::Incoming,
            recipient: None,
        }]);

    let r0 = home().get_rows().row_data(0).expect("row 0");
    assert_eq!(r0.badge_kind.as_str(), "future");
    assert!(!r0.badge_unlocked, "the closed padlock");
    assert_eq!(r0.badge_word.as_str(), "Locked: 9 blocks");

    // The non-future row keeps no badge at all.
    let r1 = home().get_rows().row_data(1).expect("row 1");
    assert_eq!(r1.badge_kind.as_str(), "");
    assert_eq!(r1.badge_word.as_str(), "");
    assert!(!r1.badge_unlocked);
}

/// The same row on HOME (P6-X111): an unconfirmed outgoing future (5 blocks
/// plus 1 hour, -20 RTM) carries its lock badge in the countdown slot — at
/// the card's widths (480, 560, 757 and 1280 px) the amount stays inside the
/// row, the long title keeps a positive width, and the pill overlaps neither
/// of them; under the row's 560 px width it shows its icon only (mirrors
/// Activity's check — the two screens share KitHistoryRow, so a drift on
/// either reds this).
#[test]
fn the_unconfirmed_future_home_row_fits_its_row_at_480_560_757_and_1280() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();
    let settle = || {
        for _ in 0..8 {
            slint::platform::update_timers_and_animations();
        }
    };
    // At 480x360 the peers pill (on by default) pushes Home's first row
    // below the fold (P6-W27) — the pill off keeps the row in view.
    let dir = std::env::temp_dir().join(format!("rl-gui-future-fits-{}", std::process::id()));
    let mut off = rl_gui::config::GuiConfig::defaults(dir.clone());
    off.show_peers_on_home = false;
    vm.lock().expect("vm lock").apply_gui_config(off);
    // The config apply re-seeds the decimals from gui.toml (2) — force eight
    // AFTER it (the guard resets them back when the test ends).
    let _wide = EightPlaces::set();
    settle();

    let amount = "-20.00000000 RTM";
    let title = "Transfer to the long-named cold-storage vault account";
    let row = TxSummary {
        txid: Txid::of(&[90]),
        height: Some(1090),
        timestamp: 600,
        status: TxStatus::Unconfirmed,
        net_sats: -2_000_000_000,
        label: Some(title.to_owned()),
        instant_locked: false,
        consolidation: false,
        reward: None,
        kind: Default::default(),
        issue: None,
    };
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        tip: Some(TipInfo {
            height: 1_458_817,
            hash: BlockHash::of(&[9]),
            chainlocked: true,
        }),
        txs: vec![row],
        ..Default::default()
    });
    // The lock lands through the badge read — unconfirmed, both triggers.
    vm.lock()
        .expect("vm lock")
        .apply_future_badges(vec![FutureLock {
            txid: Txid::of(&[90]),
            amount_sats: 2_000_000_000,
            maturity: Some(5),
            lock_time: Some(3_600),
            confirmed_height: None,
            confirmed_time: None,
            spendable: false,
            direction: FutureDirection::Outgoing,
            recipient: Some("RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh".to_owned()),
        }]);

    let r0 = home().get_rows().row_data(0).expect("row 0");
    // P6-X111: unconfirmed, both triggers — the pill says the rule.
    assert_eq!(r0.badge_kind.as_str(), "future");
    assert!(!r0.badge_unlocked);
    assert_eq!(r0.badge_word.as_str(), "Locked: 5 blocks / 1 h");

    let rect = |e: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, s.width, s.height)
    };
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
        let at = format!("Home at {w}x{h}");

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
        let (ax, _ay, aw, _ah) = amount_r;
        assert!(
            ax >= row.0 - 0.5 && ax + aw <= row.0 + row.2 + 0.5,
            "{at}: the amount spans {ax:.1}..{:.1}, past the row ({:.1}..{:.1})",
            ax + aw,
            row.0,
            row.0 + row.2
        );
        assert!(
            title_r.2 > 0.5,
            "{at}: the title is {:.1} px wide",
            title_r.2
        );
        // A 1 px antialiasing touch is not a collision; the review's C6 case
        // (~57 px into the title column) is far above the tolerance.
        for (ox, oy) in [overlap(pill_r, title_r), overlap(pill_r, amount_r)] {
            assert!(
                !(ox > 1.5 && oy > 1.5),
                "{at}: the pill overlaps by {ox:.1}x{oy:.1} px"
            );
        }
    }
}

/// P6-X69c (card test): an `it` through the real Home. While X69's
/// settled-state slot is unsettled the note "Still scanning. This balance is
/// not final yet." shows under the card; the reopen words carry the
/// re-check's real numbers ("Checking for spent coins, X of Y") and the short
/// catch-up's count ("Catching up N new blocks") — and once settled (or with
/// no scan phase in the process) nothing shows. The node-less test process
/// keeps the slot at `None`, so the test seam sets X69's state on the VM
/// (in production `AppVm::write_home` polls `rl_core::spv::spv_scan_state`).
#[test]
fn home_scan_note_shows_unsettled_and_hides_settled() {
    let (app, vm) = app_on_home();
    let home = || app.global::<rl_gui::Home>();

    // Settled world (the fake snapshot's steady state), no scan phase in this
    // process: no note, no words.
    vm.lock()
        .expect("vm lock")
        .handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
            confirmed_sats: 1_250_000_000,
            ..Balances::default()
        })));
    assert!(home().get_scan_note_text().is_empty(), "settled: no note");
    assert!(
        home().get_scan_progress_text().is_empty(),
        "settled: no words"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), UNSETTLED_NOTE)
            .next()
            .is_none(),
        "the real Home renders no note line while settled"
    );

    // An in-flight first scan: the note only (the scan's own words live on
    // the onboarding screens — X60/X63b own those, not Home).
    {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().set_scan_state(Some(ScanState::Initial));
        v.handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::Scanning,
                height: 100,
                target_height: 1_000_000,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
    }
    assert_eq!(home().get_scan_note_text().as_str(), UNSETTLED_NOTE);
    assert!(
        home().get_scan_progress_text().is_empty(),
        "no progress words on Home while the first scan runs"
    );

    // Unsettled re-check: the note + "Checking for spent coins" / "Block X of Y"
    // (the re-check's cursor of the marker, from its per-batch progress).
    {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().set_scan_state(Some(ScanState::Recheck));
        v.handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::Scanning,
                height: 12_345,
                target_height: 31_000_000,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
    }
    assert_eq!(home().get_scan_note_text().as_str(), UNSETTLED_NOTE);
    assert_eq!(
        home().get_scan_progress_text().as_str(),
        "Checking for spent coins\nBlock 12,345 of 31,000,000"
    );
    // The REAL Home renders both lines (the screen binds the global).
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), UNSETTLED_NOTE)
            .next()
            .is_some(),
        "the real Home renders the note"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Checking for spent coins\nBlock 12,345 of 31,000,000"
        )
        .next()
        .is_some(),
        "the real Home renders the re-check words"
    );

    // A short catch-up after the scan finished: the balance IS final — no
    // note, only the words.
    {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().set_scan_state(Some(ScanState::CatchUp));
        v.handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::Scanning,
                height: 30_999_950,
                target_height: 31_000_000,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
    }
    assert!(
        home().get_scan_note_text().is_empty(),
        "catch-up: the balance is final — no note"
    );
    assert_eq!(
        home().get_scan_progress_text().as_str(),
        "Catching up 50 new blocks"
    );

    // Caught up: the words clear too.
    {
        let mut v = vm.lock().expect("vm lock");
        v.handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::SteadyState,
                height: 31_000_000,
                target_height: 31_000_000,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
    }
    assert!(
        home().get_scan_progress_text().is_empty(),
        "caught up: no words"
    );

    // Settled: everything clears (one more flush writes the globals).
    {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().set_scan_state(Some(ScanState::Settled));
        v.handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
            confirmed_sats: 1_250_000_000,
            ..Balances::default()
        })));
    }
    assert!(home().get_scan_note_text().is_empty(), "settled: no note");
    assert!(
        home().get_scan_progress_text().is_empty(),
        "settled: no words"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), UNSETTLED_NOTE)
            .next()
            .is_none(),
        "the real Home hides the note line once settled"
    );
}

/// P6-X133 (the owner's rc3c note): the Available amount never runs off a
/// narrow window, up to every coin there can be; a wide window and a small
/// sum keep the full size, and the card keeps its height.
#[test]
fn x133_the_available_amount_fits_a_narrow_window() {
    let (app, vm) = app_on_home();
    let (mut heights, mut widths) = (Vec::new(), Vec::new());
    for (w, sats) in [
        (1024.0_f32, 2_100_000_000_000_000_000_u64),
        (480.0, 1_250_000_000),
        (480.0, 362_183_450_019_076),
        (480.0, 2_100_000_000_000_000_000),
    ] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: 700.0,
            }));
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            balances: Some(Balances {
                confirmed_sats: sats,
                ..Balances::default()
            }),
            ..Default::default()
        });
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
        let find = |id: &str| {
            ElementHandle::find_by_element_id(app.as_ref(), id)
                .next()
                .unwrap_or_else(|| panic!("{w}: {id}"))
        };
        let (card, title, amount) = (
            find("HomeScreen::available"),
            find("AvailableCard::title-t"),
            find("AvailableCard::amount-t"),
        );
        let (cp, cs) = (card.absolute_position(), card.size());
        let (ap, asz) = (amount.absolute_position(), amount.size());
        assert!(
            ap.x + asz.width <= cp.x + cs.width - 24.0 + 1.0,
            "{w}, {sats}: the amount ends at {:.1}, the card's content at {:.1}",
            ap.x + asz.width,
            cp.x + cs.width - 24.0
        );
        assert!(
            ap.x >= title.absolute_position().x + title.size().width,
            "{w}, {sats}: the amount starts right of its title"
        );
        widths.push(asz.width);
        heights.push((w, cs.height));
    }
    let narrow: Vec<f32> = heights
        .iter()
        .filter(|(w, _)| *w < 500.0)
        .map(|(_, h)| *h)
        .collect();
    assert!(
        narrow.iter().all(|h| (h - narrow[0]).abs() <= 1.0),
        "the card keeps its height: {narrow:?}"
    );
    // The largest sum: its full size at 1024, smaller at 480.
    assert!(widths[0] > widths[3] + 50.0, "{widths:?}");
}

/// P6-X69c (card test): the note and the worst-case words (a long-history
/// re-check) fit the window at 1024x700 and at the 480x360 minimum — both
/// lines sit in the FIXED section above the rows Flickable, so at the
/// minimum size the PAGE scrolls (P6-MT1b) and the lines render in full:
/// their boxes stay inside the window, below the balance card, nothing
/// clipped.
#[test]
fn home_scan_note_and_words_fit_at_1024_and_480() {
    assert_eq!(
        UNSETTLED_NOTE,
        "Still scanning. This balance is not final yet. Sending is off until the scan is done."
    );
    let (app, vm) = app_on_home();
    let settle = || {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    };
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        // The worst-case words: a long-history re-check.
        {
            let mut v = vm.lock().expect("vm lock");
            v.home_mut().set_scan_state(Some(ScanState::Recheck));
            v.handle_flush(&UiFlush {
                sync: Some(SyncProgress {
                    phase: SyncPhase::Scanning,
                    height: 99_999_999,
                    target_height: 999_999_999,
                    peers: 3,
                    eta_secs: None,
                    last_error: None,
                    next_retry_secs: None,
                    uncovered_below: None,
                }),
                ..Default::default()
            });
        }
        settle();
        let note = ElementHandle::find_by_accessible_label(app.as_ref(), UNSETTLED_NOTE)
            .next()
            .unwrap_or_else(|| panic!("{w}x{h}: the note renders"));
        let words = ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Checking for spent coins\nBlock 99,999,999 of 999,999,999",
        )
        .next()
        .unwrap_or_else(|| panic!("{w}x{h}: the words render"));
        let card = ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::available")
            .next()
            .expect("the balance card");
        let (np, ns) = (note.absolute_position(), note.size());
        let (wp, ws) = (words.absolute_position(), words.size());
        let (cp, cs) = (card.absolute_position(), card.size());
        assert!(
            np.x >= 0.0 && np.x + ns.width <= w,
            "{w}x{h}: the note lies inside the window ({:.1}..{:.1})",
            np.x,
            np.x + ns.width
        );
        assert!(
            wp.x >= 0.0 && wp.x + ws.width <= w,
            "{w}x{h}: the words lie inside the window ({:.1}..{:.1})",
            wp.x,
            wp.x + ws.width
        );
        assert!(
            np.y >= cp.y + cs.height - 1.0,
            "{w}x{h}: the note sits BELOW the card (note y={:.1}, card bottom={:.1})",
            np.y,
            cp.y + cs.height
        );
        assert!(
            wp.y >= np.y + ns.height,
            "{w}x{h}: the words sit BELOW the note (words y={:.1}, note bottom={:.1})",
            wp.y,
            np.y + ns.height
        );
        assert!(
            wp.y - (np.y + ns.height) <= 13.0,
            "{w}x{h}: the words sit DIRECTLY under the note (gap {:.1} px — the page \
             column spacing is s3 = 12 px)",
            wp.y - (np.y + ns.height)
        );
        assert!(
            wp.y + ws.height <= h,
            "{w}x{h}: the words' bottom ({:.1}) stays inside the window — the fixed \
             section, the page scrolls below, nothing clipped",
            wp.y + ws.height
        );
    }
}

/// P6-X90: in a small window "Few peers connected (2)" sat over Home's Receive
/// button. The chip clears both buttons at every height from the minimum up,
/// with one line and with two, and at the 1024x700 design size.
#[test]
fn a_toast_never_covers_the_send_receive_row() {
    let settle = || {
        for _ in 0..8 {
            slint::platform::update_timers_and_animations();
        }
    };
    let short = "Few peers connected (2)";
    let long = "This payment may still go through; check Activity before sending again.";
    for (funded, message) in [(true, short), (false, short), (true, long)] {
        let (app, vm) = app_on_home();
        {
            let mut v = vm.lock().expect("vm lock");
            v.home_mut().set_show_peers(funded);
            if funded {
                v.handle_flush(&snapshot_to_flush({
                    let mut s = fake_snapshot(Balances {
                        confirmed_sats: 1_250_000_000,
                        unconfirmed_sats: 50_000_000,
                        future_locked_sats: 200_000_000,
                        maturing_sats: 300_000_000,
                    });
                    s.sync.peers = 2;
                    s.peers.connected = 2;
                    s
                }));
            }
            v.push_toast(vm::Toast {
                kind: vm::ToastKind::Warning,
                message: message.to_owned(),
                sticky: true,
            });
        }
        settle();
        let sizes = (0..=16_i16)
            .map(|n| (480.0_f32, f32::from(360 + 5 * n)))
            .chain([(1024.0, 700.0)]);
        for (w, h) in sizes {
            app.window()
                .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                    width: w,
                    height: h,
                }));
            settle();
            let chip = ElementHandle::find_by_accessible_label(app.as_ref(), message)
                .find(|e| e.accessible_role() == Some(AccessibleRole::ContentInfo))
                .unwrap_or_else(|| panic!("{w}x{h}: the toast chip"));
            let (cp, cz) = (chip.absolute_position(), chip.size());
            if message == long && w < 1000.0 {
                assert!(cz.height > 30.0, "{w}x{h}: two lines, {cz:?}");
            }
            for id in ["HomeScreen::send-btn", "HomeScreen::receive-btn"] {
                let btn = ElementHandle::find_by_element_id(app.as_ref(), id)
                    .next()
                    .unwrap_or_else(|| panic!("{w}x{h}: {id} renders"));
                let (bp, bz) = (btn.absolute_position(), btn.size());
                let clear = cp.x >= bp.x + bz.width
                    || bp.x >= cp.x + cz.width
                    || cp.y >= bp.y + bz.height
                    || bp.y >= cp.y + cz.height;
                assert!(
                    clear,
                    "funded={funded} {w}x{h}: the toast ({cp:?}, {cz:?}) covers {id} ({bp:?}, {bz:?})"
                );
            }
        }
    }
}

// ── P6-X110 (owner decision 11-29): the sync bar ────────────────────────────

mod p6_x110_sync_bar {
    use super::{app_on_home, fake_snapshot};
    use i_slint_backend_testing::ElementHandle;
    use rl_core::api::{Balances, PeerSummary, SyncPhase, SyncProgress};
    use rl_core::spv::{FastRestoreStatus, ScanState};
    use rl_gui::events::{UiFlush, snapshot_to_flush};
    use rl_gui::vm::AppVm;
    use rl_gui::vm::format::TimeZone;
    use rl_gui::vm::home::{HomeVm, UNSETTLED_NOTE};
    use rl_gui::vm::onboarding_restore::ScanContext;
    use rl_gui::vm::router::Screen;
    use rl_gui::vm::sync_bar::{
        SYNC_BAR_DONE_MS, SYNC_BAR_FADE_MS, SYNC_BAR_SHOW_MS, time_left_text,
    };
    use slint::ComponentHandle;
    use std::rc::Rc;
    use std::sync::Mutex;

    const SHOW: i64 = SYNC_BAR_SHOW_MS;
    const TIP: u32 = 1_483_390;
    use SyncPhase::{Headers, Idle, Scanning, SteadyState};

    fn sp(phase: SyncPhase, height: u32, target: u32) -> SyncProgress {
        SyncProgress {
            phase,
            height,
            target_height: target,
            peers: 2,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }
    }

    fn offline(mut s: SyncProgress) -> SyncProgress {
        s.peers = 0;
        s.last_error = Some("no peer completed a handshake".to_owned());
        s.next_retry_secs = Some(42);
        s
    }

    fn none() -> ScanContext {
        ScanContext::default()
    }

    fn with_step(step: &str) -> ScanContext {
        ScanContext {
            step: Some(step.to_owned()),
            ..ScanContext::default()
        }
    }

    /// One sync line at the virtual millisecond `t`, as a flush brings it.
    fn at(vm: &mut HomeVm, t: i64, s: &SyncProgress, ctx: &ScanContext) {
        vm.apply_flush(&UiFlush {
            sync: Some(s.clone()),
            ..Default::default()
        });
        tick(vm, t, ctx);
        // The pill is written after every update (it latches on "Synced").
        let pill = vm.sync_pill(ctx.step.as_deref()).0;
        if let Some(n) = pill
            .strip_prefix("Syncing ")
            .and_then(|p| p.strip_suffix(" %"))
        {
            assert_eq!(
                Some(n.to_owned()),
                vm.bar().percent().map(|p| p.to_string()),
                "the pill and the bar show one number"
            );
        }
    }

    /// The 200 ms tick: no new line.
    fn tick(vm: &mut HomeVm, t: i64, ctx: &ScanContext) {
        vm.bar_mut().set_time_ms(Some(t));
        vm.bar_update(ctx);
    }

    /// A VM whose bar is up on `s` (its second is over at `SHOW`).
    fn shown(s: &SyncProgress) -> HomeVm {
        let mut vm = HomeVm::new();
        at(&mut vm, 0, s, &none());
        at(&mut vm, SHOW, s, &none());
        assert!(vm.bar().space(), "up: {s:?}");
        vm
    }

    /// A VM at "Fully synchronized" since `SHOW + 500`.
    fn done() -> HomeVm {
        let mut vm = shown(&sp(Scanning, TIP - 700, TIP));
        at(&mut vm, SHOW + 500, &sp(SteadyState, TIP, TIP), &none());
        assert!(vm.bar().done());
        vm
    }

    // ── When it shows ────────────────────────────────────────────────────────

    #[test]
    fn up_to_twenty_blocks_behind_never_bring_the_bar_up() {
        for behind in [0u32, 1, 2, 20] {
            for phase in [Headers, Scanning, SteadyState] {
                let mut vm = HomeVm::new();
                for t in [0, SHOW, 5 * SHOW, 60 * SHOW] {
                    at(&mut vm, t, &sp(phase, TIP - behind, TIP), &none());
                    assert!(!vm.bar().space(), "{behind} behind in {phase:?}");
                }
            }
        }
    }

    #[test]
    fn twenty_one_blocks_behind_show_it_after_one_second() {
        let s = sp(Scanning, TIP - 21, TIP);
        let mut vm = HomeVm::new();
        at(&mut vm, 0, &s, &none());
        tick(&mut vm, SHOW - 1, &none());
        assert!(!vm.bar().space());
        tick(&mut vm, SHOW, &none());
        assert!(vm.bar().space());
        // Gone within the second: never shown.
        let mut vm = HomeVm::new();
        at(&mut vm, 0, &s, &none());
        at(&mut vm, SHOW - 1, &sp(Scanning, TIP - 2, TIP), &none());
        at(&mut vm, 10 * SHOW, &sp(Scanning, TIP, TIP), &none());
        assert!(!vm.bar().space());
    }

    /// Core's lines at a normal start, slow ones included: nothing shows, and
    /// "Fully synchronized" never comes without a bar before it.
    #[test]
    fn a_synced_start_shows_nothing() {
        let mut vm = HomeVm::new();
        let looking = with_step("looking for fast peers");
        let lines = [
            (sp(Idle, 0, 0), none()),
            (sp(Headers, 0, 0), none()),
            (sp(Headers, TIP, TIP), none()),
            (sp(Scanning, 0, TIP), none()),
            (sp(Scanning, 0, TIP), looking),
            (sp(Scanning, TIP - 5, TIP), none()),
            (
                sp(Scanning, TIP, TIP),
                with_step("reading 2,638 blocks for futures and assets"),
            ),
            (sp(SteadyState, TIP, TIP), none()),
        ];
        let mut t = 0;
        for (s, ctx) in &lines {
            for _ in 0..3 {
                at(&mut vm, t, s, ctx);
                assert_eq!((vm.bar().space(), vm.bar().done()), (false, false), "{s:?}");
                t += 4_000;
            }
        }
        // Nor does an offline start of a wallet nothing is known about.
        let mut vm = HomeVm::new();
        for t in [0, 5_000, 60_000] {
            at(&mut vm, t, &offline(sp(Idle, 0, 0)), &none());
            assert!(!vm.bar().space());
        }
    }

    #[test]
    fn a_first_scan_a_recheck_headers_and_electrum_show_it() {
        for state in [ScanState::Initial, ScanState::Recheck] {
            let mut vm = HomeVm::new();
            vm.set_scan_state(Some(state));
            at(&mut vm, 0, &sp(Scanning, TIP - 3, TIP), &none());
            tick(&mut vm, SHOW, &none());
            assert!(vm.bar().space(), "{state:?}");
        }
        let headers = ScanContext {
            extension: Some((12_000, 400_000)),
            ..ScanContext::default()
        };
        let electrum = ScanContext {
            fast: Some(FastRestoreStatus::Asking),
            ..ScanContext::default()
        };
        // P6-X113: the payments, once a server has listed them.
        let checking = ScanContext {
            payments: Some((1_200, 3_815)),
            ..electrum.clone()
        };
        for (ctx, left, count) in [
            (headers, "Downloading headers", "12,000 of 400,000"),
            (electrum, "Asking the Electrum servers", ""),
            (checking, "Checking payment 1,200 of 3,815", ""),
        ] {
            let mut vm = HomeVm::new();
            at(&mut vm, 0, &sp(Scanning, 0, TIP), &ctx);
            tick(&mut vm, SHOW, &ctx);
            assert!(vm.bar().space(), "{left}");
            assert_eq!(vm.bar_title(), left);
            assert_eq!(vm.bar_count(), count, "{left}");
            assert_eq!(vm.bar_right().0, "");
        }
    }

    // ── The fill, and the pill ───────────────────────────────────────────────

    #[test]
    fn the_fill_is_the_steps_total_and_never_moves_backwards() {
        let mut vm = HomeVm::new();
        // Core's 0-of-tip line is not the scan's start: 25 %, not 95 %.
        at(&mut vm, 0, &sp(Headers, TIP, TIP), &none());
        at(&mut vm, 100, &sp(Scanning, 0, TIP), &none());
        assert_eq!(vm.bar().percent(), Some(25));
        let mut last = 0;
        for (i, h) in [500u32, 450, 5_000, 4_000, 9_500].into_iter().enumerate() {
            let t = 1_000 * i as i64;
            at(&mut vm, t, &sp(Scanning, TIP - 10_500 + h, TIP), &none());
            let p = vm.bar().percent().expect("a round runs");
            assert!(p >= last, "{last} -> {p} at {h}");
            last = p;
        }
        assert_eq!(last, 88, "25 + 70 x 9,000 / 10,000");
        // The Electrum step joining later does not take it back either.
        let asking = ScanContext {
            fast: Some(FastRestoreStatus::Asking),
            ..ScanContext::default()
        };
        at(&mut vm, 9_000, &sp(Scanning, TIP - 900, TIP), &asking);
        assert_eq!(vm.bar().percent(), Some(88));
    }

    /// Once up it stays to the end (the last 20 blocks, the last checks), and
    /// the pill is not "Synced" before the bar is done.
    #[test]
    fn it_stays_up_until_core_says_settled() {
        let mut vm = HomeVm::new();
        // The session was synced before (the pill's routine latch is set).
        at(&mut vm, 0, &sp(SteadyState, TIP - 700, TIP - 700), &none());
        vm.set_scan_state(Some(ScanState::CatchUp));
        for (t, h) in [
            (10_000, 700),
            (11_000, 600),
            (12_000, 20),
            (13_000, 1),
            (14_000, 0),
        ] {
            at(&mut vm, t, &sp(Scanning, TIP - h, TIP), &none());
            assert_eq!(vm.bar().space(), t > 10_000, "{h} behind");
            assert!(!vm.bar().done());
        }
        assert_eq!(vm.sync_pill(None).0, "Syncing 95 %");
        let check = with_step("checking 3 withheld transactions");
        at(&mut vm, 15_000, &sp(Scanning, TIP, TIP), &check);
        assert_eq!(vm.bar_title(), "Checking a few blocks once more");
        assert!(!vm.bar().done());
        // Core's word comes through the slot, with no new line.
        vm.set_scan_state(Some(ScanState::Settled));
        tick(&mut vm, 16_000, &none());
        assert!(vm.bar().done());
        assert_eq!(vm.bar().percent(), Some(100));
        assert_eq!(vm.sync_pill(None).0, "Synced · #1,483,390");
    }

    /// P6-X118 (item 5): the catch-up checks withheld blocks between two
    /// batches; its words took the bar's text and the pill for a second each
    /// time. While blocks are being scanned they stay the scan's.
    #[test]
    fn x118_a_withheld_check_during_a_pass_is_not_shown() {
        for (step, after) in [
            (
                "checking 3 withheld transactions",
                "Checking a few blocks once more",
            ),
            (
                "checking 1 withheld transaction",
                "Checking a few blocks once more",
            ),
        ] {
            let mut vm = shown(&sp(Scanning, TIP - 700, TIP));
            let mut t = SHOW;
            for behind in [700, 650, 600, 40] {
                let count = format!(
                    "Block {} of 1,483,390",
                    rl_gui::vm::futures::group_digits(TIP - behind)
                );
                let s = sp(Scanning, TIP - behind, TIP);
                for ctx in [none(), with_step(step), none()] {
                    t += 500;
                    at(&mut vm, t, &s, &ctx);
                    assert_eq!(vm.bar_title(), "Scanning blocks", "{step}");
                    assert_eq!(vm.bar_count(), count, "{step}");
                    let pill = vm.sync_pill(ctx.step.as_deref()).0;
                    assert!(
                        pill.starts_with("Syncing ") && pill.ends_with(" %"),
                        "{pill}"
                    );
                }
            }
            // The last blocks are in: now the check is what goes on.
            t += 500;
            at(&mut vm, t, &sp(Scanning, TIP, TIP), &with_step(step));
            assert_eq!(vm.bar_title(), after);
            assert_eq!(vm.sync_pill(Some(step)).0, after);
            assert!(
                !vm.bar().done(),
                "finding 014: not synced before Core says so"
            );
        }
    }

    #[test]
    fn never_fully_synchronized_while_core_owes_a_scan() {
        for state in [ScanState::Initial, ScanState::Recheck, ScanState::CatchUp] {
            for s in [sp(Scanning, TIP, TIP), sp(SteadyState, TIP, TIP)] {
                let mut vm = shown(&sp(Scanning, TIP - 700, TIP));
                vm.set_scan_state(Some(state));
                at(&mut vm, 2_000, &s, &none());
                assert!(!vm.bar().done(), "{state:?} {s:?}");
            }
        }
        // Nor with a part never scanned, an error, or a line that is no scan.
        let mut uncovered = sp(SteadyState, TIP, TIP);
        uncovered.uncovered_below = Some(1_458_000);
        let mut failing = sp(SteadyState, TIP, TIP);
        failing.last_error = Some("x".to_owned());
        let no_target = sp(SteadyState, 0, 0);
        for s in [
            uncovered,
            failing,
            no_target,
            sp(Headers, TIP, TIP),
            sp(Idle, 0, 0),
        ] {
            let mut vm = shown(&sp(Scanning, TIP - 700, TIP));
            at(&mut vm, 2_000, &s, &none());
            assert!(vm.bar().space() && !vm.bar().done(), "{s:?}");
        }
    }

    // ── The end ──────────────────────────────────────────────────────────────

    #[test]
    fn fully_synchronized_holds_four_seconds_fades_and_closes() {
        let mut vm = done();
        let t = SHOW + 500;
        assert_eq!(vm.bar_title(), "", "the line is gone");
        assert_eq!(vm.bar_right(), (String::new(), String::new()));
        tick(&mut vm, t + SYNC_BAR_DONE_MS - 1, &none());
        assert!(vm.bar().done() && !vm.bar().fading());
        tick(&mut vm, t + SYNC_BAR_DONE_MS, &none());
        assert!(
            vm.bar().fading() && vm.bar().done() && vm.bar().space(),
            "the fade is of the done bar, not of a 12 px one with its line back"
        );
        assert_eq!(vm.bar_title(), "");
        tick(&mut vm, t + SYNC_BAR_DONE_MS + SYNC_BAR_FADE_MS, &none());
        assert!(!vm.bar().space() && !vm.bar().active());
    }

    #[test]
    fn reduced_motion_closes_without_a_fade() {
        let mut vm = done();
        vm.bar_mut().set_reduced_motion(true);
        tick(&mut vm, SHOW + 500 + SYNC_BAR_DONE_MS, &none());
        assert!(!vm.bar().space() && !vm.bar().fading());
    }

    /// Behind again inside the four seconds: the words go with that line.
    #[test]
    fn behind_again_takes_the_words_away_at_once() {
        let t = SHOW + 900;
        // Far: the bar goes on, with the new round's fill.
        let mut vm = done();
        at(&mut vm, t, &sp(Scanning, TIP, TIP + 300), &none());
        assert!(vm.bar().space() && !vm.bar().done());
        assert_eq!(vm.bar().percent(), Some(25));
        assert_eq!(vm.bar_title(), "Scanning blocks");
        assert_eq!(vm.bar_count(), "Block 1,483,390 of 1,483,690");
        // Less than the bar is for, or an error: it closes at once.
        for s in [
            sp(Scanning, TIP, TIP + 10),
            offline(sp(SteadyState, TIP, TIP)),
        ] {
            let mut vm = done();
            at(&mut vm, t, &s, &none());
            assert!(!vm.bar().space(), "{s:?}");
        }
        // A re-check Core owes now.
        let mut vm = done();
        vm.set_scan_state(Some(ScanState::Recheck));
        at(&mut vm, t, &sp(Scanning, 1, TIP), &none());
        assert!(vm.bar().space() && !vm.bar().done());
        // An ordinary new block (the pill stays "Synced" through it) does not.
        let mut vm = done();
        at(&mut vm, t, &sp(Scanning, TIP, TIP + 1), &none());
        assert!(vm.bar().done());
        assert_eq!(vm.sync_pill(None).0, "Synced · #1,483,390");
        // In the fade, too.
        let mut vm = done();
        tick(&mut vm, SHOW + 500 + SYNC_BAR_DONE_MS, &none());
        assert!(vm.bar().fading());
        at(&mut vm, 6_000, &sp(Scanning, TIP, TIP + 300), &none());
        assert!(vm.bar().space() && !vm.bar().done());
    }

    /// A clock set back does not stretch the four seconds (or the first one).
    #[test]
    fn a_clock_that_steps_back_does_not_stretch_a_gate() {
        let mut vm = done();
        tick(&mut vm, -3_600_000, &none());
        assert!(vm.bar().done());
        tick(&mut vm, -3_600_000 + SYNC_BAR_DONE_MS, &none());
        assert!(vm.bar().fading());
        let mut vm = HomeVm::new();
        at(&mut vm, 0, &sp(Scanning, 100, TIP), &none());
        tick(&mut vm, -50_000, &none());
        tick(&mut vm, -50_000 + SHOW, &none());
        assert!(vm.bar().space());
    }

    // ── A new round starts over ──────────────────────────────────────────────

    #[test]
    fn a_new_scan_after_a_finished_one_starts_over() {
        let mut vm = done();
        let t = SHOW + 500 + SYNC_BAR_DONE_MS;
        tick(&mut vm, t, &none());
        tick(&mut vm, t + SYNC_BAR_FADE_MS, &none());
        at(&mut vm, 20_000, &sp(SteadyState, TIP, TIP), &none());
        assert!(!vm.bar().space());
        // 1,000 blocks behind after a night's sleep.
        at(&mut vm, 30_000, &sp(Scanning, TIP, TIP + 1_000), &none());
        at(&mut vm, 31_000, &sp(Scanning, TIP, TIP + 1_000), &none());
        assert!(vm.bar().space());
        assert_eq!(vm.bar().percent(), Some(25), "not the old round's 95 %");
        at(
            &mut vm,
            32_000,
            &sp(Scanning, TIP + 500, TIP + 1_000),
            &none(),
        );
        assert_eq!(vm.bar().percent(), Some(60));
    }

    #[test]
    fn a_paused_scan_has_no_bar_and_resumes_as_a_new_round() {
        let mut vm = shown(&sp(Scanning, 100_000, TIP));
        vm.set_paused_scan(true);
        tick(&mut vm, 2_000, &none());
        assert!(!vm.bar().space(), "the banner says it");
        vm.set_paused_scan(false);
        at(&mut vm, 60_000, &sp(Scanning, 110_000, TIP), &none());
        assert!(!vm.bar().space());
        at(&mut vm, 60_000 + SHOW, &sp(Scanning, 110_000, TIP), &none());
        assert!(vm.bar().space());
        assert_eq!(vm.bar().percent(), Some(25));
    }

    #[test]
    fn offline_keeps_the_bar_and_its_fraction() {
        let mut vm = shown(&sp(Scanning, TIP - 1_000, TIP));
        at(&mut vm, 2_000, &sp(Scanning, TIP - 500, TIP), &none());
        assert_eq!(vm.bar().percent(), Some(60));
        for s in [
            offline(sp(Scanning, TIP - 500, TIP)),
            offline(sp(Idle, 0, 0)),
            offline(sp(Headers, 0, 0)),
        ] {
            at(&mut vm, 60_000, &s, &none());
            assert!(vm.bar().space());
            assert_eq!(vm.bar().percent(), Some(60));
            assert_eq!(vm.bar_title(), "Waiting for peers");
            assert_eq!(vm.bar_count(), "", "nothing is counted offline");
            assert_eq!(vm.bar_right(), (String::new(), String::new()));
        }
        // Peers again: it goes on from there.
        at(&mut vm, 90_000, &sp(Scanning, TIP - 400, TIP), &none());
        assert_eq!(vm.bar().percent(), Some(67));
        assert_eq!(vm.bar_title(), "Scanning blocks");
        assert_eq!(vm.bar_count(), "Block 1,482,990 of 1,483,390");
        // A peer report alone says it, before any sync line does.
        vm.apply_flush(&UiFlush {
            peers: Some(PeerSummary {
                connected: 0,
                limit: 8,
                distinct_subnets: 0,
            }),
            ..Default::default()
        });
        tick(&mut vm, 91_000, &none());
        assert_eq!(vm.bar_title(), "Waiting for peers");
    }

    // ── The line's words ─────────────────────────────────────────────────────

    /// P6-X155 (the owner, 12-01): what is happening above the bar, the
    /// count under it — "Block X of Y" only where blocks are counted.
    #[test]
    fn every_left_text() {
        for (s, want, count) in [
            (sp(Idle, 0, 0), "Connecting", ""),
            (sp(Headers, 500, 1_000), "Downloading headers", ""),
            (
                sp(Scanning, 26_975, TIP),
                "Scanning blocks",
                "Block 26,975 of 1,483,390",
            ),
            (sp(Scanning, 5, 0), "Scanning blocks", ""),
            (sp(SteadyState, TIP, TIP), "Finishing up", ""),
            (
                sp(SteadyState, TIP - 2_000, TIP),
                "Scanning blocks",
                "Block 1,481,390 of 1,483,390",
            ),
        ] {
            let mut vm = HomeVm::new();
            at(&mut vm, 0, &s, &none());
            assert_eq!(vm.bar_title(), want);
            assert_eq!(vm.bar_count(), count, "{want}");
        }
        assert_eq!(HomeVm::new().bar_title(), "");
        assert_eq!(HomeVm::new().bar_count(), "");
        // Core's step (first letter capital), and no step.
        let mut vm = HomeVm::new();
        let s = sp(Scanning, 5, 10);
        at(&mut vm, 0, &s, &with_step("looking for fast peers"));
        assert_eq!(vm.bar_title(), "Looking for fast peers");
        assert_eq!(
            vm.bar_count(),
            "Block 5 of 10",
            "the count stays under a step"
        );
        at(&mut vm, 0, &s, &with_step(""));
        assert_eq!(vm.bar_title(), "Scanning blocks");
        // The re-check says so, whatever its step is called.
        vm.set_scan_state(Some(ScanState::Recheck));
        let ctx = with_step("checking earlier blocks for newly covered addresses");
        at(&mut vm, 0, &sp(Scanning, 12_000, 40_000), &ctx);
        assert_eq!(vm.bar_title(), "Checking for spent coins");
        assert_eq!(vm.bar_count(), "Block 12,000 of 40,000");
        // Without a scan line yet: the words, and no number that isn't there.
        at(&mut vm, 0, &sp(Headers, 0, 0), &ctx);
        assert_eq!(vm.bar_title(), "Checking for spent coins");
        assert_eq!(vm.bar_count(), "");
    }

    #[test]
    fn every_right_text() {
        let utc = TimeZone::UTC;
        // 2026-11-29 14:44, 15:00 and 23:30.
        let (a, b, c) = (1_795_963_440, 1_795_964_400, 1_795_995_000);
        for (secs, now, text, tail) in [
            (None, a, "", ""),
            (Some(0), a, "Less than a minute left", ""),
            (Some(59), a, "Less than a minute left", ""),
            (Some(60), a, "About 1 min left", ", ready around 2:45 PM"),
            (
                Some(1_440),
                a,
                "About 24 min left",
                ", ready around 3:08 PM",
            ),
            (
                Some(5_400),
                b,
                "About 90 min left",
                ", ready around 4:30 PM",
            ),
            (
                Some(5_460),
                b,
                "About 1 h 31 min left",
                ", ready around 4:31 PM",
            ),
            (Some(7_200), b, "About 2 h left", ", ready around 5:00 PM"),
            (
                Some(9_600),
                b,
                "About 2 h 40 min left",
                ", ready around 5:40 PM",
            ),
            (
                Some(9_600),
                c,
                "About 2 h 40 min left",
                ", ready tomorrow around 2:10 AM",
            ),
            (
                Some(270_000),
                b,
                "About 75 h left",
                ", ready around Dec 2, 6:00 PM",
            ),
            // A rate too slow to mean anything.
            (Some(30 * 86_400 + 1), b, "", ""),
            (Some(u64::MAX), i64::MAX, "", ""),
        ] {
            let got = time_left_text(secs, now, &utc, false);
            assert_eq!(got, (text.to_owned(), tail.to_owned()), "{secs:?}");
        }
        let (_, tail) = time_left_text(Some(1_440), a, &utc, true);
        assert_eq!(tail, ", ready around 15:08", "the 24-hour format");
    }

    #[test]
    fn the_time_left_of_a_scan() {
        // 26,974 blocks in 25 s: about 24 minutes for the rest.
        let mut vm = HomeVm::new();
        for (t, h) in [(0, 1), (2_000, 2_200), (12_000, 12_950)] {
            at(&mut vm, t, &sp(Scanning, h, TIP), &none());
            if t < 10_000 {
                assert_eq!(vm.bar_right().0, "");
            }
        }
        at(&mut vm, 25_000, &sp(Scanning, 26_975, TIP), &none());
        let (text, tail) = vm.bar_right();
        assert_eq!(text, "About 24 min left");
        assert!(tail.starts_with(", ready around "), "{tail}");
        // A stall: the estimate stays on the line while no number moves, the
        // ticks running, for up to STALL_MS (10 min; P6-X166: it used to go
        // blank after 90 s, then come back at a wild number).
        let stall = rl_gui::vm::sync_eta::STALL_MS;
        for t in (25_000..25_000 + stall).step_by(1_000) {
            tick(&mut vm, t, &none());
            assert!(vm.bar_right().0.starts_with("About 2"), "at {t}");
        }
        tick(&mut vm, 25_000 + stall, &none());
        assert_eq!(vm.bar_right().0, "", "10 min without progress");
        // It goes on: no wild number, then an estimate again.
        let t0 = 25_000 + stall;
        for (t, h) in [
            (t0 + 1_000, 27_000),
            (t0 + 11_000, 37_800),
            (t0 + 21_500, 49_000),
        ] {
            at(&mut vm, t, &sp(Scanning, h, TIP), &none());
        }
        assert!(vm.bar_right().0.ends_with(" left"), "{:?}", vm.bar_right());
    }

    /// The header steps' pace is not the scan's: no estimate before it. Core's
    /// own number fills in while the bar's is young, and only then.
    #[test]
    fn the_other_sources_of_the_time_left() {
        let mut vm = HomeVm::new();
        for (t, done) in [(0, 0), (6_000, 200_000), (12_000, 400_000)] {
            let ctx = ScanContext {
                extension: Some((done, 400_000)),
                ..ScanContext::default()
            };
            at(&mut vm, t, &sp(Headers, TIP, TIP), &ctx);
            assert_eq!(vm.bar_right().0, "");
        }
        let mut vm = HomeVm::new();
        for (t, h, want) in [
            (0, 1, "About 50 min left"),
            (5_000, 5_400, "About 50 min left"),
            (25_000, 26_975, "About 24 min left"),
        ] {
            let mut s = sp(Scanning, h, TIP);
            s.eta_secs = Some(3_000);
            at(&mut vm, t, &s, &none());
            assert_eq!(vm.bar_right().0, want, "at {t}");
        }
        // And it is dropped in a stall like the bar's own (STALL_MS, P6-X166).
        let mut vm = HomeVm::new();
        let mut s = sp(Scanning, 1, TIP);
        s.eta_secs = Some(3_000);
        at(&mut vm, 0, &s, &none());
        tick(&mut vm, rl_gui::vm::sync_eta::STALL_MS - 1_000, &none());
        assert_eq!(
            vm.bar_right().0,
            "About 50 min left",
            "kept in a short stall"
        );
        tick(&mut vm, rl_gui::vm::sync_eta::STALL_MS, &none());
        assert_eq!(vm.bar_right().0, "");
    }

    /// The total stands still during a re-check; its own numbers give the time.
    #[test]
    fn a_recheck_is_timed_by_its_own_numbers() {
        let mut vm = shown(&sp(Scanning, 1, 40_000));
        at(&mut vm, 2_000, &sp(Scanning, 40_000, 40_000), &none());
        assert_eq!(vm.bar().percent(), Some(95));
        vm.set_scan_state(Some(ScanState::Recheck));
        let ctx = ScanContext {
            step: Some("checking earlier blocks for newly covered addresses".to_owned()),
            pass: Some(1),
            ..ScanContext::default()
        };
        for (t, h) in [(3_000, 0), (13_000, 2_000), (23_000, 4_000)] {
            at(&mut vm, t, &sp(Scanning, h, 40_000), &ctx);
        }
        assert_eq!(vm.bar().percent(), Some(95), "not backwards");
        assert_eq!(vm.bar_right().0, "About 3 min left");
    }

    // ── The app ──────────────────────────────────────────────────────────────

    type Vm = Rc<Mutex<AppVm>>;

    fn settle() {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    }

    fn flush_at(vm: &Vm, t: i64, s: &SyncProgress) {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().bar_mut().set_time_ms(Some(t));
        v.handle_flush(&UiFlush {
            sync: Some(s.clone()),
            ..Default::default()
        });
        drop(v);
        settle();
    }

    /// The app's own 200 ms tick, no flush.
    fn tick_at(vm: &Vm, t: i64) {
        let mut v = vm.lock().expect("vm lock");
        v.home_mut().bar_mut().set_time_ms(Some(t));
        v.on_auto_lock_tick();
        drop(v);
        settle();
    }

    fn by_label(app: &Rc<rl_gui::App>, label: &str) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(app.as_ref(), label).next()
    }

    fn by_id(app: &Rc<rl_gui::App>, id: &str) -> ElementHandle {
        ElementHandle::find_by_element_id(app.as_ref(), id)
            .next()
            .unwrap_or_else(|| panic!("no {id}"))
    }

    fn track(app: &Rc<rl_gui::App>) -> ElementHandle {
        by_label(app, "Sync progress").expect("the bar renders")
    }

    fn card_y(app: &Rc<rl_gui::App>) -> f32 {
        by_id(app, "HomeScreen::available").absolute_position().y
    }

    fn resize(app: &Rc<rl_gui::App>, width: f32, height: f32) {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width,
                height,
            }));
        settle();
    }

    /// The ticks alone show it, hold it, fade it and close its space: no sync
    /// line comes for minutes after the last block.
    #[test]
    fn the_tick_runs_the_gates_and_the_hidden_bar_takes_no_space() {
        let (app, vm) = app_on_home();
        vm.lock()
            .expect("vm lock")
            .handle_flush(&snapshot_to_flush(fake_snapshot(Balances::default())));
        settle();
        assert!(by_label(&app, "Sync progress").is_none());
        let y0 = card_y(&app);
        flush_at(&vm, 0, &sp(Scanning, TIP - 700, TIP));
        tick_at(&vm, SHOW - 200);
        assert!(by_label(&app, "Sync progress").is_none());
        assert_eq!(card_y(&app), y0);

        tick_at(&vm, SHOW);
        assert!((track(&app).size().height - 12.0).abs() <= 1.0);
        let bar = by_id(&app, "HomeScreen::sync-bar");
        let dy = card_y(&app) - y0;
        assert!(
            (dy - bar.size().height - 12.0).abs() <= 1.0,
            "the bar and one column gap: {dy} vs {}",
            bar.size().height
        );
        assert!(
            dy <= 72.0,
            "the title, the bar, its line and the gaps, no more: {dy}"
        );

        flush_at(&vm, 2_000, &sp(SteadyState, TIP, TIP));
        let bar = by_id(&app, "HomeScreen::sync-bar");
        assert!(
            (bar.size().height - 24.0).abs() <= 1.0,
            "the 24 px bar alone, no line: {}",
            bar.size().height
        );
        assert_eq!(track(&app).accessible_value().as_deref(), Some("100%"));
        assert!(by_label(&app, "Block 1,483,390 of 1,483,390").is_none());
        assert!(
            by_label(&app, "Scanning blocks").is_none(),
            "no title on the full bar"
        );
        let words = by_label(&app, "Fully synchronized").expect("the words");
        let (t, w) = (track(&app), words);
        let mid = |e: &ElementHandle| e.absolute_position().x + e.size().width / 2.0;
        assert!((mid(&t) - mid(&w)).abs() <= 1.0, "centred on the bar");
        assert_eq!(w.size().height, t.size().height);

        tick_at(&vm, 2_000 + SYNC_BAR_DONE_MS);
        assert!(by_label(&app, "Fully synchronized").is_some(), "fading");
        tick_at(&vm, 2_000 + SYNC_BAR_DONE_MS + SYNC_BAR_FADE_MS);
        assert!(by_label(&app, "Sync progress").is_none());
        assert_eq!(card_y(&app), y0, "the space closed");
        assert!(!vm.lock().expect("vm lock").home().bar().active());
    }

    #[test]
    fn it_spans_the_content_at_every_width_and_narrow_drops_the_ready_time() {
        let (app, vm) = app_on_home();
        for (t, h) in [(0, 1), (SHOW, 900), (12_000, 12_950), (25_000, 26_975)] {
            flush_at(&vm, t, &sp(Scanning, h, TIP));
        }
        for w in [480.0_f32, 559.0, 560.0, 757.0, 1280.0, 1920.0] {
            resize(&app, w, 800.0);
            let (bar, card) = (track(&app), by_id(&app, "HomeScreen::available"));
            assert!((bar.size().width - card.size().width).abs() <= 1.0, "{w}");
            assert!((bar.absolute_position().x - card.absolute_position().x).abs() <= 1.0);
            assert!((bar.size().height - 12.0).abs() <= 1.0);
            let short = by_label(&app, "About 24 min left");
            assert_eq!(short.is_some(), w < 560.0, "{w}");
            // Both texts inside the bar's width.
            let right = by_id(&app, "KitSyncBar::right-t");
            let left = by_id(&app, "KitSyncBar::left-t");
            let end = right.absolute_position().x + right.size().width;
            assert!(
                end <= bar.absolute_position().x + bar.size().width + 1.0,
                "{w}"
            );
            assert!(
                left.absolute_position().x + left.size().width <= right.absolute_position().x,
                "{w}"
            );
        }
    }

    /// The fill grows from the left edge, and 1 % is still a whole round cap.
    #[test]
    fn the_fill_starts_at_the_left_edge() {
        let (app, vm) = app_on_home();
        flush_at(&vm, 0, &sp(Scanning, 1, TIP));
        flush_at(&vm, SHOW, &sp(Scanning, 1, TIP));
        for w in [480.0_f32, 1024.0] {
            resize(&app, w, 700.0);
            for percent in [0, 1, 2, 26, 60, 95, 100] {
                crate::support::set_bar_percent(&app, percent);
                settle();
                let (t, f) = (track(&app), by_id(&app, "KitSyncBar::fill"));
                assert_eq!(f.absolute_position(), t.absolute_position(), "{percent}");
                let want = match percent {
                    0 => 0.0,
                    p => (t.size().width * p as f32 / 100.0).max(12.0),
                };
                assert!((f.size().width - want).abs() <= 1.0, "{percent} at {w}");
            }
        }
    }

    /// The moving words live in one place; the note under the card stays.
    #[test]
    fn the_note_stays_and_the_moving_words_move_to_the_bar() {
        use rl_gui::Home;
        let (app, vm) = app_on_home();
        vm.lock()
            .expect("vm lock")
            .home_mut()
            .set_scan_state(Some(ScanState::Recheck));
        let (title, count) = ("Checking for spent coins", "Block 12,000 of 40,000");
        let s = sp(Scanning, 12_000, 40_000);
        flush_at(&vm, 0, &s);
        assert_eq!(
            app.global::<Home>().get_scan_progress_text(),
            format!("{title}\n{count}")
        );
        tick_at(&vm, SHOW);
        assert_eq!(app.global::<Home>().get_scan_progress_text(), "");
        assert_eq!(app.global::<Home>().get_bar_title(), title);
        assert_eq!(app.global::<Home>().get_bar_count(), count);
        assert_eq!(app.global::<Home>().get_scan_note_text(), UNSETTLED_NOTE);
        // P6-X155 (the owner, 12-01): the words above the bar, the count
        // under it at the bar's left edge, the bar between them.
        settle();
        let t = track(&app);
        let above = by_label(&app, title).expect("the words render");
        let under = by_label(&app, count).expect("the count renders");
        let (ty, th) = (t.absolute_position().y, t.size().height);
        assert!(
            above.absolute_position().y + above.size().height <= ty + 0.5,
            "the words stand above the bar"
        );
        assert!(
            under.absolute_position().y >= ty + th - 0.5,
            "the count under it"
        );
        assert!(
            (under.absolute_position().x - t.absolute_position().x).abs() <= 1.0,
            "the count starts at the bar's left edge"
        );
        assert!(
            (above.absolute_position().x - t.absolute_position().x).abs() <= 1.0,
            "and so do the words"
        );
    }

    /// P6-X169 (the owner, 12-02): at the design size (the window's opening
    /// size) Home never scrolls — five recent rows, every balance line, the
    /// peers pill on, and the sync bar up with the first-scan note under the
    /// card. The rows take what is left; the page only scrolls in a smaller
    /// window.
    #[test]
    fn x169_home_fits_the_design_size_with_the_bar_up() {
        use rl_core::api::TxStatus;
        use slint::Model as _;
        let (app, vm) = app_on_home();
        resize(&app, 1024.0, 700.0);
        {
            let mut v = vm.lock().expect("vm lock");
            v.home_mut().set_show_peers(true);
            let mut s = fake_snapshot(Balances {
                confirmed_sats: 1_250_000_000,
                unconfirmed_sats: 50_000_000,
                future_locked_sats: 200_000_000,
                maturing_sats: 300_000_000,
            });
            s.peers.connected = 8;
            s.peers.distinct_subnets = 8;
            v.handle_flush(&snapshot_to_flush(s));
            v.handle_flush(&UiFlush {
                txs: (1..=6)
                    .map(|i| super::tx(i, 100 * i as i64, TxStatus::Final, 100_000_000))
                    .collect(),
                ..Default::default()
            });
        }
        settle();
        let fits = |what: &str| {
            let col = by_id(&app, "HomeScreen::page-col").size().height;
            let view = by_id(&app, "HomeScreen::page-flick").size().height;
            eprintln!("X169 {what}: page column {col:.1} px, viewport {view:.1} px");
            assert!(
                col <= view + 0.5,
                "{what}: Home scrolls at 1024x700 ({col:.1} > {view:.1})"
            );
        };
        assert_eq!(app.global::<rl_gui::Home>().get_rows().row_count(), 5);
        fits("synced, five rows, every balance line, the peers pill");
        let card_h = by_id(&app, "HomeScreen::available").size().height;
        vm.lock()
            .expect("vm lock")
            .home_mut()
            .set_scan_state(Some(ScanState::Initial));
        flush_at(&vm, 0, &sp(Scanning, 26_975, TIP));
        flush_at(&vm, SHOW, &sp(Scanning, 26_975, TIP));
        assert!(by_label(&app, "Sync progress").is_some(), "the bar is up");
        assert!(by_label(&app, UNSETTLED_NOTE).is_some(), "the note is up");
        fits("the first scan: the bar and the note too");
        // The rows list took the shortfall (at least three rows stay in
        // view) and nothing else was squashed: the card keeps its height.
        let rows = by_id(&app, "HomeScreen::rows-flick").size().height;
        let three = 3.0 * 48.0 + 2.0 * 12.0;
        assert!(
            rows >= three - 0.5 && rows < 5.0 * 48.0 + 4.0 * 12.0,
            "the rows give the shortfall, three rows stay: {rows:.1} px"
        );
        assert!(
            (by_id(&app, "HomeScreen::available").size().height - card_h).abs() < 0.5,
            "the Available card keeps its height"
        );
    }

    /// P6-X169 (the owner, 12-02): the lock button's tooltip (the countdown
    /// line) opens beside the button and inside the window. It was anchored
    /// at the window's top-left corner, half under the rail.
    #[test]
    fn x169_the_lock_tooltip_opens_beside_the_lock_button() {
        let (app, _vm) = app_on_home();
        for (w, h) in [(1024.0, 700.0), (480.0, 360.0)] {
            resize(&app, w, h);
            let lock = by_label(&app, "Lock wallet")
                .or_else(|| by_label(&app, "Wallet locked"))
                .expect("the lock button");
            let (bp, bs) = (lock.absolute_position(), lock.size());
            // Hover it and wait out the kit's 300 ms: the searches skip hidden
            // items, so the one tooltip found is the one on screen.
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(
                        bp.x + bs.width / 2.0,
                        bp.y + bs.height / 2.0,
                    ),
                });
            for _ in 0..8 {
                i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(60));
            }
            settle();
            let tips: Vec<_> =
                ElementHandle::find_by_element_id(app.as_ref(), "KitIconButton::tip").collect();
            assert_eq!(tips.len(), 1, "{w}x{h}: one tooltip on screen");
            let tip = &tips[0];
            let (tp, ts) = (tip.absolute_position(), tip.size());
            eprintln!(
                "X169 {w}x{h}: lock at {:.0},{:.0} {:.0}x{:.0}, tooltip at {:.0},{:.0} {:.0}x{:.0}",
                bp.x, bp.y, bs.width, bs.height, tp.x, tp.y, ts.width, ts.height
            );
            assert!(
                tp.x >= -0.5
                    && tp.y >= -0.5
                    && tp.x + ts.width <= w + 0.5
                    && tp.y + ts.height <= h + 0.5,
                "{w}x{h}: the tooltip stays inside the window"
            );
            assert!(
                tp.x < bp.x + bs.width && tp.x + ts.width > bp.x,
                "{w}x{h}: the tooltip spans the button's column"
            );
            let gap = if tp.y >= bp.y + bs.height - 0.5 {
                tp.y - (bp.y + bs.height)
            } else {
                bp.y - (tp.y + ts.height)
            };
            assert!(
                (-0.5..=16.0).contains(&gap),
                "{w}x{h}: the tooltip sits just above or below the button (gap {gap:.1})"
            );
            // The pointer leaves; the next size starts with no tooltip.
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(w / 2.0, h / 2.0),
                });
            for _ in 0..8 {
                i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(60));
            }
            settle();
        }
    }

    /// P6-X170 (the owner, 12-02): the Maturing sentence opens centred under
    /// its figure (the middle column), Pending's ends at its figure's right
    /// edge, Locked's starts at its left edge (as before).
    #[test]
    fn x170_balance_tips_line_up_with_their_figure() {
        let (app, vm) = app_on_home();
        resize(&app, 1024.0, 700.0);
        vm.lock()
            .expect("vm lock")
            .handle_flush(&snapshot_to_flush(fake_snapshot(Balances {
                confirmed_sats: 1_250_000_000,
                unconfirmed_sats: 50_000_000,
                future_locked_sats: 200_000_000,
                maturing_sats: 300_000_000,
            })));
        settle();
        let wait = || {
            for _ in 0..8 {
                i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(60));
            }
            settle();
        };
        for (fig_id, align) in [
            ("AvailableCard::locked-fig", 0),
            ("AvailableCard::maturing-fig", 1),
            ("AvailableCard::pending-fig", 2),
        ] {
            let fig = by_id(&app, fig_id);
            let (fp, fs) = (fig.absolute_position(), fig.size());
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(
                        fp.x + fs.width / 2.0,
                        fp.y + fs.height / 2.0,
                    ),
                });
            wait();
            let tips: Vec<_> =
                ElementHandle::find_by_element_id(app.as_ref(), "HomeScreen::balance-tip")
                    .collect();
            assert_eq!(tips.len(), 1, "{fig_id}: the box is up");
            let (tp, ts) = (tips[0].absolute_position(), tips[0].size());
            let (got, want) = match align {
                0 => (tp.x, fp.x),
                1 => (tp.x + ts.width / 2.0, fp.x + fs.width / 2.0),
                _ => (tp.x + ts.width, fp.x + fs.width),
            };
            assert!(
                (got - want).abs() < 1.0,
                "{fig_id}: the box lines up with the figure ({got:.1} vs {want:.1})"
            );
            app.window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(500.0, 650.0),
                });
            wait();
        }
    }

    /// P6-X169 (the owner, 12-02): maximized, Home stays at the left like
    /// every other screen; the column keeps its 880 px cap (plus padding).
    #[test]
    fn x169_home_stays_left_in_a_wide_window() {
        let (app, _vm) = app_on_home();
        resize(&app, 1920.0, 1040.0);
        let flick = by_id(&app, "HomeScreen::page-flick");
        let col = by_id(&app, "HomeScreen::page-col");
        let dx = col.absolute_position().x - flick.absolute_position().x;
        assert!(
            dx.abs() < 0.5,
            "Home's column starts at the left ({dx:.1} px in)"
        );
        assert!(
            (col.size().width - (880.0 + 2.0 * 16.0)).abs() < 0.5,
            "the column keeps its cap: {:.1}",
            col.size().width
        );
    }

    /// P6-X118: the longer note in the smallest window, with the bar up.
    #[test]
    fn x118_the_note_fits_the_smallest_window_under_the_bar() {
        let (app, vm) = app_on_home();
        resize(&app, 480.0, 360.0);
        vm.lock()
            .expect("vm lock")
            .home_mut()
            .set_scan_state(Some(ScanState::Initial));
        flush_at(&vm, 0, &sp(Scanning, 26_975, TIP));
        flush_at(&vm, SHOW, &sp(Scanning, 26_975, TIP));
        assert!(by_label(&app, "Sync progress").is_some(), "the bar is up");
        let note = by_label(&app, UNSETTLED_NOTE).expect("the note");
        let (p, z) = (note.absolute_position(), note.size());
        assert!(
            p.x >= 0.0 && p.x + z.width <= 480.0 && p.y + z.height <= 360.0,
            "{p:?} {z:?}"
        );
        // P6-X155: here the words and the count share the line under the bar.
        assert!(
            by_label(&app, "Scanning blocks · Block 26,975 of 1,483,390").is_some(),
            "one line under the bar in the narrow window"
        );
    }

    /// Locking hides Home, not the sync: the fraction goes on behind the lock
    /// screen and is there after the unlock; what ended meanwhile is over.
    #[test]
    fn lock_and_unlock_keep_the_round() {
        let (app, vm) = app_on_home();
        flush_at(&vm, 0, &sp(Scanning, TIP - 1_000, TIP));
        flush_at(&vm, SHOW, &sp(Scanning, TIP - 1_000, TIP));
        assert!(by_label(&app, "Sync progress").is_some());
        vm.lock().expect("vm lock").lock_pressed();
        assert_eq!(vm.lock().expect("vm lock").route(), Screen::Lock);
        flush_at(&vm, 5_000, &sp(Scanning, TIP - 500, TIP));
        let unlock = || {
            crate::support::route_to(&vm, Screen::Home);
            settle();
        };
        unlock();
        assert_eq!(track(&app).accessible_value().as_deref(), Some("60%"));
        // It ends behind the lock screen.
        crate::support::route_to(&vm, Screen::Settings);
        flush_at(&vm, 6_000, &sp(SteadyState, TIP, TIP));
        tick_at(&vm, 6_000 + SYNC_BAR_DONE_MS);
        tick_at(&vm, 6_000 + SYNC_BAR_DONE_MS + SYNC_BAR_FADE_MS);
        unlock();
        assert!(by_label(&app, "Sync progress").is_none());
        assert!(by_label(&app, "Fully synchronized").is_none());
    }

    /// A new, restored or imported wallet: nothing of the old one's bar.
    #[test]
    fn another_wallet_starts_over() {
        for end in [
            AppVm::finish_onboarding,
            AppVm::finish_restore,
            AppVm::finish_import,
        ] {
            let (_app, vm) = app_on_home();
            flush_at(&vm, 0, &sp(Scanning, TIP - 1_000, TIP));
            flush_at(&vm, SHOW, &sp(Scanning, TIP - 100, TIP));
            assert_eq!(vm.lock().expect("vm lock").home().bar().percent(), Some(88));
            end(&mut vm.lock().expect("vm lock"));
            {
                let v = vm.lock().expect("vm lock");
                assert!(!v.home().bar().space() && !v.home().bar().done());
                assert_eq!(v.home().bar().percent(), None);
            }
            flush_at(&vm, 9_000, &sp(Scanning, 1_000, TIP));
            let v = vm.lock().expect("vm lock");
            assert_eq!(v.home().bar().percent(), Some(25));
            assert!(!v.home().bar().space(), "its second runs again");
        }
    }
}

/// P6-X118: a restore or an import comes to Home when its block scan begins.
/// More than 20,000 blocks to go: one notice says what goes on.
mod p6_x118_scan_notice {
    use super::app_on_home;
    use crate::support::input::{click, press_key};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle};
    use rl_core::api::{SyncPhase, SyncProgress};
    use rl_core::spv::{FastRestoreStatus, ScanState};
    use rl_gui::events::UiFlush;
    use rl_gui::vm::AppVm;
    use rl_gui::vm::onboarding_restore::ScanContext;
    use rl_gui::vm::router::Screen;
    use slint::ComponentHandle;
    use slint::platform::Key;
    use std::rc::Rc;
    use std::sync::Mutex;

    const TIP: u32 = 1_483_390;
    const TITLE: &str = "Scanning the blockchain";
    const TEXT: &str = "The headers are in. Your coins appear while the wallet scans the blocks. You can look around and change settings meanwhile. Sending, minting and consolidating stay off until the scan is done.";

    type Vm = Rc<Mutex<AppVm>>;

    fn settle() {
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
        }
    }

    fn feed_in(vm: &Vm, phase: SyncPhase, height: u32, ctx: ScanContext) {
        let mut v = vm.lock().expect("vm lock");
        v.set_scan_context(Some(ctx));
        v.handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase,
                height,
                target_height: TIP,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
        drop(v);
        settle();
    }

    fn scanning(vm: &Vm, left: u32) {
        feed_in(vm, SyncPhase::Scanning, TIP - left, ScanContext::default());
    }

    /// The screen's end and the services screen's, as the app calls them.
    fn to_home(vm: &Vm, end: fn(&mut AppVm)) {
        let mut v = vm.lock().expect("vm lock");
        end(&mut v);
        assert_eq!(v.route(), Screen::OnboardingServices);
        v.finish_services();
        assert_eq!(v.route(), Screen::Home);
        drop(v);
        settle();
    }

    fn up(app: &Rc<rl_gui::App>) -> bool {
        let has = |label| {
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .is_some()
        };
        assert_eq!(has(TITLE), has(TEXT), "the title and the text");
        has(TITLE)
    }

    /// Home, come from an import with `left` blocks to scan.
    fn imported(left: u32) -> (Rc<rl_gui::App>, Vm) {
        let (app, vm) = app_on_home();
        scanning(&vm, left);
        to_home(&vm, AppVm::finish_import);
        (app, vm)
    }

    fn ok(app: &Rc<rl_gui::App>) -> ElementHandle {
        ElementHandle::find_by_accessible_label(app.as_ref(), "OK")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .expect("the OK button")
    }

    #[test]
    fn more_than_twenty_thousand_blocks_left_show_it() {
        for end in [AppVm::finish_import, AppVm::finish_restore] {
            for (left, shown) in [(20_000, false), (20_001, true), (1_000_000, true)] {
                let (app, vm) = app_on_home();
                // The scan's first line comes before the move to Home …
                scanning(&vm, left);
                assert!(!up(&app), "an app on Home anyway: no notice");
                to_home(&vm, end);
                assert_eq!(up(&app), shown, "{left} left");
                assert_eq!(app.get_scan_notice_ok_focused(), shown);
                // … or after it. Once decided, a longer rest later asks nothing.
                scanning(&vm, 400_000);
                assert_eq!(up(&app), shown, "{left} left: decided");
            }
        }
    }

    #[test]
    fn it_waits_for_the_line_that_knows_how_much_is_left() {
        let (app, vm) = app_on_home();
        to_home(&vm, AppVm::finish_restore);
        assert!(!up(&app), "no line yet");
        feed_in(
            &vm,
            SyncPhase::Headers,
            TIP - 900_000,
            ScanContext::default(),
        );
        feed_in(&vm, SyncPhase::Scanning, 0, ScanContext::default());
        for ctx in [
            ScanContext {
                extension: Some((1, 100)),
                ..ScanContext::default()
            },
            ScanContext {
                fast: Some(FastRestoreStatus::Asking),
                ..ScanContext::default()
            },
        ] {
            feed_in(&vm, SyncPhase::Scanning, 100_000, ctx);
            assert!(!up(&app), "not the scan yet");
        }
        scanning(&vm, 700_000);
        assert!(up(&app));
    }

    #[test]
    fn ok_return_and_escape_close_it_for_good() {
        for how in ["click", "return", "space", "escape"] {
            let (app, vm) = imported(700_000);
            assert!(up(&app));
            assert!(app.get_scan_notice_ok_focused(), "OK takes the keyboard");
            press_key(app.as_ref(), Key::Tab);
            assert!(app.get_scan_notice_ok_focused(), "Tab stays on OK");
            match how {
                "click" => click(app.as_ref(), &ok(&app)),
                "return" => press_key(app.as_ref(), Key::Return),
                "space" => press_key(app.as_ref(), " "),
                _ => press_key(app.as_ref(), Key::Escape),
            }
            settle();
            assert!(!up(&app), "{how}");
            assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
            scanning(&vm, 650_000);
            crate::support::route_to(&vm, Screen::Settings);
            crate::support::route_to(&vm, Screen::Home);
            scanning(&vm, 600_000);
            assert!(!up(&app), "{how}: once");
        }
    }

    #[test]
    fn the_page_behind_it_takes_no_click() {
        let (app, _vm) = imported(700_000);
        let receive = ElementHandle::find_by_accessible_label(app.as_ref(), "Receive")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .expect("Home's Receive");
        click(app.as_ref(), &receive);
        settle();
        assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
        assert!(up(&app));
        press_key(app.as_ref(), Key::Return);
        click(app.as_ref(), &receive);
        settle();
        assert_eq!(app.get_route_mirror(), Screen::Receive.discriminant());
    }

    /// A reopen in the middle of the scan lands on Home, as before: no notice.
    #[test]
    fn a_reopen_shows_none() {
        let (app, vm) = app_on_home();
        vm.lock()
            .expect("vm lock")
            .home_mut()
            .set_scan_state(Some(ScanState::Initial));
        for left in [700_000, 650_000] {
            scanning(&vm, left);
            assert!(!up(&app));
        }
    }

    /// The lock screen hides it and keeps its focus; the unlock brings it back.
    #[test]
    fn a_lock_hides_it() {
        let (app, vm) = imported(700_000);
        {
            let mut v = vm.lock().expect("vm lock");
            v.lock_pressed();
            let _ = v.pump_results();
            assert_eq!(v.route(), Screen::Lock);
            v.start();
        }
        settle();
        assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
        assert!(!up(&app) && !app.get_scan_notice_ok_focused());
        press_key(app.as_ref(), Key::Escape);
        scanning(&vm, 690_000);
        assert!(!up(&app), "not over the lock screen");
        crate::support::route_to(&vm, Screen::Home);
        settle();
        assert!(up(&app), "Escape on the lock screen closed nothing");
        assert!(app.get_scan_notice_ok_focused());
    }

    /// It talks about a running scan: it goes when that is over, or paused.
    #[test]
    fn it_goes_with_the_scan() {
        let (app, vm) = imported(700_000);
        vm.lock()
            .expect("vm lock")
            .home_mut()
            .set_scan_state(Some(ScanState::Settled));
        feed_in(&vm, SyncPhase::SteadyState, TIP, ScanContext::default());
        assert!(!up(&app));

        // Settled before Home came: nothing to say.
        let (app, vm) = app_on_home();
        feed_in(&vm, SyncPhase::SteadyState, TIP, ScanContext::default());
        to_home(&vm, AppVm::finish_import);
        scanning(&vm, 400_000);
        assert!(!up(&app));
    }

    #[test]
    fn it_fits_the_smallest_window() {
        let (app, _vm) = imported(700_000);
        for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
            app.window()
                .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                    width: w,
                    height: h,
                }));
            settle();
            let text = |label| {
                ElementHandle::find_by_accessible_label(app.as_ref(), label)
                    .next()
                    .expect("shown")
            };
            let mut below = 0.0;
            for e in [text(TITLE), text(TEXT), ok(&app)] {
                let (p, z) = (e.absolute_position(), e.size());
                assert!(p.x >= 0.0 && p.x + z.width <= w, "{w}x{h}: {p:?} {z:?}");
                assert!(p.y >= below && p.y + z.height <= h, "{w}x{h}: {p:?} {z:?}");
                below = p.y + z.height;
            }
        }
    }
}

/// P6-X159 (the owner, 12-01): while the wallet's first scan runs, Home's
/// Send is greyed — a `KitOffButton` that cannot be pressed — and its hover
/// (or keyboard focus) says why in a tip; with the scan through the same
/// button opens Send again, and Send and Receive keep their sizes in both
/// states. Node-less: the seam stands in for Core's process-wide flag and
/// the 200 ms tick (`on_auto_lock_tick`) reads it, like ui_assets' X153 test.
mod p6_x159_first_scan_send {
    use super::*;
    use crate::support::input::click_disabled;

    // Core's own sentence (messages::FIRST_SCAN_PENDING, P6-X77-f1) — the
    // send.rs test pins the constant to Core's words, so no new text here.
    const SAY: &str = "The wallet is still syncing. You can send once it is synced.";

    /// The seam + the tick that reads it (the ui_assets pattern), then the
    /// window settles.
    fn scan(vm: &Rc<Mutex<AppVm>>, first: bool) {
        let mut v = vm.lock().expect("vm lock");
        v.set_first_scan_seam(Some(first));
        v.on_auto_lock_tick();
        drop(v);
        for _ in 0..4 {
            slint::platform::update_timers_and_animations();
        }
    }

    /// The hover zone (content-info): the Tab stop the greyed button is not;
    /// its accessible label is the sentence.
    fn zone(app: &Rc<rl_gui::App>) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(app.as_ref(), SAY)
            .find(|e| e.accessible_role() == Some(AccessibleRole::ContentInfo))
    }

    /// The tip box (text): shown while the pointer or the keyboard is on the
    /// greyed button.
    fn tip(app: &Rc<rl_gui::App>) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(app.as_ref(), SAY)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Text))
    }

    fn send_button(app: &Rc<rl_gui::App>) -> ElementHandle {
        ElementHandle::find_by_accessible_label(app.as_ref(), "Send")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("the Send button"))
    }

    #[test]
    fn home_send_is_greyed_and_says_why_while_the_first_scan_runs() {
        let (app, vm) = app_on_home();
        assert!(
            send_button(&app).accessible_enabled().unwrap_or(false),
            "on before"
        );
        assert!(zone(&app).is_none(), "no hover zone without a reason");

        scan(&vm, true);

        // Greyed: the button takes no click and reports disabled.
        assert!(
            !send_button(&app).accessible_enabled().unwrap_or(true),
            "Send is greyed"
        );
        // Its hover zone carries the sentence as its accessible label.
        assert!(zone(&app).is_some(), "the hover zone carries the sentence");

        // Hovering it shows the tip (the 300 ms delay through the mock clock).
        let (at, size) = (
            send_button(&app).absolute_position(),
            send_button(&app).size(),
        );
        app.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(
                at.x + size.width / 2.0,
                at.y + size.height / 2.0,
            ),
        });
        for _ in 0..4 {
            mock_elapsed_time(Duration::from_millis(200));
        }
        assert!(tip(&app).is_some(), "the hover shows the tip");

        // Keyboard focus says the same (the zone is the Tab stop — the
        // home_balance_tips_follow_the_keyboard pattern; only this tip carries
        // the sentence, so the Tab loop stops at the right stop).
        app.window().dispatch_event(WindowEvent::PointerExited);
        mock_elapsed_time(Duration::from_millis(310));
        assert!(tip(&app).is_none(), "the pointer left: the tip goes");
        for _ in 0..40 {
            press_key(app.as_ref(), Key::Tab);
            mock_elapsed_time(Duration::from_millis(310));
            if tip(&app).is_some() {
                break;
            }
        }
        assert!(tip(&app).is_some(), "the keyboard focus shows the tip too");

        // Pressing the greyed button does nothing: Home stays.
        click_disabled(app.as_ref(), &send_button(&app));
        for _ in 0..4 {
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(
            app.get_route_mirror(),
            Screen::Home.discriminant(),
            "still Home"
        );
        assert_eq!(vm.lock().expect("vm lock").route(), Screen::Home);
    }

    #[test]
    fn home_send_opens_send_again_once_the_first_scan_is_through() {
        let (app, vm) = app_on_home();
        scan(&vm, true);
        assert!(
            !send_button(&app).accessible_enabled().unwrap_or(true),
            "greyed while the scan runs"
        );

        scan(&vm, false);

        assert!(
            send_button(&app).accessible_enabled().unwrap_or(false),
            "Send is back"
        );
        assert!(zone(&app).is_none(), "no hover zone without a reason");
        assert!(tip(&app).is_none(), "no tip");

        // And pressing it opens Send (the X153 page keeps its own greyed
        // Next until the same flag clears it).
        send_button(&app).mock_single_click(PointerEventButton::Left);
        for _ in 0..4 {
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(
            app.get_route_mirror(),
            Screen::Send.discriminant(),
            "Send opens"
        );
        assert_eq!(vm.lock().expect("vm lock").route(), Screen::Send);
    }

    #[test]
    fn home_send_and_receive_keep_their_sizes_in_both_states() {
        for first in [true, false] {
            let (app, vm) = app_on_home();
            scan(&vm, first);
            for (w, h) in [(480.0_f32, 360.0_f32), (1024.0_f32, 700.0_f32)] {
                app.window()
                    .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                        width: w,
                        height: h,
                    }));
                for _ in 0..8 {
                    slint::platform::update_timers_and_animations();
                }
                let at = |id: &str| {
                    let e = ElementHandle::find_by_element_id(app.as_ref(), id)
                        .next()
                        .unwrap_or_else(|| panic!("{w}x{h} first={first}: {id} renders"));
                    (e.absolute_position(), e.size())
                };
                let (sp, ss) = at("HomeScreen::send-btn");
                let (rp, rs) = at("HomeScreen::receive-btn");
                assert!(
                    (ss.width - rs.width).abs() < 0.5,
                    "{w}x{h} first={first}: the same width ({:.1} vs {:.1})",
                    ss.width,
                    rs.width
                );
                assert!(
                    (ss.height - rs.height).abs() < 0.5,
                    "{w}x{h} first={first}: the same height"
                );
                assert!(
                    (sp.y - rp.y).abs() < 0.5,
                    "{w}x{h} first={first}: the same row"
                );
                // Both stay inside the page column, at its padding (Theme.s4).
                let (cp, cs) = at("HomeScreen::page-col");
                let pad = 16.0;
                for (name, p, s) in [("send", sp, ss), ("receive", rp, rs)] {
                    assert!(
                        p.x >= cp.x + pad - 0.5 && p.x + s.width <= cp.x + cs.width - pad + 0.5,
                        "{w}x{h} first={first}: {name} inside the column: {p:?} {s:?} col {cp:?} {cs:?}"
                    );
                }
            }
        }
    }
}
