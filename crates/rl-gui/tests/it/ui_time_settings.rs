//! P6-V44 (the owner, 11-24): Settings > Time — the 12/24-hour chip, the
//! "Manually adjust time zone" switch and the "Time zone" drop-down (the kit
//! `KitSelect`), all driven by real input: element clicks, the search line's
//! typing action and key presses.
//!
//! The detected zone is injected (`format::set_detected_zone`): America/Phoenix,
//! which keeps no summer time, so every expected text holds in any season and
//! on any machine. The tx time is `TS`, Nov 10, 2026, 21:30 UTC: 2:30 PM in
//! Phoenix and 6:30 AM on Nov 11 in Tokyo, so a Tokyo pick moves the day too.
//!
//! The effective time settings are process-wide (`format::time_settings`, read
//! by every time text). These tests write them, so they rely on the gate's
//! serial run of this binary (rl-gui is a `SERIAL_CRATES` member), and each
//! puts the defaults back when it ends (`ResetTime`).
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; this
//! allow covers the helpers (the other `it` modules' pattern).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{ResetKind, ScriptView, TxDetail, TxStatus, TxSummary};
use rl_core::{Chain, Txid};
use rl_gui::config::{ConfigError, GuiConfig, TimeFormat};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::format;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{ReviewVm, SendVm};
use rl_gui::vm::settings_security::reset_note;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// Nov 10, 2026, 21:30 UTC.
const TS: i64 = 1_794_346_200;
const PHOENIX: &str = "America/Phoenix";
const PHOENIX_LINE: &str = "America/Phoenix (MST, UTC-7)";
const TOKYO_LINE: &str = "Asia/Tokyo (JST, UTC+9)";
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

// ── fixtures ────────────────────────────────────────────────────────────────

/// Puts the process-wide time settings back to the defaults when a test ends
/// (pass or fail).
struct ResetTime;

impl Drop for ResetTime {
    fn drop(&mut self) {
        format::reset_time_settings();
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-time-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// The app on `initial`, node-less, with `cfg` seeded and the VM wired. The
/// detected zone is injected after `AppVm::new` (which resets the time
/// settings) and before the config seeds them. The window is tall enough
/// for the whole Settings form and the open drop-down (the test backend
/// skips clipped elements).
fn app_on(initial: Screen, cfg: GuiConfig) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    another_app_on(initial, cfg)
}

/// [`app_on`] on a thread whose test platform is already up (a second app
/// in one test: the restart).
fn another_app_on(initial: Screen, cfg: GuiConfig) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1600.0,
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
        format::set_detected_zone(format::zone_by_id(PHOENIX));
        v.apply_gui_config(cfg);
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), initial.discriminant());
    (app, vm)
}

fn txid(n: u8) -> Txid {
    let mut b = [0u8; 32];
    b[31] = n;
    Txid::from_stored(b)
}

fn summary() -> TxSummary {
    TxSummary {
        txid: txid(7),
        status: TxStatus::Confirmed,
        net_sats: 25_000_000,
        height: Some(100),
        timestamp: TS,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward: None,
        kind: Default::default(),
        issue: None,
    }
}

fn detail() -> TxDetail {
    TxDetail {
        summary: summary(),
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: None,
            is_ours: false,
            asset: None,
        }],
        outputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: Some(25_000_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: None,
        special_fee_sats: None,
    }
}

/// The element labelled `label` with role `role`.
fn by_label(app: &impl ComponentHandle, label: &str, role: AccessibleRole) -> ElementHandle {
    find(app, label, role).unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

fn find(app: &impl ComponentHandle, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).find(|e| e.accessible_role() == Some(role))
}

fn click(app: &impl ComponentHandle, label: &str, role: AccessibleRole) {
    by_label(app, label, role).mock_single_click(PointerEventButton::Left);
    pump();
}

/// One event-loop pass, so queued `changed` handlers run (1.18.1).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

fn key(app: &impl ComponentHandle, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
    app.window()
        .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
    pump();
}

