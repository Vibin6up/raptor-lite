//! P6-A2h (Fable 022 item 4): dirty-flag syncs. `sync_all` writes a
//! section's global only when its source changed (its dirty flag) or its
//! screen is entered. The counter test: an UNRELATED result (a tip
//! advance — it feeds Home / Activity / TxDetail / Futures / Settings and
//! no onboarding section) must write NOTHING to the onboarding globals.
//!
//! The test runs the same `sync_all` pass trigger (`show_lock`) twice —
//! once with no result pending, once with the tip flush pending — and
//! asserts the onboarding counters move identically (the trigger's own
//! P5-FX-014 secret wipe), while the sections the result fed gain exactly
//! one write in the second phase. Node-less: the VM is driven through its
//! public pump paths exactly like the command thread does.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::init_no_event_loop;
use rl_core::BlockHash;
use rl_core::api::Balances;
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;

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

/// The app on `first` with the VM wired (node-less: no `Core`).
fn app_on(first: Screen) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        first,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    (app, vm)
}

#[test]
fn unrelated_result_writes_nothing_to_the_onboarding_globals() {
    let (_app, vm) = app_on(Screen::Activity);
    let s0 = vm.lock().expect("vm lock").section_writes();

    // Phase A (control): the pass trigger alone — `show_lock` enters the
    // Lock screen and wipes the onboarding secrets (P5-FX-014), so it
    // writes exactly: the entered Lock section plus the three wiped
    // onboarding sections. Nothing else.
    vm.lock().expect("vm lock").show_lock();
    let s1 = vm.lock().expect("vm lock").section_writes();
    assert_eq!(s1.lock, s0.lock + 1, "entering Lock writes its global");
    assert_eq!(
        s1.onboarding_create,
        s0.onboarding_create + 1,
        "secret wipe"
    );
    assert_eq!(
        s1.onboarding_restore,
        s0.onboarding_restore + 1,
        "secret wipe"
    );
    assert_eq!(
        s1.onboarding_import,
        s0.onboarding_import + 1,
        "secret wipe"
    );
    assert_eq!(
        s1.onboarding_services, s0.onboarding_services,
        "not fed, not wiped"
    );
    assert_eq!(s1.home, s0.home);
    assert_eq!(s1.activity, s0.activity);
    assert_eq!(s1.tx_detail, s0.tx_detail);
    assert_eq!(s1.futures, s0.futures);
    assert_eq!(s1.settings, s0.settings);
    assert_eq!(s1.receive, s0.receive);
    assert_eq!(s1.address_book, s0.address_book);
    assert_eq!(s1.assets, s0.assets);
    assert_eq!(s1.toast, s0.toast);

    // Phase B: the same trigger with an UNRELATED result pending — a tip
    // advance, which feeds Home / Activity / TxDetail / Futures /
    // Settings and no onboarding section.
    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    vm.lock().expect("vm lock").show_lock();
    let s2 = vm.lock().expect("vm lock").section_writes();

    // The onboarding globals move EXACTLY as the control phase did — the
    // trigger's secret wipe alone. Had the result dirtied them, they
    // could only write more, never the same.
    assert_eq!(s2.onboarding_create, s1.onboarding_create + 1);
    assert_eq!(s2.onboarding_restore, s1.onboarding_restore + 1);
    assert_eq!(s2.onboarding_import, s1.onboarding_import + 1);
    assert_eq!(s2.onboarding_services, s1.onboarding_services);

    // The sections the result DID feed each gained exactly one write
    // (dirty flags are consumed by the pass).
    assert_eq!(s2.home, s1.home + 1, "home was fed by the tip flush");
    assert_eq!(s2.activity, s1.activity + 1, "activity was fed by the tip");
    assert_eq!(
        s2.tx_detail,
        s1.tx_detail + 1,
        "tx_detail was fed by the tip"
    );
    assert_eq!(s2.futures, s1.futures + 1, "futures was fed by the tip");
    assert_eq!(
        s2.settings,
        s1.settings + 1,
        "settings was fed by the flush"
    );

    // Everything else: untouched in both phases.
    assert_eq!(s2.lock, s1.lock + 1, "the entered screen still writes once");
    assert_eq!(s2.receive, s1.receive);
    assert_eq!(s2.address_book, s1.address_book);
    assert_eq!(s2.assets, s1.assets);
    assert_eq!(s2.toast, s1.toast);
}

fn balance_flush(confirmed_sats: u64) -> UiFlush {
    UiFlush {
        balances: Some(Balances {
            confirmed_sats,
            unconfirmed_sats: 0,
            future_locked_sats: 0,
        }),
        ..Default::default()
    }
}

/// P6-FSHOTS-F1a: a wallet flush on another screen asks for no assets fetch
/// (the Assets screens refetch on entry anyway).
#[test]
fn a_wallet_flush_elsewhere_asks_for_no_assets_fetch() {
    let (_app, vm) = app_on(Screen::Activity);
    let n0 = vm.lock().expect("vm lock").assets_refreshes();
    vm.lock()
        .expect("vm lock")
        .handle_flush(&balance_flush(1_000));
    assert_eq!(
        vm.lock().expect("vm lock").assets_refreshes(),
        n0,
        "Activity shown: no assets fetch"
    );
}

/// P6-FSHOTS-F1a: the Assets screens fetched on entry only, so an asset
/// booked while one was open never showed until the user left and came back
/// (P6-FSHOTS-F1's asset scenes: "rows now: []"). A wallet flush (a tx or a
/// balance) now refetches while Assets or AssetDetail is shown; a tip-only
/// flush asks for nothing.
#[test]
fn a_wallet_flush_refetches_the_open_assets_screen() {
    let (_app, vm) = app_on(Screen::Assets);
    let asked = |vm: &Mutex<AppVm>| vm.lock().expect("vm lock").assets_refreshes();
    let n0 = asked(&vm);

    vm.lock().expect("vm lock").handle_flush(&tip_flush(2_000));
    assert_eq!(asked(&vm), n0, "a tip-only flush: no refetch");

    vm.lock()
        .expect("vm lock")
        .handle_flush(&balance_flush(2_000));
    assert_eq!(asked(&vm), n0 + 1, "a wallet flush on Assets: one refetch");

    vm.lock()
        .expect("vm lock")
        .open_asset_detail(format!("{:0<64}", "ab"));
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::AssetDetail);
    assert_eq!(asked(&vm), n0 + 1, "opening the detail fetches nothing");

    vm.lock()
        .expect("vm lock")
        .handle_flush(&balance_flush(3_000));
    assert_eq!(
        asked(&vm),
        n0 + 2,
        "a wallet flush on AssetDetail: one refetch"
    );
}
