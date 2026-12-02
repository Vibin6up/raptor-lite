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
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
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
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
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
    // P6-X165: exactly three buttons, in this order; the four import-type
    // choices and the backup choice live on the chooser page now.
    let (app, _vm) = setup_at(Screen::OnboardingWelcome, 1024, 700);
    // P6-X165: exactly three buttons, in the owner's order (traversal order
    // is visual order; the language selector is a combobox, not a button).
    let order: Vec<String> = app
        .as_ref()
        .root_element()
        .query_descendants()
        .match_predicate(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .find_all()
        .iter()
        .map(|e| e.accessible_label().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        order,
        [
            "Create a new wallet",
            "Seed word restore",
            "Import a Key or Wallet"
        ],
        "the welcome shows exactly its three buttons, in the owner's order"
    );
    let choices: [(&str, Screen); 3] = [
        ("Create a new wallet", Screen::OnboardingCreate),
        ("Seed word restore", Screen::OnboardingRestore),
        ("Import a Key or Wallet", Screen::OnboardingImportChoose),
    ];
    for (label, screen) in choices {
        by_label(app.as_ref(), label, AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            screen.discriminant(),
            "{label} opens its screen"
        );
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
    // The old Welcome buttons are gone (they opened the import form / the
    // backup screen directly; the chooser page replaces them).
    for gone in [
        "Import a private key",
        "Import a dump file",
        "Restore from a Core wallet file",
        "Restore from a backup file",
    ] {
        assert_eq!(
            ElementHandle::find_by_accessible_label(app.as_ref(), gone).count(),
            0,
            "\"{gone}\" is no longer on the welcome screen"
        );
    }
}

/// P6-R14 F1, retargeted by P6-X165: the chooser's row starts a fresh form;
/// the same one again keeps what was typed.
#[test]
fn the_other_import_row_starts_its_own_form() {
    let (app, vm) = setup_at(Screen::OnboardingWelcome, 1024, 1200);
    let g = app.global::<rl_gui::OnboardingImport>();
    let pick = |label: &str| {
        by_label(app.as_ref(), label, AccessibleRole::ListItem)
            .mock_single_click(PointerEventButton::Left);
        pump();
    };
    let back = || {
        escape(&app);
        pump();
    };
    by_label(
        app.as_ref(),
        "Import a Key or Wallet",
        AccessibleRole::Button,
    )
    .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "the button opens the chooser"
    );
    pick("Dump file");
    by_label(app.as_ref(), "Wallet name", AccessibleRole::TextInput).set_accessible_value("main");
    // The dump path's only way in now: the dialog's answer (the field is
    // gone; its write into the global is the P6-X145 path).
    g.set_dump_path(slint::SharedString::from("/tmp/dump.txt"));
    pump();
    vm.lock().unwrap().onboarding_import_mut().mode_selected(0);
    back();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "Escape came back to the chooser"
    );
    pick("Dump file");
    assert_eq!(g.get_dump_path(), "/tmp/dump.txt");
    assert_eq!(g.get_mode_sel(), 0);
    back();
    pick("WIF");
    assert_eq!(g.get_mode_sel(), 1, "Fast again");
    assert_eq!(g.get_dump_path(), "");
    assert_eq!(g.get_name(), "main", "the name stays");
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

// ── P6-V10 (finding 016): the permanent top strip — Home and the lock ─────

/// The strip's lock button: "Lock wallet" while the VM says unlocked,
/// "Wallet locked" otherwise (a node-less VM never unlocked — the label
/// follows the VM's lock state, the shape too).
fn lock_button(app: &rl_gui::App) -> Option<ElementHandle> {
    ["Lock wallet", "Wallet locked"].iter().find_map(|l| {
        ElementHandle::find_by_accessible_label(app, l)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
    })
}

/// The strip's Home button (the rail's "Home" row is a list item, Home's
/// page title a text: the role picks the button).
fn home_button(app: &rl_gui::App) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, "Home")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
}