/// Activity with the one `TS` row, then a tap on it: the tx detail, filled.
fn open_the_tx(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    vm.lock()
        .expect("vm lock")
        .apply_activity_page(None, &[summary()]);
    ElementHandle::find_by_accessible_label(app, "Open transaction details")
        .next()
        .expect("the row tap area")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_route_mirror(), Screen::TxDetail.discriminant());
    let tip = UiFlush {
        tip: Some(TipInfo {
            height: 102,
            hash: rl_core::BlockHash::of(&[9]),
            chainlocked: true,
        }),
        ..Default::default()
    };
    let mut v = vm.lock().expect("vm lock");
    v.handle_flush(&tip);
    v.apply_tx_detail(Some(detail()));
}

/// The tx detail's time line, as the screen names it.
fn shown_time(app: &rl_gui::App) -> String {
    let time = app.global::<rl_gui::TxDetail>().get_time().to_string();
    assert!(
        find(
            app,
            &format!("Transaction time {time}"),
            AccessibleRole::ContentInfo
        )
        .is_some(),
        "the screen shows \"{time}\""
    );
    time
}

/// The Activity row's day and time (P6-X37: "Nov 10 - 2:30 PM").
fn row_date(app: &rl_gui::App) -> String {
    use slint::Model as _;
    app.global::<rl_gui::Activity>()
        .get_rows()
        .row_data(0)
        .expect("the row")
        .subtitle
        .to_string()
}

/// The row line P6-X37 expects for a `TS` row: "Nov 11 - 6:30 AM" while
/// it is 2026 in the zone (UTC offset `offset` seconds), "Nov 11, 2026 -
/// 6:30 AM" from its New Year on — the test holds in any year.
fn row_line(day: &str, clock: &str, offset: i64) -> String {
    const JAN1_2027: i64 = 1_798_761_600;
    if vm::home::unix_now() + offset < JAN1_2027 {
        format!("{day} - {clock}")
    } else {
        format!("{day}, 2026 - {clock}")
    }
}

const PHOENIX_OFFSET: i64 = -7 * 3600;
const TOKYO_OFFSET: i64 = 9 * 3600;

/// The tx detail's Back button: Activity again.
fn leave_the_tx(app: &rl_gui::App) {
    click(app, "Back", AccessibleRole::Button);
    assert_eq!(app.get_route_mirror(), Screen::Activity.discriminant());
}

/// A nav-rail row (the rail shows on Activity and Settings; the tx detail
/// hides it, so the tests leave the detail first).
fn rail(app: &rl_gui::App, label: &str, want: Screen) {
    by_label(app, label, AccessibleRole::ListItem).mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(app.get_route_mirror(), want.discriminant());
}

/// Tap the Activity row again: the tx detail, refilled (the Core fetch's
/// stand-in) in the settings now in force.
fn reopen_the_tx(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, "Open transaction details", AccessibleRole::Button);
    assert_eq!(app.get_route_mirror(), Screen::TxDetail.discriminant());
    vm.lock().expect("vm lock").apply_tx_detail(Some(detail()));
}

fn zone_select(app: &rl_gui::App) -> ElementHandle {
    by_label(app, "Time zone", AccessibleRole::Combobox)
}

fn zone_switch(app: &rl_gui::App) -> ElementHandle {
    by_label(app, "Manually adjust time zone", AccessibleRole::Switch)
}

// ── the hour format ────────────────────────────────────────────────────────

/// 12-hour am/pm by default; the "24-hour" chip switches the tx detail's
/// time on screen at once (no restart) and gui.toml keeps it.
#[test]
fn twelve_hour_by_default_and_the_chip_switches_to_24_hour() {
    let _reset = ResetTime;
    let dir = temp_dir("format");
    let (app, vm) = app_on(Screen::Activity, GuiConfig::defaults(dir.clone()));
    open_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 10, 2026, 2:30 PM MST");

    leave_the_tx(&app);
    rail(&app, "Settings", Screen::Settings);
    assert!(
        find(&*app, "Time format", AccessibleRole::Groupbox).is_some(),
        "the chips are named"
    );
    assert_eq!(app.global::<rl_gui::Settings>().get_time_format_choice(), 0);
    click(&*app, "24-hour", AccessibleRole::Button);
    assert_eq!(app.global::<rl_gui::Settings>().get_time_format_choice(), 1);
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").time_format,
        TimeFormat::H24,
        "gui.toml keeps the choice"
    );

    rail(&app, "Activity", Screen::Activity);
    assert_eq!(
        row_date(&app),
        row_line("Nov 10", "14:30", PHOENIX_OFFSET),
        "the row's clock follows at once (P6-X37)"
    );
    reopen_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 10, 2026, 14:30 MST");

    // And back to 12-hour.
    leave_the_tx(&app);
    rail(&app, "Settings", Screen::Settings);
    click(&*app, "12-hour", AccessibleRole::Button);
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").time_format,
        TimeFormat::H12
    );
    rail(&app, "Activity", Screen::Activity);
    assert_eq!(
        row_date(&app),
        row_line("Nov 10", "2:30 PM", PHOENIX_OFFSET)
    );
    reopen_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 10, 2026, 2:30 PM MST");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── the zone ───────────────────────────────────────────────────────────────

