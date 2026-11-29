//! Settings screens UI tests (P5-B3-1, PLAN §7.2): the settings root (the
//! fixed-list currency picker, explorer links, the light/dark/system theme)
//! and the network & peers screen (the read-only peers line, SOCKS5 with
//! validation, Electrum, save → gui.toml + `CoreHandle::restart` with
//! "Reconnecting…" from the first `Sync` event — Fable 043).
//!
//! Node-less: a `None` handle means the currency persist and the restart
//! have no core behind them — the tests assert the recorded state
//! (`AppVm::restart_config`). Fable 005 item 3: the network file round
//! trips only when the restart SUCCEEDS — the tests drive that through
//! `AppVm::on_network_restart_result` (a failed result must leave
//! `gui.toml` untouched), the same way tests/ui_home.rs feeds flushes
//! without a `Core`.
//!
//! The services section (P5-B3-1b) is different: its toggles round-trip
//! through `Core::set_settings`, so that one test starts a real node-less
//! Core (the `ui_onboarding_import` pattern — a fresh regtest dir plus a
//! fake endpoint that regtest has no seeds to dial) and checks the screen
//! and the onboarding services screen read the same values.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{
    CoreConfig, CoreError, CreateWallet, IpfsPreviews, PeerSummary, SecretString, Settings,
    SyncPhase, SyncProgress, WalletInfo,
};
use rl_core::driver::LiveDriver;
use rl_gui::config::{GuiConfig, Theme};
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::UiFlush;
use rl_gui::vm::onboarding_services::{IpfsSel, LoadState};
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
fn settings_root_has_no_pages_heading_and_keeps_the_three_nav_rows() {
    let dir = temp_dir("no-pages");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir));
    // P6-UI2e: the redundant "Pages" heading went — the three navigation
    // rows are the section itself, one card with dividers. Nothing on the
    // screen may carry that label anymore.
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Pages").count(),
        0,
        "the Pages heading is gone"
    );
    for row in ["Network and peers", "Security", "About"] {
        let r = by_label(&app, row, AccessibleRole::ListItem);
        assert!(r.absolute_position().x >= 0.0, "{row} renders");
    }
    // The Currency heading stays — it labels the picker below it.
    let _ = by_label(&app, "Currency", AccessibleRole::Text);
}

