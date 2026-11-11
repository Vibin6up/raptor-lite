//! Settings screens UI tests (P5-B3-1, PLAN §7.2): the settings root (the
//! fixed-list currency picker, explorer links, the light/dark/system theme)
//! and the network & peers screen (the read-only peers line, SOCKS5 with
//! validation, Electrum, save → gui.toml + `CoreHandle::restart` with
//! "Reconnecting…" from the first `Sync` event — Fable 043).
//!
//! Node-less: a `None` handle means the currency persist and the restart
//! have no core behind them — the tests assert the recorded state
//! (`AppVm::restart_config`) and the file round trips, the same way
//! tests/ui_home.rs feeds flushes without a `Core`. The services toggles
//! land in P5-B3-1b (onboarding's services VM is not on main yet).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{PeerSummary, SyncPhase, SyncProgress};
use rl_gui::config::{GuiConfig, Theme};
use rl_gui::events::UiFlush;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::PointerEventButton;

/// A temp data dir for `gui.toml` round trips (removed best-effort at the
/// end of each test).
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-settings-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// The app on `initial` with the VM wired and `cfg` seeded (node-less:
/// no `Core` handle). The window is set large so the whole form fits in
/// one viewport (the default test window clips below the fold, and the
/// test backend skips clipped elements when searching).
fn app_on(initial: Screen, cfg: GuiConfig) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        initial,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.apply_gui_config(cfg);
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), initial.discriminant());
    (app, vm)
}

/// The element labelled `label` with role `role`. The kit components
/// self-label their gesture items (a KitToggle's TouchArea is labelled by
/// its `label`, a KitField's TextInput likewise; the kit's label Texts are
/// `accessible-role: none`, so they never shadow the control) — so the test
/// addresses the control, not the screen instance.
fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

/// Pump one event-loop pass so the queued `changed` handlers run (1.18.1:
/// change callbacks are NOT invoked immediately — they are queued and run
/// in a later iteration; `mock_single_click` pumps that pass, but
/// `set_accessible_value` does not, so a headless type needs this).
fn pump() {
    mock_elapsed_time(std::time::Duration::from_millis(10));
}