/// Switch off (the default): the drop-down is greyed out on the detected
/// zone and a click does not open it.
#[test]
fn switch_off_greys_the_drop_down_on_the_detected_zone() {
    let _reset = ResetTime;
    let dir = temp_dir("off");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::defaults(dir.clone()));
    assert_eq!(zone_switch(&app).accessible_checked(), Some(false));
    let select = zone_select(&app);
    assert_eq!(select.accessible_enabled(), Some(false), "greyed out");
    assert_eq!(select.accessible_value().as_deref(), Some(PHOENIX_LINE));

    select.mock_single_click(PointerEventButton::Left);
    pump();
    assert!(
        find(&*app, "Search Time zone", AccessibleRole::TextInput).is_none(),
        "a disabled drop-down does not open"
    );
    let cfg = GuiConfig::load(&dir).unwrap_or_else(|_| GuiConfig::defaults(dir.clone()));
    assert!(!cfg.time_zone_manual);
    assert_eq!(cfg.time_zone, None, "nothing saved");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Switch on preselects the detected zone; a Tokyo pick (typed search, then
/// a row click) moves the Activity row's date across midnight at once (the
/// page is not fed again) and the tx detail's time, and persists across a
/// restart.
#[test]
fn picking_tokyo_moves_the_tx_time_and_the_day_and_persists() {
    let _reset = ResetTime;
    let dir = temp_dir("tokyo");
    let (app, vm) = app_on(Screen::Activity, GuiConfig::defaults(dir.clone()));
    open_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 10, 2026, 2:30 PM MST");

    leave_the_tx(&app);
    rail(&app, "Settings", Screen::Settings);
    zone_switch(&app).mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(zone_switch(&app).accessible_checked(), Some(true));
    let cfg = GuiConfig::load(&dir).expect("reload");
    assert!(cfg.time_zone_manual);
    assert_eq!(
        cfg.time_zone.as_deref(),
        Some(PHOENIX),
        "on with no zone saved preselects the detected one"
    );
    assert_eq!(zone_select(&app).accessible_enabled(), Some(true));
    assert_eq!(
        zone_select(&app).accessible_value().as_deref(),
        Some(PHOENIX_LINE)
    );

    // Open, type, pick.
    zone_select(&app).mock_single_click(PointerEventButton::Left);
    pump();
    let search = by_label(&*app, "Search Time zone", AccessibleRole::TextInput);
    assert!(
        find(&*app, PHOENIX_LINE, AccessibleRole::RadioButton)
            .and_then(|r| r.accessible_checked())
            .unwrap_or(false),
        "the open list marks the current zone"
    );
    search.set_accessible_value("tokyo");
    pump();
    click(&*app, TOKYO_LINE, AccessibleRole::RadioButton);
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").time_zone.as_deref(),
        Some("Asia/Tokyo")
    );
    assert_eq!(
        zone_select(&app).accessible_value().as_deref(),
        Some(TOKYO_LINE)
    );
    assert!(
        find(&*app, "Search Time zone", AccessibleRole::TextInput).is_none(),
        "a pick closes the list"
    );

    rail(&app, "Activity", Screen::Activity);
    assert_eq!(
        row_date(&app),
        row_line("Nov 11", "6:30 AM", TOKYO_OFFSET),
        "the row's day and time moved to Tokyo at once (the machine is in Phoenix)"
    );
    reopen_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 11, 2026, 6:30 AM JST");

    // A restart from the saved file keeps Tokyo.
    let saved = GuiConfig::load(&dir).expect("reload");
    let (app2, _vm2) = another_app_on(Screen::Settings, saved);
    assert_eq!(zone_switch(&app2).accessible_checked(), Some(true));
    assert_eq!(
        zone_select(&app2).accessible_value().as_deref(),
        Some(TOKYO_LINE)
    );
    assert_eq!(
        format::time_settings().absolute_time(TS),
        "Nov 11, 2026, 6:30 AM JST"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Switch off returns every time to the detected zone at once; gui.toml
/// keeps the saved zone, and switching on again brings it back.
#[test]
fn switch_off_returns_to_the_detected_zone() {
    let _reset = ResetTime;
    let dir = temp_dir("back-off");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.time_zone_manual = true;
    cfg.time_zone = Some("Asia/Tokyo".to_owned());
    cfg.save().expect("seed gui.toml");
    let (app, vm) = app_on(Screen::Activity, GuiConfig::load(&dir).expect("load"));
    open_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 11, 2026, 6:30 AM JST");

    leave_the_tx(&app);
    rail(&app, "Settings", Screen::Settings);
    zone_switch(&app).mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(zone_switch(&app).accessible_checked(), Some(false));
    let cfg = GuiConfig::load(&dir).expect("reload");
    assert!(!cfg.time_zone_manual);
    assert_eq!(
        cfg.time_zone.as_deref(),
        Some("Asia/Tokyo"),
        "the saved zone stays"
    );
    assert_eq!(zone_select(&app).accessible_enabled(), Some(false));
    assert_eq!(
        zone_select(&app).accessible_value().as_deref(),
        Some(PHOENIX_LINE)
    );

    rail(&app, "Activity", Screen::Activity);
    assert_eq!(
        row_date(&app),
        row_line("Nov 10", "2:30 PM", PHOENIX_OFFSET),
        "the row's day is back"
    );
    reopen_the_tx(&app, &vm);
    assert_eq!(shown_time(&app), "Nov 10, 2026, 2:30 PM MST");

    // On again: the kept zone, not the detected one.
    leave_the_tx(&app);
    rail(&app, "Settings", Screen::Settings);
    zone_switch(&app).mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        zone_select(&app).accessible_value().as_deref(),
        Some(TOKYO_LINE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The open drop-down in the app answers the keyboard: Down/Up move, Return
/// picks, Escape closes without a pick (and without leaving Settings).
#[test]
fn the_zone_list_answers_the_keyboard() {
    let _reset = ResetTime;
    let dir = temp_dir("keys");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.time_zone_manual = true;
    cfg.time_zone = Some("Asia/Tokyo".to_owned());
    cfg.save().expect("seed gui.toml");
    let (app, _vm) = app_on(Screen::Settings, GuiConfig::load(&dir).expect("load"));

    zone_select(&app).mock_single_click(PointerEventButton::Left);
    pump();
    by_label(&*app, "Search Time zone", AccessibleRole::TextInput).set_accessible_value("asia/t");
    pump();
    // "Asia/Tashkent", "Asia/Tbilisi", "Asia/Tehran", "Asia/Tel_Aviv", "Asia/Thimbu",
    // "Asia/Thimphu", "Asia/Tokyo", "Asia/Tomsk": the highlight starts on row 0.
    let options = app.global::<rl_gui::Settings>().get_time_zone_options();
    let names: Vec<String> = {
        use slint::Model as _;
        options.iter().map(|s| s.to_string()).collect()
    };
    let tokyo = names
        .iter()
        .position(|n| n == TOKYO_LINE)
        .expect("Tokyo is listed");
    for _ in 0..tokyo {
        key(&*app, Key::DownArrow);
    }
    key(&*app, Key::UpArrow);
    key(&*app, Key::DownArrow);
    key(&*app, Key::DownArrow);
    key(&*app, Key::Return);
    let picked = &names[tokyo + 1];
    let id = picked.split(' ').next().expect("the zone name");
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").time_zone.as_deref(),
        Some(id),
        "Return picked the highlighted row"
    );

    // Escape closes without a pick, and stays on Settings.
    zone_select(&app).mock_single_click(PointerEventButton::Left);
    pump();
    assert!(find(&*app, "Search Time zone", AccessibleRole::TextInput).is_some());
    key(&*app, Key::DownArrow);
    key(&*app, Key::Escape);
    assert!(find(&*app, "Search Time zone", AccessibleRole::TextInput).is_none());
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").time_zone.as_deref(),
        Some(id)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── gui.toml ───────────────────────────────────────────────────────────────

/// A bad time key in gui.toml is a ConfigError, the start-failure window's
/// path (`settings_failure_text`); the good keys load and save() keeps an
/// unknown key. P6-X24: a `time_zone` of the wrong TYPE is still an error;
/// a zone name the tzdb does not know is not (the next test).
#[test]
fn a_bad_time_setting_in_gui_toml_is_a_config_error() {
    let dir = temp_dir("bad");
    let path = dir.join("gui.toml");
    for (toml, says) in [
        (
            "time_zone = 5\n",
            "time_zone must be an IANA time zone name",
        ),
        (
            "time_format = \"13h\"\n",
            "time_format must be \"12h\" or \"24h\"",
        ),
        (
            "time_zone_manual = \"yes\"\n",
            "time_zone_manual must be a boolean",
        ),
    ] {
        std::fs::write(&path, toml).expect("write gui.toml");
        let err = GuiConfig::load(&dir).expect_err(toml);
        assert!(
            matches!(err, ConfigError::InvalidValue(_)),
            "{toml}: {err:?}"
        );
        let text = rl_gui::bootstrap::settings_failure_text(&err, false);
        assert!(
            text.starts_with("Raptor Lite could not read its settings file (gui.toml):")
                && text.contains(says),
            "{toml}: {text}"
        );
    }

    std::fs::write(
        &path,
        "time_format = \"24h\"\ntime_zone_manual = true\ntime_zone = \"Asia/Tokyo\"\nfuture_key = 1\n",
    )
    .expect("write gui.toml");
    let mut cfg = GuiConfig::load(&dir).expect("good keys load");
    assert_eq!(cfg.time_format, TimeFormat::H24);
    assert!(cfg.time_zone_manual);
    assert_eq!(cfg.time_zone.as_deref(), Some("Asia/Tokyo"));
    cfg.time_format = TimeFormat::H12;
    cfg.save().expect("save");
    let text = std::fs::read_to_string(&path).expect("read back");
    assert!(text.contains("time_format = \"12h\""), "{text}");
    assert!(
        text.contains("future_key = 1"),
        "save() keeps unknown keys: {text}"
    );

    let defaults = GuiConfig::defaults(dir.clone());
    assert_eq!(defaults.time_format, TimeFormat::H12);
    assert!(!defaults.time_zone_manual);
    assert_eq!(defaults.time_zone, None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X24 (delta a5F2): a saved zone this machine's tzdb does not know (a
/// legacy link name a tzdata upgrade dropped, a data folder moved from the
/// bundled Windows tzdb) no longer fails the whole gui.toml. Before, the
/// start-failure window's only way on ("Start with default settings")
/// dropped every setting, the proxy included. Now that one key falls back
/// to the detected zone (the switch off) and every other key loads as
/// saved; the next save drops the dead name. Red before: `load` was
/// `InvalidValue("time_zone must be an IANA time zone name …")`.
#[test]
fn an_unknown_saved_zone_falls_back_to_the_detected_zone_and_keeps_the_rest() {
    let dir = temp_dir("gone-zone");
    let path = dir.join("gui.toml");
    std::fs::write(
        &path,
        "socks5 = \"socks5://127.0.0.1:9150\"\nsocks5_enabled = true\ntheme = \"dark\"\n\
         auto_lock_minutes = 25\ntime_format = \"24h\"\ntime_zone_manual = true\n\
         time_zone = \"Nowhere/Gone\"\n",
    )
    .expect("write gui.toml");
    let cfg = GuiConfig::load(&dir).expect("an unknown zone is no broken file");
    assert_eq!(cfg.time_zone, None, "the unknown zone is dropped");
    assert!(
        !cfg.time_zone_manual,
        "the detected zone: the switch is off"
    );
    assert_eq!(cfg.socks5.as_deref(), Some("socks5://127.0.0.1:9150"));
    assert!(cfg.socks5_enabled, "the proxy stays on");
    assert_eq!(cfg.theme, rl_gui::config::Theme::Dark);
    assert_eq!(cfg.auto_lock_minutes, 25);
    assert_eq!(cfg.time_format, TimeFormat::H24);

    cfg.save().expect("save");
    let text = std::fs::read_to_string(&path).expect("read back");
    assert!(
        !text.contains("Nowhere/Gone"),
        "the dead name is gone: {text}"
    );
    assert!(text.contains("socks5_enabled = true"), "{text}");

    // The switch off: the unknown zone is dropped, nothing else moves.
    std::fs::write(&path, "time_zone = \"Nowhere/Gone\"\ntheme = \"dark\"\n").expect("write");
    let cfg = GuiConfig::load(&dir).expect("loads");
    assert_eq!((cfg.time_zone, cfg.time_zone_manual), (None, false));
    assert_eq!(cfg.theme, rl_gui::config::Theme::Dark);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── the kit part ───────────────────────────────────────────────────────────

/// The callers that take a zone read the one effective zone too: the
/// futures "about <date>" (no pinned clock: the wall clock in the effective
/// zone) and the two-step reset note. Kiritimati (UTC+14) and Pago Pago
/// (UTC-11) are 25 hours apart, so their days differ at any wall-clock
/// time. The manual zone is set the way the settings VM sets it (the UI
/// tests above drive that VM).
#[test]
fn the_manual_zone_moves_the_lock_line_and_the_reset_note() {
    let _reset = ResetTime;
    format::reset_time_settings();
    let east = format::zone_by_id("Pacific/Kiritimati").expect("tzdb");
    let west = format::zone_by_id("Pacific/Pago_Pago").expect("tzdb");
    format::set_detected_zone(Some(west));

    let mut form = SendVm::new(Chain::Regtest);
    form.set_address(REGTEST_ADDR);
    form.set_amount("2");
    let mut sheet = ReviewVm::new(form.build_request().expect("request"), Chain::Regtest);
    sheet.set_future_open(true);
    sheet.set_blocks("1440");
    let detected_line = sheet.lock_line_text();
    assert!(detected_line.contains("about "), "{detected_line}");
    // TS is Nov 10, 10:30 in Pago Pago and Nov 11, 11:30 in Kiritimati.
    let note = reset_note(TS, ResetKind::Code);
    assert!(note.ends_with("on Nov 10, 2026"), "{note}");

    format::set_time_settings(false, Some(east));
    let manual_line = sheet.lock_line_text();
    assert_ne!(
        manual_line, detected_line,
        "the about date follows the manual zone"
    );
    let note = reset_note(TS, ResetKind::Code);
    assert!(note.ends_with("on Nov 11, 2026"), "{note}");

    format::set_time_settings(false, None);
    assert_eq!(
        sheet.lock_line_text(),
        detected_line,
        "off: the detected zone again"
    );
}

/// `KitSelect` in its host: named combobox; a click opens the list under it
/// (pushing what follows down) with the caret in the search line; Down/Up
/// move and clamp, Return picks, Escape closes; typing reports each edit; a
/// row click picks; "No matches" on an empty list; keyboard focus shows the
/// ring; a disabled select does not open, and disabling closes it.
#[test]
fn kit_select_opens_filters_and_picks_by_pointer_and_keyboard() {
    init_no_event_loop();
    let host = rl_gui::SelectHost::new().expect("host builds");
    host.show().expect("host shows");
    pump();
    let button = || by_label(&host, "Fruit", AccessibleRole::Combobox);
    assert_eq!(button().accessible_value().as_deref(), Some("Beta"));
    assert_eq!(button().accessible_enabled(), Some(true));
    assert!(!host.get_open());
    let closed_y = host.get_after_y();

    // Keyboard focus (Tab) shows the ring; a click does not.
    key(&host, Key::Tab);
    assert!(host.get_ring(), "Tab focus shows the ring");

    // Click: open, highlight on the current row, search line focused.
    button().mock_single_click(PointerEventButton::Left);
    pump();
    assert!(host.get_open());
    assert!(
        host.get_after_y() > closed_y,
        "the list opens in the page, pushing on"
    );
    assert_eq!(host.get_highlighted(), 1, "starts on the current row");
    assert!(
        find(&host, "Beta", AccessibleRole::RadioButton)
            .and_then(|r| r.accessible_checked())
            .unwrap_or(false),
        "the current row is checked"
    );
    key(&host, Key::DownArrow);
    key(&host, Key::DownArrow);
    assert_eq!(host.get_highlighted(), 2, "Down clamps at the end");
    for _ in 0..3 {
        key(&host, Key::UpArrow);
    }
    assert_eq!(host.get_highlighted(), 0, "Up clamps at the top");
    key(&host, Key::Return);
    assert_eq!(
        host.get_last_picked(),
        0,
        "Return picks the highlighted row"
    );
    assert!(!host.get_open());
    assert_eq!(host.get_after_y(), closed_y, "closed: no space kept");

    // Return on the (focused) button opens; Escape closes, no pick.
    host.set_last_picked(-1);
    key(&host, Key::Return);
    assert!(host.get_open());
    key(&host, Key::Escape);
    assert!(!host.get_open());
    assert_eq!(host.get_last_picked(), -1);

    // Typing: each edit is reported; the owner filters.
    button().mock_single_click(PointerEventButton::Left);
    pump();
    by_label(&host, "Search Fruit", AccessibleRole::TextInput).set_accessible_value("gam");
    pump();
    assert_eq!(host.get_last_search().as_str(), "gam");
    assert_eq!(host.get_search_count(), 1);
    assert_eq!(host.get_search().as_str(), "gam");
    host.set_options(slint::ModelRc::from(
        [slint::SharedString::from("Gamma")].as_slice(),
    ));
    pump();
    click(&host, "Gamma", AccessibleRole::RadioButton);
    assert_eq!(host.get_last_picked(), 0, "a row click picks");
    assert!(!host.get_open());

    // An empty list says so.
    host.set_options(slint::ModelRc::default());
    button().mock_single_click(PointerEventButton::Left);
    pump();
    assert!(find(&host, "No matches", AccessibleRole::Text).is_some());

    // Disabling closes it; a disabled select neither opens nor takes keys.
    host.set_disabled(true);
    pump();
    assert!(!host.get_open(), "disabling closes the list");
    assert_eq!(button().accessible_enabled(), Some(false));
    button().mock_single_click(PointerEventButton::Left);
    pump();
    assert!(!host.get_open(), "a disabled select does not open");
}

/// P6-W36 (delta review a5 F8): the ring follows KEYBOARD focus only. A
/// pointer close (a second click on the button) or a pointer pick (a row
/// click) gives the focus back to the button with no ring; a key pick
/// (Return) or a key close (Escape) shows it. Red: `close-list` / `pick`
/// called `button.focus()` after the click had cleared the flag, and the
/// programmatic focus-gained set it again (a ring after every pointer close).
#[test]
fn kit_select_draws_no_ring_after_a_pointer_close_or_pick() {
    init_no_event_loop();
    let host = rl_gui::SelectHost::new().expect("host builds");
    host.show().expect("host shows");
    pump();
    let button = || by_label(&host, "Fruit", AccessibleRole::Combobox);

    button().mock_single_click(PointerEventButton::Left);
    pump();
    assert!(host.get_open());
    button().mock_single_click(PointerEventButton::Left);
    pump();
    assert!(!host.get_open(), "a second click closes the list");
    assert!(!host.get_ring(), "no ring after a pointer close");

    button().mock_single_click(PointerEventButton::Left);
    pump();
    click(&host, "Gamma", AccessibleRole::RadioButton);
    assert_eq!(host.get_last_picked(), 2, "a row click picks");
    assert!(!host.get_open());
    assert!(!host.get_ring(), "no ring after a pointer pick");

    // The keyboard: Return picks the highlighted row, Escape closes; the
    // focus is back on the button with its ring each time.
    button().mock_single_click(PointerEventButton::Left);
    pump();
    key(&host, Key::Return);
    assert!(!host.get_open());
    assert!(host.get_ring(), "a key pick shows the ring");
    button().mock_single_click(PointerEventButton::Left);
    pump();
    assert!(host.get_open());
    key(&host, Key::Escape);
    assert!(!host.get_open());
    assert!(host.get_ring(), "a key close shows the ring");
}
