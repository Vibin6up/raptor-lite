//! Navigation UI tests (P5-FX-002a, Fable 002 D9): the welcome screen is
//! the wallet-less entry, the left rail (or the narrow-window menu panel)
//! reaches every main screen and resets the stack to `[Home]` / `[Home, X]`,
//! Home's "See all" opens Activity, and the Settings root links to
//! Network / Security / About.
//!
//! Node-less: the app boots the same way `bootstrap` does (a fresh `App`
//! with a wired `AppVm`, first route as the wallet's state dictates — the
//! tests pass the root explicitly) and EVERY navigation is an accessible
//! click on a rendered element — no `vm.navigate`.
//!
//! Escape goes through the window key event (the same path as
//! tests/ui_router.rs). Each test owns its platform (thread-local
//! `init_no_event_loop`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Txid;
use rl_core::api::{TxStatus, TxSummary};
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// One event-loop pass so queued `changed` handlers and the router mirror
/// settle (mock_single_click pumps its own pass; size changes do not).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// A fresh app + VM rooted at `initial` with the window at `(w, h)` LOGICAL
/// px — the same boot `bootstrap` performs (fresh `App`, VM start =
/// sync_all, `vm::wire`), with the explicit size the rail's 720 px
/// breakpoint is tested against.
fn setup_at(initial: Screen, w: u32, h: u32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w as f32,
            height: h as f32,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips in these tests
        initial,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        initial.discriminant(),
        "root settled"
    );
    (app, vm)
}

/// The element labelled `label` with role `role` (the kit components and
/// the rail label their gesture items; the role disambiguates a row from a
/// same-labelled screen title Text).
fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

fn escape(app: &Rc<rl_gui::App>) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
}

// ── Item 3: from Home, every main screen is reachable and Escape returns ─

#[test]
fn rail_reaches_every_main_screen_and_escape_returns_home() {
    // 1024 px wide: above the 720 px breakpoint — the rail is in-flow.
    let (app, _vm) = setup_at(Screen::Home, 1024, 700);
    let routes = [
        Screen::Activity,
        Screen::Assets,
        Screen::Futures,
        Screen::AddressBook,
        Screen::Settings,
        Screen::Home,
    ];
    for s in routes {
        let label = match s {
            Screen::Activity => "Activity",
            Screen::Assets => "Assets",
            Screen::Futures => "Futures",
            Screen::AddressBook => "Address book",
            Screen::Settings => "Settings",
            Screen::Home => "Home",
            _ => unreachable!("main screen"),
        };
        // A rail pick: the stack resets to [Home, s] (or [Home]).
        by_label(app.as_ref(), label, AccessibleRole::ListItem)
            .mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(app.get_route_mirror(), s.discriminant(), "{s:?} via rail");
        if s == Screen::Home {
            assert!(!app.get_can_go_back_mirror(), "Home is the root");
        } else {
            assert!(app.get_can_go_back_mirror(), "{s:?}: one step from Home");
            // Escape returns Home (a pick never leaves a deeper stack).
            escape(&app);
            pump();
            assert_eq!(
                app.get_route_mirror(),
                Screen::Home.discriminant(),
                "{s:?}: Escape goes Home"
            );
        }
    }
}

#[test]
fn rail_pick_never_leaves_a_deeper_stack() {
    // Home → Send (a task screen — the rail is off there) → Escape back
    // Home → rail Activity → rail Settings: the stack is [Home, Settings],
    // never [Home, Send, Activity, Settings]; Escape goes straight Home.
    let (app, _vm) = setup_at(Screen::Home, 1024, 700);
    by_label(app.as_ref(), "Send", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Send.discriminant());
    // Send is a task screen: no rail, no menu button (item 2).
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Menu")
            .next()
            .is_none(),
        "no menu button on a task screen"
    );
    escape(&app);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());

    by_label(app.as_ref(), "Activity", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Activity.discriminant());
    by_label(app.as_ref(), "Settings", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    // One step from Home — the Send under it is gone.
    assert!(app.get_can_go_back_mirror());
    escape(&app);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "Escape unwinds the pick, not the old stack"
    );
}