#[test]
fn currency_picker_round_trips_and_theme_switches_at_once() {
    let dir = temp_dir("currency");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    let settings = || app.global::<rl_gui::Settings>();

    // The default: usd selected (the chip row shows it enabled), no error,
    // explorer links off, light theme (the `Theme` global is not dark).
    assert_eq!(settings().get_currency_choice(), 0);
    assert_eq!(settings().get_currency_error().as_str(), "");
    assert!(!settings().get_explorer_links());
    assert_eq!(settings().get_theme_choice(), 0);
    assert!(!app.global::<rl_gui::Theme>().get_dark());

    // Select cad (index 4): the mirror follows (node-less: applied locally;
    // the persist would run through Core::set_settings with a handle).
    app.global::<rl_gui::Settings>().invoke_select_currency(4);
    assert_eq!(settings().get_currency_choice(), 4, "cad selected");
    assert_eq!(settings().get_currency_error().as_str(), "");
    // Out-of-range: nothing changes (the UI never sends one).
    app.global::<rl_gui::Settings>().invoke_select_currency(99);
    assert_eq!(settings().get_currency_choice(), 4);

    // The theme switches at once (decision 2): dark flips the `Theme`
    // global; system resolves to light today (OS detection is post-v1).
    app.global::<rl_gui::Settings>().invoke_select_theme(1);
    assert_eq!(settings().get_theme_choice(), 1);
    assert!(
        app.global::<rl_gui::Theme>().get_dark(),
        "dark applies at once"
    );
    app.global::<rl_gui::Settings>().invoke_select_theme(2);
    assert_eq!(settings().get_theme_choice(), 2);
    assert!(
        !app.global::<rl_gui::Theme>().get_dark(),
        "system resolves light today"
    );

    // The theme round trips through gui.toml (the choice is persisted).
    app.global::<rl_gui::Settings>().invoke_select_theme(1);
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert_eq!(reloaded.theme, Theme::Dark);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explorer_links_round_trip_in_guiconfig() {
    let dir = temp_dir("explorer");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    let settings = || app.global::<rl_gui::Settings>();

    // The toggle fires the changed callback (a real click on the KitToggle).
    by_label(app.as_ref(), "Explorer links", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    assert!(settings().get_explorer_links(), "the toggle turned it on");
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert!(reloaded.explorer_links, "gui.toml carries the choice");

    // Off again: the file follows.
    by_label(app.as_ref(), "Explorer links", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    assert!(!settings().get_explorer_links(), "the toggle turned it off");
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert!(!reloaded.explorer_links);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn peers_line_shows_count_and_subnets() {
    let dir = temp_dir("peers");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();

    // No peers reported yet: the placeholder line.
    assert_eq!(network().get_peers_text().as_str(), "no peers reported yet");

    // A PeersChanged flush renders the read-only line (decision 1).
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        peers: Some(PeerSummary {
            connected: 5,
            limit: 8,
            distinct_subnets: 4,
        }),
        ..Default::default()
    });
    assert_eq!(
        network().get_peers_text().as_str(),
        "5/8 peers · 4 /16 subnets"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn socks5_edit_is_validated_live_and_saves_with_a_restart() {
    let dir = temp_dir("socks5");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();

    // A bad host:port is refused live: the error shows as the user types
    // (the in-out binding fires the edited callback → the VM validates).
    by_label(app.as_ref(), "SOCKS5 proxy", AccessibleRole::TextInput)
        .set_accessible_value("socks5://host:99999");
    pump(); // the `changed` handler is queued, not immediate
    assert!(
        !network().get_socks5_error().as_str().is_empty(),
        "the bad port is refused ({})",
        network().get_socks5_error().as_str()
    );

    // Save with the bad value: nothing is written, nothing is recorded,
    // and no restart is issued.
    app.global::<rl_gui::SettingsNetwork>().invoke_save_now();
    assert!(vm.lock().expect("vm lock").restart_config().is_none());
    assert!(!network().get_restarting(), "no restart → no Reconnecting");
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert_eq!(reloaded.socks5, None, "the file was not touched");

    // A good value: the error clears live, the save writes gui.toml AND
    // records the CoreConfig for `CoreHandle::restart` (decision 1).
    by_label(app.as_ref(), "SOCKS5 proxy", AccessibleRole::TextInput)
        .set_accessible_value("socks5://127.0.0.1:9050");
    pump();
    assert_eq!(network().get_socks5_error().as_str(), "", "now valid");
    app.global::<rl_gui::SettingsNetwork>().invoke_save_now();
    let rec = vm
        .lock()
        .expect("vm lock")
        .restart_config()
        .expect("the save recorded the restart config")
        .clone();
    assert_eq!(rec.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert_eq!(reloaded.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));

    // "Reconnecting…" is up while the restart runs (node-less: it stays up
    // until the first Sync event clears it — Fable 043).
    assert!(network().get_restarting(), "Reconnecting is up");
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        sync: Some(SyncProgress {
            phase: SyncPhase::Headers,
            height: 1,
            target_height: 1,
            peers: 0,
            eta_secs: None,
        }),
        ..Default::default()
    });
    assert!(
        !network().get_restarting(),
        "the first Sync event clears it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn electrum_list_round_trips_through_the_save() {
    let dir = temp_dir("electrum");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();

    // The toggle (a real click on the KitToggle).
    by_label(app.as_ref(), "Enable Electrum", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    assert!(network().get_electrum_enabled());

    // A bad entry is refused live; a good list passes.
    by_label(app.as_ref(), "Electrum servers", AccessibleRole::TextInput)
        .set_accessible_value("127.0.0.1:50001, bad entry");
    pump(); // the `changed` handler is queued, not immediate
    assert!(
        !network().get_electrum_error().as_str().is_empty(),
        "the bad entry is refused"
    );
    by_label(app.as_ref(), "Electrum servers", AccessibleRole::TextInput)
        .set_accessible_value("tcp://127.0.0.1:50001, 127.0.0.1:50002");
    pump();
    assert_eq!(network().get_electrum_error().as_str(), "");

    // Save: gui.toml gets the flag + the trimmed list; the restart config
    // carries both (the Electrum servers feed the CoreConfig).
    app.global::<rl_gui::SettingsNetwork>().invoke_save_now();
    let rec = vm
        .lock()
        .expect("vm lock")
        .restart_config()
        .expect("recorded")
        .clone();
    assert!(rec.electrum_enabled);
    assert_eq!(
        rec.electrum_servers,
        vec!["tcp://127.0.0.1:50001", "127.0.0.1:50002"]
    );
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert!(reloaded.electrum_enabled);
    assert_eq!(reloaded.electrum_servers.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}
