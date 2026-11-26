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

//!
//! P6-V41b (finding 069 items 1, 2, 7): an event batch syncs only the
//! screen that is shown — the hidden sections stay dirty and sync when
//! their screen is entered (through the real rail / button here); a
//! settings load that keeps failing backs off in pump passes; the restore
//! screen's month list is built once.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::Balances;
use rl_core::{BlockHash, Chain};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, SendVm};
use rl_gui::vm::{self, AppVm};
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, Model};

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

    // The sections the result DID feed stay marked but write nothing while
    // Lock is shown (P6-V41b, finding 069 item 1: a hidden wallet screen is
    // written by the pass that enters it, not by every pass).
    assert_eq!(s2.home, s1.home, "hidden Home waits for its entry");
    assert_eq!(s2.activity, s1.activity, "hidden Activity waits");
    assert_eq!(s2.tx_detail, s1.tx_detail, "hidden TxDetail waits");
    assert_eq!(s2.futures, s1.futures, "hidden Futures waits");
    assert_eq!(s2.settings, s1.settings, "hidden Settings waits");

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
            maturing_sats: 0,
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

// ── P6-V41b (finding 069) ───────────────────────────────────────────────

/// The app on `first` at 1024 x `height` logical px (the rail is in-flow
/// above 720 px), the VM started and wired — the `ui_nav` boot.
fn app_sized(first: Screen, height: f32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips here
        first,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    (app, vm)
}

/// A real click on the rendered element labelled `label` with `role`, then
/// one event-loop pass (the VM lock must not be held: the callback takes it).
fn click(app: &rl_gui::App, label: &str, role: AccessibleRole) {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled {label:?} renders"))
        .mock_single_click(PointerEventButton::Left);
    mock_elapsed_time(Duration::from_millis(10));
}

/// Item 1: N tick bodies (a balance + tip batch, then the 200 ms tick's
/// pump) while Settings is shown do NO Home or Send form work and write no
/// other hidden screen; entering Home through the rail syncs it once with
/// the latest balance, and the Home "Send" button shows the form synced
/// once with the latest spendable amount.
#[test]
fn batches_on_another_screen_sync_home_and_send_only_on_entry() {
    let (app, vm) = app_sized(Screen::Home, 700.0);
    let send_vm = Arc::new(Mutex::new(SendVm::new(Chain::Regtest)));
    vm.lock().expect("vm lock").set_send_vm(send_vm.clone());
    send::wire(&app, &send_vm);

    click(&app, "Settings", AccessibleRole::ListItem);
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Settings);
    let shown0 = app.global::<rl_gui::Home>().get_available_text();
    let (h0, s0, w0) = {
        let v = vm.lock().expect("vm lock");
        (v.home_syncs(), v.send_syncs(), v.section_writes())
    };

    const N: u64 = 50;
    for i in 1..=N {
        let mut f = balance_flush(i * 100_000_000);
        f.tip = tip_flush(2_000 + i as u32).tip;
        let mut v = vm.lock().expect("vm lock");
        v.handle_flush(&f);
        v.on_auto_lock_tick();
    }
    let (h1, s1, w1) = {
        let v = vm.lock().expect("vm lock");
        (v.home_syncs(), v.send_syncs(), v.section_writes())
    };
    // The soft work counter (finding 069's measurement), before vs after.
    eprintln!(
        "P6-V41b work: {N} batches on Settings -> {} Home writes, {} Send syncs, \
         {} Activity / {} TxDetail / {} Futures writes",
        h1 - h0,
        s1 - s0,
        w1.activity - w0.activity,
        w1.tx_detail - w0.tx_detail,
        w1.futures - w0.futures,
    );
    assert_eq!(h1, h0, "no Home write while Settings is shown");
    assert_eq!(s1, s0, "no Send form sync while Settings is shown");
    assert_eq!(w1.activity, w0.activity, "hidden Activity: no write");
    assert_eq!(w1.tx_detail, w0.tx_detail, "hidden TxDetail: no write");
    assert_eq!(w1.futures, w0.futures, "hidden Futures: no write");
    assert_eq!(
        app.global::<rl_gui::Home>().get_available_text(),
        shown0,
        "the hidden Home global was not touched"
    );

    // Entering Home (the rail): one write, and it shows the LATEST balance.
    click(&app, "Home", AccessibleRole::ListItem);
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Home);
    let h2 = vm.lock().expect("vm lock").home_syncs();
    assert_eq!(h2, h1 + 1, "entering Home syncs it once");
    assert!(
        (crate::support::home_rtm(&app) - N as f64).abs() < 1e-9,
        "Home shows the latest balance: {:?}",
        app.global::<rl_gui::Home>().get_available_text()
    );

    // Showing the Send form (Home's Send button): one sync, latest amount.
    let s2 = vm.lock().expect("vm lock").send_syncs();
    click(&app, "Send", AccessibleRole::Button);
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Send);
    assert_eq!(
        vm.lock().expect("vm lock").send_syncs(),
        s2 + 1,
        "showing the Send form syncs it once"
    );
    let want = send_vm.lock().expect("send vm").spendable_text();
    assert!(want.starts_with("50"), "{want}");
    assert_eq!(
        app.global::<rl_gui::SendForm>()
            .get_spendable_text()
            .as_str(),
        want,
        "the form shows the latest spendable amount"
    );
}