/// Finding 016's rule, from every one of the 21 routes, at the design size
/// and at the 480x360 minimum: the strip (Home + lock) is hidden on the lock
/// screen and during onboarding (no wallet / locked), Home is hidden on Home
/// itself (never clickable-and-inert), and every other route shows both.
#[test]
fn top_strip_presence_follows_the_route_rule() {
    for (w, h) in [(1024, 700), (480, 360)] {
        for d in 0..=20 {
            let s = Screen::from_discriminant(d).expect("a route");
            let strip = !matches!(
                s,
                Screen::Lock
                    | Screen::OnboardingCreate
                    | Screen::OnboardingRestore
                    | Screen::OnboardingImport
                    | Screen::OnboardingServices
                    | Screen::OnboardingWelcome
            );
            // One thread per app: the testing platform is thread-local and
            // `init_no_event_loop` runs once per thread.
            std::thread::spawn(move || {
                let (app, _vm) = setup_at(s, w, h);
                pump();
                assert_eq!(
                    lock_button(app.as_ref()).is_some(),
                    strip,
                    "{s:?} at {w}x{h}: the lock button shows iff the strip does"
                );
                assert_eq!(
                    home_button(app.as_ref()).is_some(),
                    strip && s != Screen::Home,
                    "{s:?} at {w}x{h}: Home shows on the strip, never on Home itself"
                );
            })
            .join()
            .expect("the route check");
        }
    }
}

/// A Home press lands on Home with no back step (the rail's stack reset —
/// Back never returns into a half-filled form), from a task screen (Send,
/// the form keeps its text), a detail screen two steps deep and a settings
/// page.
#[test]
fn home_button_lands_on_home_with_no_back_step() {
    let (app, vm) = setup_at(Screen::Home, 1024, 700);
    // Send (a task screen: no rail, no menu — the strip still has Home).
    by_label(app.as_ref(), "Send", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Send.discriminant());
    home_button(app.as_ref())
        .expect("Home on Send")
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(!app.get_can_go_back_mirror(), "Home is the root again");
    assert!(home_button(app.as_ref()).is_none(), "no Home on Home");

    // Settings → Security (two steps deep) → Home.
    by_label(app.as_ref(), "Settings", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    by_label(app.as_ref(), "Security", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant()
    );
    home_button(app.as_ref())
        .expect("Home on Security")
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(!app.get_can_go_back_mirror());
    assert_eq!(vm.lock().expect("vm lock").route_depth(), 1, "[Home]");
}

/// The keyboard path: Tab reaches the strip's Home button (a tab stop with
/// the visible focus ring) and Return activates it.
#[test]
fn home_button_is_a_tab_stop_and_return_activates_it() {
    let (app, _vm) = setup_at(Screen::Home, 1024, 700);
    by_label(app.as_ref(), "Send", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Send.discriminant());
    let mut reached = false;
    for _ in 0..60 {
        app.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Tab.into(),
        });
        pump();
        if app.get_strip_home_focused() {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches the Home button");
    assert!(
        app.get_strip_home_ring_shown(),
        "keyboard focus draws the ring"
    );
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(!app.get_can_go_back_mirror());
}

/// The lock button while the VM says LOCKED (a node-less VM never
/// unlocked): a press brings the lock screen up (it never leaves a locked
/// wallet's app showing) — the strip is gone there.
#[test]
fn lock_button_while_locked_shows_the_lock_screen() {
    let (app, _vm) = setup_at(Screen::Activity, 1024, 700);
    let b = lock_button(app.as_ref()).expect("the lock button");
    assert_eq!(
        b.accessible_label().as_deref(),
        Some("Wallet locked"),
        "a node-less VM is locked"
    );
    b.mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    assert!(
        lock_button(app.as_ref()).is_none(),
        "no strip on the lock screen"
    );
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
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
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