#[test]
fn currency_picker_round_trips_and_theme_switches_at_once() {
    let dir = temp_dir("currency");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    let settings = || app.global::<rl_gui::Settings>();

    // The default: usd selected (the chip row shows it enabled), no error,
    // explorer links on (finding 019), light theme (the `Theme` global is not dark).
    assert_eq!(settings().get_currency_choice(), 0);
    assert_eq!(settings().get_currency_error().as_str(), "");
    assert!(settings().get_explorer_links());
    assert_eq!(settings().get_theme_choice(), 0);
    assert!(!app.global::<rl_gui::Theme>().get_dark());

    // Select cad (index 4): a real click on the chip (P5-FX-029 — the
    // unselected chips are enabled, so the click lands; before they were
    // disabled and the selection had to be driven through
    // invoke_select_currency, which is what pinned the bug). The mirror
    // follows (node-less: applied locally; the persist would run through
    // Core::set_settings with a handle).
    by_label(app.as_ref(), "CAD", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(settings().get_currency_choice(), 4, "cad selected");
    assert_eq!(settings().get_currency_error().as_str(), "");
    // Out-of-range: nothing changes. No chip can produce index 99 — this
    // pins the global's defensive guard (the VM reads the choice the row
    // set before firing, and reverts an index outside the fixed list).
    app.global::<rl_gui::Settings>().invoke_select_currency(99);
    assert_eq!(settings().get_currency_choice(), 4);

    // The second row is offset by 5 (choices 5..9): AUD is row-2's local
    // index 0 but global choice 5 — without the offset both rows light
    // their first chip (USD + AUD, the shot caught it). Clicking AUD moves
    // the single selection across the rows, and clicking CAD moves it back.
    by_label(app.as_ref(), "AUD", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(settings().get_currency_choice(), 5, "aud selected (row 2)");
    assert_eq!(settings().get_currency_error().as_str(), "");
    by_label(app.as_ref(), "CAD", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(settings().get_currency_choice(), 4, "back to cad (row 1)");

    // The theme switches at once (decision 2): clicking dark flips the
    // `Theme` global; system resolves to light today (OS detection is
    // post-v1).
    by_label(app.as_ref(), "Dark", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(settings().get_theme_choice(), 1);
    assert!(
        app.global::<rl_gui::Theme>().get_dark(),
        "dark applies at once"
    );
    by_label(app.as_ref(), "System", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(settings().get_theme_choice(), 2);
    assert!(
        !app.global::<rl_gui::Theme>().get_dark(),
        "system resolves light today"
    );

    // The theme round trips through gui.toml (the choice is persisted).
    by_label(app.as_ref(), "Dark", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert_eq!(reloaded.theme, Theme::Dark);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explorer_links_round_trip_in_guiconfig() {
    let dir = temp_dir("explorer");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    let settings = || app.global::<rl_gui::Settings>();
    // Finding 019 (the owner, 11-22): on by default.
    assert!(settings().get_explorer_links(), "on by default");

    // The toggle fires the changed callback (a real click on the KitToggle).
    by_label(app.as_ref(), "Explorer links", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    assert!(!settings().get_explorer_links(), "the toggle turned it off");
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert!(!reloaded.explorer_links, "gui.toml carries the choice");

    // On again: the file follows.
    by_label(app.as_ref(), "Explorer links", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    assert!(settings().get_explorer_links(), "the toggle turned it on");
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert!(reloaded.explorer_links);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn peers_line_shows_count_and_groups() {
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
    assert_eq!(network().get_peers_text().as_str(), "5/8 Peers - 4 Subnets");
    // P6-X47 (P6-X38 review C2): a screen reader hears the sentence Home's
    // pill reads, not "5 slash 8 Peers dash 4 Subnets". Red before: the
    // line's accessible label was its visible text.
    let line = by_label(
        app.as_ref(),
        "5 of 8 peers connected, 4 subnets",
        AccessibleRole::ContentInfo,
    );
    assert_eq!(
        line.id().as_deref(),
        Some("SettingsNetworkScreen::peers-line"),
        "the Settings → Network peers line"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_button_keeps_its_declared_height_at_the_compaction_window() {
    // P5-B3-Rb: the Flickable column hand-summed 66 px per KitField
    // (a KitField is 96 px), so its declared height was shorter than its
    // content — the layout compressed the rows and the Save button
    // rendered 19 px tall at 1024x700 (its declared height is
    // Theme.s6 = 32 px; Theme.control-h = 36 px since P6-UI1). `height: self.preferred-height` makes the
    // column exactly its content (the Flickable scrolls instead of
    // compressing), so the button keeps its full height.
    let dir = temp_dir("save-fit");
    let (app, _vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    assert_eq!(
        by_label(app.as_ref(), "Save", AccessibleRole::Button)
            .size()
            .height,
        36.0,
        "the Save button must keep its declared height (Theme.control-h)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn socks5_edit_is_validated_live_and_saves_with_a_restart() {
    let dir = temp_dir("socks5");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();

    // P6-V15: the proxy is off by default — turn it on through the switch.
    by_label(app.as_ref(), "Use a SOCKS5 proxy", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    assert!(network().get_socks5_enabled(), "the switch turned it on");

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
    click_save(&app);
    assert!(vm.lock().expect("vm lock").restart_config().is_none());
    assert!(!network().get_restarting(), "no restart → no Reconnecting");
    assert!(!dir.join("gui.toml").exists(), "the file was not touched");

    // A good value: the error clears live, the save writes gui.toml AND
    // records the CoreConfig for `CoreHandle::restart` (decision 1).
    by_label(app.as_ref(), "SOCKS5 proxy", AccessibleRole::TextInput)
        .set_accessible_value("socks5://127.0.0.1:9050");
    pump();
    assert_eq!(network().get_socks5_error().as_str(), "", "now valid");
    click_save(&app);
    let rec = vm
        .lock()
        .expect("vm lock")
        .restart_config()
        .expect("the save recorded the restart config")
        .clone();
    assert_eq!(rec.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    // Fable 005 item 3: while the restart is pending, gui.toml is NOT
    // written yet — only a successful restart persists it (the node-less
    // seam drives the result).
    assert!(
        !dir.join("gui.toml").exists(),
        "pending save: file untouched"
    );
    vm.lock()
        .expect("vm lock")
        .on_network_restart_result(Ok(()));
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert_eq!(reloaded.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    assert!(reloaded.socks5_enabled, "the switch is saved on");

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
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }),
        ..Default::default()
    });
    assert!(
        !network().get_restarting(),
        "the first Sync event clears it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fable 005 item 3 (the card's test list): a FAILED network save leaves
/// `gui.toml` unchanged — the file is written only when the restart
/// SUCCEEDS, so a mistyped value can never block the next start.
#[test]
fn a_failed_network_save_leaves_gui_toml_unchanged() {
    let dir = temp_dir("save-failed");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();

    // Seed the file with a working proxy (the baseline the failure must
    // preserve).
    let mut seeded = GuiConfig::load(&dir).expect("seed load");
    seeded.socks5 = Some("socks5://127.0.0.1:9050".into());
    seeded.save().expect("seed save");
    let baseline = std::fs::read_to_string(dir.join("gui.toml")).expect("baseline read");

    // A different (still valid) proxy: the save stages it, but the file
    // must not move while the restart is pending.
    by_label(app.as_ref(), "SOCKS5 proxy", AccessibleRole::TextInput)
        .set_accessible_value("socks5h://10.0.0.5:1080");
    pump();
    app.global::<rl_gui::SettingsNetwork>().invoke_save_now();
    assert!(
        vm.lock().expect("vm lock").restart_config().is_some(),
        "the save staged the restart"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("gui.toml")).expect("read"),
        baseline,
        "gui.toml is untouched while the restart is pending"
    );

    // The restart FAILS (the node-less seam drives the result): the file
    // stays at the baseline — the old value, never the staged one.
    vm.lock()
        .expect("vm lock")
        .on_network_restart_result(Err(CoreError::Other(
            "restart failed: socks5 proxy: `socks5://not-a-proxy` is not host:port".into(),
        )));
    assert_eq!(
        std::fs::read_to_string(dir.join("gui.toml")).expect("read"),
        baseline,
        "a FAILED restart must leave gui.toml unchanged"
    );
    assert!(
        !network().get_restarting(),
        "the error dropped Reconnecting…"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Click the Save button (finding 010: the real control, not
/// `invoke_save_now`).
fn click_save(app: &rl_gui::App) {
    by_label(app, "Save", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump();
}

/// P6-V15 (finding 022): a fresh config shows Tor's default address in a
/// DISABLED box with the switch off, and Save sends no proxy; switch on +
/// Save sends `Some(address)` and gui.toml keeps the address either way.
#[test]
fn socks5_switch_prefilled_off_then_on_through_the_elements() {
    let dir = temp_dir("socks5-switch");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();
    let switch = || by_label(app.as_ref(), "Use a SOCKS5 proxy", AccessibleRole::Switch);
    let field = || by_label(app.as_ref(), "SOCKS5 proxy", AccessibleRole::TextInput);

    assert_eq!(switch().accessible_checked(), Some(false), "off by default");
    assert_eq!(
        field().accessible_value().as_deref(),
        Some("socks5://127.0.0.1:9050"),
        "the box shows the prefill"
    );
    assert_eq!(
        field().accessible_enabled(),
        Some(false),
        "switch off ⇒ box disabled"
    );

    // Save with the switch off: no proxy reaches Core.
    click_save(&app);
    let rec = vm
        .lock()
        .expect("vm lock")
        .restart_config()
        .cloned()
        .expect("saved");
    assert_eq!(rec.socks5, None, "switch off ⇒ None");
    vm.lock()
        .expect("vm lock")
        .on_network_restart_result(Ok(()));
    let reloaded = GuiConfig::load(&dir).expect("reload");
    assert!(!reloaded.socks5_enabled);
    assert_eq!(
        reloaded.socks5.as_deref(),
        Some("socks5://127.0.0.1:9050"),
        "kept while off"
    );

    // Switch on (a real click): the box enables; Save sends the address.
    switch().mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(switch().accessible_checked(), Some(true));
    assert_eq!(
        field().accessible_enabled(),
        Some(true),
        "switch on ⇒ box enabled"
    );
    click_save(&app);
    let rec = vm
        .lock()
        .expect("vm lock")
        .restart_config()
        .cloned()
        .expect("saved");
    assert_eq!(rec.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    vm.lock()
        .expect("vm lock")
        .on_network_restart_result(Ok(()));
    assert!(GuiConfig::load(&dir).expect("reload").socks5_enabled);

    // An empty box with the switch on is not a proxy: the error line shows
    // and Save refuses (never a silent direct connection).
    field().set_accessible_value("");
    pump();
    assert!(!network().get_socks5_error().is_empty(), "empty is refused");
    let before = std::fs::read_to_string(dir.join("gui.toml")).expect("read");
    let restarts = || {
        vm.lock()
            .expect("vm lock")
            .restart_config()
            .map(|c| format!("{c:?}"))
    };
    let staged = restarts();
    click_save(&app);
    assert_eq!(restarts(), staged, "no new restart");
    assert_eq!(
        std::fs::read_to_string(dir.join("gui.toml")).expect("read"),
        before
    );

    // Switch off with the bad box: the last saved address comes back.
    switch().mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(switch().accessible_checked(), Some(false));
    assert_eq!(network().get_socks5_error().as_str(), "");
    assert_eq!(
        field().accessible_value().as_deref(),
        Some("socks5://127.0.0.1:9050")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V15 (finding 023): the box shows the curated list (disabled while
/// Electrum is off); Electrum on + an EMPTY box + Save sends the curated
/// list to Core — the enabled-with-no-server state cannot be saved.
#[test]
fn electrum_box_prefilled_and_empty_means_the_curated_list() {
    let dir = temp_dir("electrum-curated");
    let (app, vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let field = || by_label(app.as_ref(), "Electrum servers", AccessibleRole::TextInput);
    let curated: Vec<String> = rl_core::CURATED_ELECTRUM_SERVERS
        .iter()
        .map(|s| s.to_string())
        .collect();

    assert_eq!(
        field().accessible_value().as_deref(),
        Some(curated.join(", ").as_str()),
        "the box shows the curated list"
    );
    assert_eq!(
        field().accessible_enabled(),
        Some(false),
        "Electrum off ⇒ disabled"
    );

    by_label(app.as_ref(), "Enable Electrum", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        field().accessible_enabled(),
        Some(true),
        "Electrum on ⇒ enabled"
    );
    field().set_accessible_value("");
    pump();
    click_save(&app);
    let rec = vm
        .lock()
        .expect("vm lock")
        .restart_config()
        .cloned()
        .expect("saved");
    assert!(rec.electrum_enabled);
    assert_eq!(
        rec.electrum_servers, curated,
        "empty box ⇒ the curated list"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V15 (finding 024): "Show peers on Home" (on by default since P6-W27).
/// From off (a user who turned it off), flipping the Network switch ELEMENT shows the pill on Home at once (no restart)
/// and gui.toml keeps the choice.
#[test]
fn show_peers_switch_changes_home_without_a_restart() {
    let dir = temp_dir("show-peers");
    let mut cfg = GuiConfig::defaults(dir.clone());
    assert!(cfg.show_peers_on_home, "on by default (P6-W27)");
    cfg.show_peers_on_home = false;
    let (app, vm) = app_on(Screen::SettingsNetwork, cfg);
    let home = || app.global::<rl_gui::Home>();
    let switch = || by_label(app.as_ref(), "Show peers on Home", AccessibleRole::Switch);
    assert_eq!(
        switch().accessible_checked(),
        Some(false),
        "off, as this gui.toml says"
    );
    assert!(!home().get_peers_visible());

    switch().mock_single_click(PointerEventButton::Left);
    pump();
    // P6-W25: since P6-V41b, Home's global is written only while Home is
    // shown (in the pass that enters it), so Home is checked after the
    // Home click below, the way a user sees it.
    assert!(GuiConfig::load(&dir).expect("reload").show_peers_on_home);
    assert!(
        vm.lock().expect("vm lock").restart_config().is_none(),
        "no restart"
    );

    // On Home (the top strip's Home button): the pill renders.
    by_label(app.as_ref(), "Home", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(
        home().get_peers_visible(),
        "Home follows at once, no restart"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Connecting to peers")
            .next()
            .is_some(),
        "the peers pill shows on Home"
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

    // Save: the restart config carries both (the Electrum servers feed
    // the CoreConfig); gui.toml gets the flag + the trimmed list when the
    // restart SUCCEEDS (Fable 005 item 3) — the node-less seam drives
    // that success before the file round trip below.
    app.global::<rl_gui::SettingsNetwork>().invoke_save_now();
    vm.lock()
        .expect("vm lock")
        .on_network_restart_result(Ok(()));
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

// ── The services section (P5-B3-1b) ──────────────────────────────────────────
// One real node-less Core (the `ui_onboarding_import` pattern): the toggles
// round-trip through `Core::set_settings`, and the settings screen and the
// onboarding services screen must read the same values (decision 3).

/// Drain the VM's pending `Core` results until `pred` holds (or 60 s).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let done = pred(&v);
        let _ = v.pump_results();
        drop(v);
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until: the expected state was not reached within 60 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn services_toggles_round_trip_and_match_onboarding() {
    init_no_event_loop();

    // A real Core on a fresh regtest dir, node-less (fake endpoint:
    // regtest has no embedded seeds — nothing dials it).
    let dir = temp_dir("services-core");
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    let (core, driver) = LiveDriver::start(cfg, Some(vec![("127.0.0.1".to_string(), 18446)]))
        .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // `Core::settings` needs a wallet (Fable 046): create one directly.
    let (ctx, crx) = std::sync::mpsc::channel::<Result<WalletInfo, CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "services-test".into(),
                password: SecretString::new("Sv2!nHq7#kXw".to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            // Flatten the nested (transport, then API) result like the VM does.
            let _ = ctx.send(res.and_then(|r| r));
        },
    );
    crx.recv_timeout(Duration::from_secs(60))
        .expect("create_wallet returns")
        .expect("the wallet is created");

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // The settings form is taller than the default test window once the
    // services section lands (~1.2k px: the two toggle cards, the IPFS
    // chip row, the loading/error lines, the Save button) — give the
    // window room so the whole form stays reachable without scrolling
    // (the test backend skips clipped elements when searching). P6-V44:
    // the Time section above the services adds ~0.2k px. P6-X37: the
    // Decimal places block adds ~0.2k px more.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1900.0,
        }));
    for _ in 0..10 {
        pump();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::Settings,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    let settings = || app.global::<rl_gui::Settings>();

    // The auto-load lands from the first pump (a fresh shared VM on the
    // navigation): the wallet's current values, defaults included.
    pump_until(&vm, |v| {
        v.settings().services().load_state() == LoadState::Loaded
    });
    assert_eq!(settings().get_services_load_state(), 1, "loaded shows");
    assert_eq!(settings().get_services_error().as_str(), "");
    assert!(settings().get_services_fiat_price(), "the default lands");
    assert!(settings().get_services_update_check());
    assert_eq!(settings().get_services_ipfs_sel(), 0, "ask is the default");
    // The IPFS option renders as a chip row (one style for one-of-N,
    // finding 5) with the selected option's caption under the row —
    // 'Ask first' is selected, so its caption shows.
    by_label(
        app.as_ref(),
        "a consent sheet on the first preview",
        AccessibleRole::Text,
    );

    // Flip "Show RTM prices" (a real click on the KitToggle — addressed by
    // label + Switch role so the card's title Text never shadows it).
    by_label(app.as_ref(), "Show RTM prices", AccessibleRole::Switch)
        .mock_single_click(PointerEventButton::Left);
    pump(); // the `changed` handler is queued, not immediate
    assert!(!settings().get_services_fiat_price(), "the flip reflects");

    // Pick "Off" for IPFS previews: a real click on the chip (P5-FX-029 —
    // the unselected chips are enabled and pressable; before they were
    // disabled, the test backend ignored those clicks, and the selection
    // had to go through the public test-driver function instead).
    by_label(app.as_ref(), "Off", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(settings().get_services_ipfs_sel(), 2, "off selected");
    // The caption under the row follows the selection.
    by_label(app.as_ref(), "never fetch previews", AccessibleRole::Text);

    // Save: the button is enabled once loaded; the save goes in flight,
    // the shared VM resets on success and a fresh base reloads.
    by_label(app.as_ref(), "Save services", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump_until(&vm, |v| v.settings().services().save_in_flight());
    pump_until(&vm, |v| {
        let s = v.settings().services();
        s.load_state() == LoadState::Loaded && !s.save_in_flight() && s.error().is_empty()
    });
    assert!(
        !settings().get_services_fiat_price(),
        "the fresh base keeps the flip"
    );
    assert_eq!(settings().get_services_ipfs_sel(), 2, "and the IPFS choice");

    // Decision 3: the onboarding services screen reads the same values.
    vm.lock()
        .expect("vm lock")
        .navigate(Screen::OnboardingServices);
    pump_until(&vm, |v| {
        v.onboarding_services().load_state() == LoadState::Loaded
    });
    {
        let v = vm.lock().expect("vm lock");
        assert!(
            !v.onboarding_services().fiat_price(),
            "onboarding reads the same flip"
        );
        assert!(v.onboarding_services().update_check());
        assert_eq!(v.onboarding_services().ipfs_sel(), IpfsSel::Off);
    }

    // And back to settings: a fresh VM per navigation re-reads the wallet
    // and shows the same values again.
    vm.lock().expect("vm lock").navigate(Screen::Settings);
    pump_until(&vm, |v| {
        v.settings().services().load_state() == LoadState::Loaded
    });
    assert!(
        !settings().get_services_fiat_price(),
        "the re-entry re-reads the flip"
    );
    assert_eq!(settings().get_services_ipfs_sel(), 2);

    // The round trip read straight through Core: the flips survived
    // `set_settings` (the untouched toggle keeps its default).
    let (rtx, rrx) = std::sync::mpsc::channel::<Result<Settings, CoreError>>();
    {
        let h = handle.clone();
        h.call(
            move |core, rt| rt.block_on(core.settings()),
            move |res| {
                let _ = rtx.send(res.and_then(|r| r));
            },
        );
    }
    let persisted = rrx
        .recv_timeout(Duration::from_secs(30))
        .expect("the settings read returns")
        .expect("settings load succeeds");
    assert!(
        !persisted.services.fiat_price,
        "the save round-tripped through settings"
    );
    assert!(
        persisted.services.update_check,
        "the untouched toggle keeps its default"
    );
    assert_eq!(persisted.services.ipfs_previews, IpfsPreviews::Off);

    pump_until(&vm, |_| true); // drain any remaining results
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V31 (the owner, 11-22): a refused Electrum server on Settings → Network,
/// through the real controls. The pin file holds only a refusal for
/// x1.raptoreum.com:50002, so the pin it is held to is the shipped
/// fingerprint. The plain sentence shows; "Trust the new certificate" asks
/// first (the confirm step with the old and new short fingerprints; the
/// file is unchanged); Cancel keeps the old pin; Trust replaces it and the
/// line goes.
#[test]
fn refused_server_certificate_asks_before_trusting_the_new_one() {
    use rl_core::electrum_pins;
    const SERVER: &str = "x1.raptoreum.com:50002";
    const NEW: &str = "9a66a77eb6d7338f5f81d8d140eb8b6c0fb6d4c5f044ec7766978b1f30a9184a";
    let shipped = electrum_pins::shipped_pin(SERVER).expect("x1 ships a fingerprint");
    let dir = temp_dir("cert-pin");
    let pin_file = electrum_pins::pin_path(&dir);
    let before = format!("refused {SERVER} {NEW} 2026-11-24\n");
    std::fs::write(&pin_file, &before).unwrap();
    let (app, _vm) = app_on(Screen::SettingsNetwork, GuiConfig::defaults(dir.clone()));
    let network = || app.global::<rl_gui::SettingsNetwork>();

    // The refused message is visible, in plain words.
    let line = by_label(&app, "Refused server certificate", AccessibleRole::Text);
    let sentence = line.accessible_description().unwrap_or_default();
    assert_eq!(
        sentence.as_str(),
        "The certificate of x1.raptoreum.com:50002 changed, so the wallet doesn't use this server: the server may have a new key, or someone may be intercepting the connection"
    );
    assert!(line.absolute_position().y >= 0.0, "the line renders");

    // Trust asks first: the confirm step opens with both short
    // fingerprints, and nothing is written yet.
    by_label(&app, "Trust the new certificate", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    assert!(network().get_cert_confirm_open(), "the confirm step opened");
    let old_short = electrum_pins::short_fingerprint(shipped);
    assert_eq!(
        by_label(&app, "Old key", AccessibleRole::Text)
            .accessible_value()
            .unwrap_or_default()
            .as_str(),
        old_short
    );
    assert_eq!(
        by_label(&app, "New key", AccessibleRole::Text)
            .accessible_value()
            .unwrap_or_default()
            .as_str(),
        "9a66 a77e b6d7 338f"
    );
    assert_eq!(
        std::fs::read_to_string(&pin_file).unwrap(),
        before,
        "asking writes nothing"
    );

    // Cancel keeps the old pin (and the refusal line).
    by_label(&app, "Cancel", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump();
    assert!(!network().get_cert_confirm_open());
    assert_eq!(
        std::fs::read_to_string(&pin_file).unwrap(),
        before,
        "cancel writes nothing"
    );
    let file = electrum_pins::load(&dir).unwrap();
    assert_eq!(
        file.effective_pin(SERVER).as_deref(),
        Some(shipped),
        "the old pin stays"
    );
    let _ = by_label(&app, "Refused server certificate", AccessibleRole::Text);

    // Confirm replaces it: the new key is the pin and the line goes.
    by_label(&app, "Trust the new certificate", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump();
    by_label(&app, "Trust", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump();
    let file = electrum_pins::load(&dir).unwrap();
    assert_eq!(
        file.effective_pin(SERVER).as_deref(),
        Some(NEW),
        "the pin is the new key"
    );
    assert!(file.refused.is_empty(), "{file:?}");
    assert!(!network().get_cert_confirm_open());
    assert_eq!(network().get_cert_refused_text().as_str(), "");
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Refused server certificate").count(),
        0,
        "the refused line is gone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