/// Pump `n` ticks (the 200 ms tick's results pass) and return how many
/// `Core::settings` loads went out meanwhile.
fn loads_over(vm: &Mutex<AppVm>, n: u32) -> u64 {
    let n0 = vm.lock().expect("vm lock").settings_loads();
    for _ in 0..n {
        let _ = vm.lock().expect("vm lock").pump_results();
    }
    vm.lock().expect("vm lock").settings_loads() - n0
}

/// Item 2: with no Core every settings load fails (`NotStarted`, like a
/// missing wallet). On the Settings screen (entered through the rail) the
/// autoload backs off in pump passes: a handful of loads over 100 ticks —
/// still retrying, never one per tick.
#[test]
fn a_failing_settings_load_backs_off_on_the_settings_screen() {
    let (app, vm) = app_sized(Screen::Home, 700.0);
    click(&app, "Settings", AccessibleRole::ListItem);
    let n = loads_over(&vm, 100);
    eprintln!("P6-V41b work: Settings, failing load -> {n} loads in 100 ticks");
    assert!((2..=8).contains(&n), "{n} loads in 100 ticks");
}

/// Item 2, the onboarding services screen's autoload: the same back-off.
#[test]
fn a_failing_settings_load_backs_off_on_the_services_screen() {
    let (_app, vm) = app_sized(Screen::OnboardingServices, 700.0);
    let n = loads_over(&vm, 100);
    eprintln!("P6-V41b work: services, failing load -> {n} loads in 100 ticks");
    assert!((2..=8).contains(&n), "{n} loads in 100 ticks");
}

/// Item 7: the restore screen's month list is constant for the month — it
/// is built once, not on every `sync_all` pass. Twelve typed password keys
/// (each edit runs a pass) leave the SAME model on the global.
#[test]
fn the_restore_month_list_is_built_once() {
    let (app, vm) = app_sized(Screen::OnboardingWelcome, 1000.0);
    click(&app, "Restore from words", AccessibleRole::Button);
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        Screen::OnboardingRestore
    );
    let g = app.global::<rl_gui::OnboardingRestore>();
    let months0 = g.get_months();
    assert!(months0.row_count() > 1, "the month list is shown");
    let b0 = vm.lock().expect("vm lock").restore_months_builds();

    let pw = ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field");
    crate::support::input::type_append(app.as_ref(), &pw, "Kp4!zW9#mQ2x");

    assert!(g.get_months() == months0, "the same model, never rebuilt");
    assert_eq!(
        vm.lock().expect("vm lock").restore_months_builds(),
        b0,
        "no rebuild over twelve passes"
    );
    assert_eq!(
        g.get_months().row_data(0).map(|s| s.to_string()),
        Some("I don't know".to_string())
    );
}