#[test]
fn see_all_opens_activity_and_escape_returns() {
    // Home's "Recent activity" section carries the See-all link (item 3):
    // forward navigation to the full Activity screen. P6-UI2c hides the
    // link while there are no rows (the empty Home has nothing to see all
    // of), so seed one row first — the same `TxChanged` flush the screen
    // refreshes on (ui_home's recent-rows test).
    let (app, vm) = setup_at(Screen::Home, 1024, 700);
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        txs: vec![TxSummary {
            txid: Txid::of(&[1]),
            height: Some(100),
            timestamp: 300,
            status: TxStatus::Final,
            net_sats: 10,
            label: None,
            instant_locked: false,
        }],
        ..Default::default()
    });
    pump();
    by_label(app.as_ref(), "See all", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Activity.discriminant());
    assert!(app.get_can_go_back_mirror());
    escape(&app);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
}

// ── Item 1: the welcome screen opens the three flows ─────────────────────

#[test]
fn welcome_screen_opens_create_restore_import() {
    // A wallet-less start routes to the welcome screen (bootstrap's first
    // route) — its three choices are forward navigation; Escape pops back.
    let (app, _vm) = setup_at(Screen::OnboardingWelcome, 1024, 700);
    let choices: [(&str, Screen); 3] = [
        ("Create a new wallet", Screen::OnboardingCreate),
        ("Restore from words", Screen::OnboardingRestore),
        ("Import a private key", Screen::OnboardingImport),
    ];
    for (label, screen) in choices {
        by_label(app.as_ref(), label, AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(app.get_route_mirror(), screen.discriminant(), "{label}");
        assert!(
            app.get_can_go_back_mirror(),
            "{screen:?}: under the welcome"
        );
        escape(&app);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingWelcome.discriminant(),
            "{screen:?}: Escape back to the welcome screen"
        );
    }
}

// ── Item 4: the Settings root links to its three pages ────────────────────

#[test]
fn settings_root_links_to_network_security_about() {
    let (app, _vm) = setup_at(Screen::Settings, 1024, 900);
    let pages: [(&str, Screen); 3] = [
        ("Network and peers", Screen::SettingsNetwork),
        ("Security", Screen::SettingsSecurity),
        ("About", Screen::About),
    ];
    for (label, screen) in pages {
        by_label(app.as_ref(), label, AccessibleRole::ListItem)
            .mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(app.get_route_mirror(), screen.discriminant(), "{label}");
        assert!(app.get_can_go_back_mirror(), "{screen:?}: under the root");
        escape(&app);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Settings.discriminant(),
            "{label}: Escape back to the settings root"
        );
    }
}

// ── Item 2: below 720 px the menu button opens the same list ──────────────

#[test]
fn narrow_window_menu_button_opens_the_same_list() {
    // 480×360 is the supported minimum size: below the breakpoint the rail
    // is gone, the top bar's menu button opens the six-row list as a panel.
    let (app, _vm) = setup_at(Screen::Home, 480, 360);
    // The panel is closed at start: the menu button is the only "Menu".
    assert!(!app.global::<rl_gui::Nav>().get_open());
    by_label(app.as_ref(), "Menu", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert!(app.global::<rl_gui::Nav>().get_open(), "the panel opened");

    // The same six rows the in-flow rail shows — pick Assets.
    by_label(app.as_ref(), "Assets", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Assets.discriminant());
    assert!(
        !app.global::<rl_gui::Nav>().get_open(),
        "the pick closed the panel"
    );
    // Escape returns Home.
    escape(&app);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());

    // Re-open and close through the scrim (its "Close menu" tap).
    by_label(app.as_ref(), "Menu", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert!(app.global::<rl_gui::Nav>().get_open());
    by_label(app.as_ref(), "Close menu", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert!(
        !app.global::<rl_gui::Nav>().get_open(),
        "the scrim closed it"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "a scrim tap navigates nowhere"
    );
}

// ── P6-UI2a: the page-header Back control on the task screens ────────────

#[test]
fn back_on_send_and_receive_lands_where_escape_does() {
    // Send and Receive are task screens (no rail, no menu button — only
    // Escape leaves them): the page header's Back control shows while there
    // is a back step, and a click on it lands EXACTLY where the window's
    // Escape key does — one handler, one path (Nav.back → the same escape
    // as the Escape key).
    let (app, _vm) = setup_at(Screen::Home, 1024, 700);
    for label in ["Send", "Receive"] {
        by_label(app.as_ref(), label, AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        pump();
        // A task screen one step from the root: the header's Back shows
        // (the Nav global mirrors the router's can-go-back in sync_all).
        assert!(app.get_can_go_back_mirror(), "{label}: one step from Home");
        assert!(
            app.global::<rl_gui::Nav>().get_can_go_back(),
            "{label}: the Nav mirror is set"
        );
        by_label(app.as_ref(), "Back", AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Home.discriminant(),
            "{label}: Back goes Home, where Escape goes"
        );
        assert!(!app.get_can_go_back_mirror(), "{label}: back at the root");
        assert!(
            !app.global::<rl_gui::Nav>().get_can_go_back(),
            "{label}: the Nav mirror clears"
        );
        // The same step via Escape lands identically — and at the root the
        // control is gone (there is nothing to go back to).
        by_label(app.as_ref(), label, AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        pump();
        escape(&app);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Home.discriminant(),
            "{label}: Escape goes the same place"
        );
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), "Back")
                .next()
                .is_none(),
            "{label}: no Back control at the root"
        );
    }
}

