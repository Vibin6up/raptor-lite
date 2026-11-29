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
        "Syncing 62 %",
        "624 of 1000 is 62 %"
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
        "Syncing 80 %",
        "the resumed scan's real progress is back"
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
                let item_x = if id == "AvailableCard::amount-t" {
                    spot.absolute_position().x
                } else {
                    zp.x
                };
                let want_x = item_x.min(w - 8.0 - ts.width);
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

    // Back from sleep, well behind: Syncing with the real percentage.
    vm.lock()
        .expect("vm lock")
        .handle_flush(&round(SyncPhase::Scanning, 729_409, 1_458_818));
    assert_eq!(home().get_sync_text().as_str(), "Syncing 50 %");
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
    assert_eq!(
        home().get_scan_note_text().as_str(),
        "Still scanning. This balance is not final yet."
    );
    assert!(
        home().get_scan_progress_text().is_empty(),
        "no progress words on Home while the first scan runs"
    );

    // Unsettled re-check: the note + "Checking for spent coins, X of Y"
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
    assert_eq!(
        home().get_scan_note_text().as_str(),
        "Still scanning. This balance is not final yet."
    );
    assert_eq!(
        home().get_scan_progress_text().as_str(),
        "Checking for spent coins, 12,345 of 31,000,000"
    );
    // The REAL Home renders both lines (the screen binds the global).
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Still scanning. This balance is not final yet."
        )
        .next()
        .is_some(),
        "the real Home renders the note"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Checking for spent coins, 12,345 of 31,000,000"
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

/// P6-X69c (card test): the note and the worst-case words (a long-history
/// re-check) fit the window at 1024x700 and at the 480x360 minimum — both
/// lines sit in the FIXED section above the rows Flickable, so at the
/// minimum size the PAGE scrolls (P6-MT1b) and the lines render in full:
/// their boxes stay inside the window, below the balance card, nothing
/// clipped.
#[test]
fn home_scan_note_and_words_fit_at_1024_and_480() {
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
            "Checking for spent coins, 99,999,999 of 999,999,999",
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