// ── P6-UI2b: Back on the detail screens (KitPageHeader on both) ────────────

/// The KitPageHeader's Back on Transaction detail (row-tapped from Activity
/// — the header stands on all three of its columns, the loading one among
/// them) and on Asset detail (row-tapped from Assets) land exactly where
/// Escape lands: the screen they came from, one step.
#[test]
fn back_on_the_detail_screens_lands_where_escape_lands() {
    use rl_core::api::{AssetBalance, TxSummary};

    // ── Transaction detail: [Activity] → row tap → TxDetail ──
    let (app, vm) = setup_at(Screen::Activity, 1024, 700);
    vm.lock().expect("vm lock").apply_activity_page(
        None,
        &[TxSummary {
            txid: {
                let mut b = [0u8; 32];
                b[31] = 7;
                rl_core::Txid::from_stored(b)
            },
            status: rl_core::api::TxStatus::Confirmed,
            net_sats: 25_000_000,
            height: Some(100),
            timestamp: 1_700_000_000,
            label: None,
            instant_locked: false,
        }],
    );
    by_label(
        app.as_ref(),
        "Open transaction details",
        AccessibleRole::Button,
    )
    .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::TxDetail.discriminant(),
        "the row tap opens the tx detail"
    );

    // Back (the fetch is still in flight — the header is on the loading
    // column too): one step back to Activity.
    by_label(app.as_ref(), "Back", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Activity.discriminant(),
        "Back goes Activity, where the tap came from"
    );

    // The same step via Escape lands identically.
    by_label(
        app.as_ref(),
        "Open transaction details",
        AccessibleRole::Button,
    )
    .mock_single_click(PointerEventButton::Left);
    pump();
    escape(&app);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Activity.discriminant(),
        "Escape goes the same place"
    );

    // ── Asset detail: rail Assets → row tap → AssetDetail ──
    by_label(app.as_ref(), "Assets", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "the rail picks Assets"
    );
    let id = "a1b2"
        .chars()
        .chain(std::iter::repeat('0'))
        .take(64)
        .collect::<String>();
    vm.lock().expect("vm lock").apply_assets(
        vec![AssetBalance {
            asset_id: id.clone(),
            meta: None,
            balance: 12_000_000,
            unique_ids: Vec::new(),
        }],
        std::collections::HashMap::new(),
    );
    by_label(app.as_ref(), "Open asset details", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::AssetDetail.discriminant(),
        "the row tap opens the asset detail"
    );

    // Back: one step back to Assets.
    by_label(app.as_ref(), "Back", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "Back goes Assets, where the tap came from"
    );

    // The same step via Escape lands identically.
    by_label(app.as_ref(), "Open asset details", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    escape(&app);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Assets.discriminant(),
        "Escape goes the same place"
    );
}
