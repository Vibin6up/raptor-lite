//! P6-MT1c (the owner's Windows test, FINDINGS M1 / M8 / M14): the Settings pages
//! and the remaining onboarding screens show the kit scrollbar (cookbook pattern
//! 30) while their content is taller than the window; Enter in the lock screen's
//! password box unlocks exactly as the Unlock button does; the Settings subpages
//! carry a Back control (KitPageHeader) that lands where Escape lands.
//!
//! Each scrolling screen gets the same two checks (P6-MT1b's shape): at 480x360
//! the bar renders beside the page Flickable (level with its viewport, at the
//! screen's right edge) and a pointer wheel-scroll on the Flickable brings the
//! screen's last element fully into view with the thumb at the bottom of its
//! travel; at 1024x700 the content fits, so no bar and the last element shows
//! unscrolled. The test backend skips invisible items, so a hidden bar
//! (`visible: shown`) is simply not found by its element id.
//!
//! Node-less (no `Core`), except the lock test: it needs a real vault to check
//! a password against (a regtest `LiveDriver` with no node — the `ui_lock`
//! shape). Its password is a test constant, never printed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CreateWallet, SecretString};
use rl_core::driver::LiveDriver;
use rl_gui::App;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize, WindowSize};

/// One event-loop pass so queued `changed` handlers and the router mirror
/// settle (size changes and wheel scrolls do not pump their own pass).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// A fresh app + node-less VM rooted at `initial` with the window at `(w, h)`
/// logical px (the `ui_nav::setup_at` boot).
fn app_at(initial: Screen, w: f32, h: f32) -> (Rc<App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: w,
        height: h,
    }));
    for _ in 0..8 {
        pump();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600), // auto-lock never trips in these tests
        initial,
    )));
    {
        vm.lock().expect("vm lock").start();
    }
    vm::wire(&app, &vm);
    for _ in 0..10 {
        pump();
    }
    assert_eq!(
        app.get_route_mirror(),
        initial.discriminant(),
        "root settled"
    );
    (app, vm)
}

/// The element with this qualified id, if it renders (visible, not clipped
/// away entirely).
fn find_id(app: &App, id: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_element_id(app, id).next()
}

/// The element with this qualified id (panics with context when absent).
fn by_id(app: &App, id: &str) -> ElementHandle {
    find_id(app, id).unwrap_or_else(|| panic!("element {id:?} renders"))
}

/// The element labelled `label` with role `role`, if it renders (the role
/// disambiguates a Settings row from a same-labelled page title).
fn find_label(app: &App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).find(|e| e.accessible_role() == Some(role))
}

/// The element labelled `label` with role `role` (panics when absent).
fn by_label(app: &App, label: &str, role: AccessibleRole) -> ElementHandle {
    find_label(app, label, role).unwrap_or_else(|| panic!("no {role:?} labelled {label:?} renders"))
}

/// One logical key through the window (the `ui_nav` / `ui_lock` path).
fn key(app: &App, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

/// How a screen's last element is found.
#[derive(Clone, Copy)]
enum Last {
    /// By accessible label + role.
    Label(&'static str, AccessibleRole),
    /// By qualified element id.
    Id(&'static str),
}

/// One scrolling screen: its route, its page Flickable, its kit scrollbar and
/// the last element of its scroll content.
#[derive(Clone, Copy)]
struct Page {
    screen: Screen,
    flick: &'static str,
    bar: &'static str,
    last: Last,
}

const SETTINGS: Page = Page {
    screen: Screen::Settings,
    flick: "SettingsScreen::form-flick",
    bar: "SettingsScreen::form-bar",
    last: Last::Label("Save services", AccessibleRole::Button),
};

const NETWORK: Page = Page {
    screen: Screen::SettingsNetwork,
    flick: "SettingsNetworkScreen::flick",
    bar: "SettingsNetworkScreen::flick-bar",
    last: Last::Label("Saving reconnects the network", AccessibleRole::Text),
};

const SECURITY: Page = Page {
    screen: Screen::SettingsSecurity,
    flick: "SettingsSecurityScreen::form-flick",
    bar: "SettingsSecurityScreen::form-bar",
    last: Last::Label("Show words", AccessibleRole::Button),
};

const ABOUT: Page = Page {
    screen: Screen::About,
    flick: "AboutScreen::about-flick",
    bar: "AboutScreen::about-bar",
    last: Last::Id("AboutScreen::slint-badge"),
};

const IMPORT: Page = Page {
    screen: Screen::OnboardingImport,
    flick: "OnboardingImportScreen::steps-scroll",
    bar: "OnboardingImportScreen::steps-bar",
    // P6-X135: the buttons are in the fixed bar; the mode cards end the scroll.
    last: Last::Id("ModeCards::private-card"),
};

const RESTORE: Page = Page {
    screen: Screen::OnboardingRestore,
    flick: "OnboardingRestoreScreen::steps-scroll",
    bar: "OnboardingRestoreScreen::steps-bar",
    // The mode cards are the column's last row (side by side, one height).
    last: Last::Id("ModeCards::private-card"),
};

fn find_last(app: &App, last: Last) -> Option<ElementHandle> {
    match last {
        Last::Label(label, role) => find_label(app, label, role),
        Last::Id(id) => find_id(app, id),
    }
}

/// Whether `e` lies fully inside `flick`'s viewport and inside the window
/// (half a pixel of rounding either way).
fn fully_inside(e: &ElementHandle, flick: &ElementHandle, window_h: f32) -> bool {
    let (p, s) = (e.absolute_position(), e.size());
    let (fp, fs) = (flick.absolute_position(), flick.size());
    p.y >= fp.y - 0.5
        && p.y + s.height <= fp.y + fs.height + 0.5
        && p.y + s.height <= window_h + 0.5
        && s.height > 0.0
}

/// The bar's thumb (the KitScrollbar's own `thumb` element).
fn thumb_of(bar: &ElementHandle) -> ElementHandle {
    bar.query_descendants()
        .match_id("KitScrollbar::thumb")
        .find_first()
        .expect("the bar's thumb renders")
}

/// At the minimum window the content is taller than the viewport: the bar
/// renders level with the Flickable's viewport at the screen's right edge,
/// its thumb at the top; the last element starts out of view; a pointer
/// wheel-scroll on the Flickable moves the thumb to the bottom of its travel
/// and brings the last element fully into view (inside the viewport AND the
/// window).
fn assert_bar_scrolls_to_last(p: Page) {
    assert_bar_scrolls_to_last_at(p, 480.0, 360.0);
}

/// The same check at any window size (P6-V20: Import, Restore and Security
/// overflow at 1024x700 too once the password checklist is there).
fn assert_bar_scrolls_to_last_at(p: Page, w: f32, h: f32) {
    let (app, _vm) = app_at(p.screen, w, h);
    let flick = by_id(&app, p.flick);
    let bar = find_id(&app, p.bar).unwrap_or_else(|| {
        panic!(
            "{}: the bar shows at {w}x{h} (the content is taller than the viewport)",
            p.bar
        )
    });
    let (fp, fs) = (flick.absolute_position(), flick.size());
    let (bp, bs) = (bar.absolute_position(), bar.size());
    assert!(
        (bp.y - fp.y).abs() < 1.0 && (bs.height - fs.height).abs() < 1.0,
        "{}: the track spans the Flickable's viewport (bar y {:.1} h {:.1}, flick y {:.1} h {:.1})",
        p.bar,
        bp.y,
        bs.height,
        fp.y,
        fs.height
    );
    assert!(
        (bp.x + bs.width - w).abs() < 1.0,
        "{}: the bar sits at the screen's right edge (right {:.1})",
        p.bar,
        bp.x + bs.width
    );
    assert!(
        bp.y + bs.height <= h + 0.5,
        "{}: the track ends inside the window (bottom {:.1})",
        p.bar,
        bp.y + bs.height
    );
    let t = thumb_of(&bar);
    assert!(
        (t.absolute_position().y - bp.y).abs() < 1.0,
        "{}: the thumb starts at the top",
        p.bar
    );
    assert!(
        !find_last(&app, p.last).is_some_and(|e| fully_inside(&e, &flick, h)),
        "{}: the last element starts out of view",
        p.flick
    );

    // Wheel-scroll the Flickable (negative delta scrolls down in 1.18) until
    // the thumb rests at the bottom of its travel.
    let track_bottom = bp.y + bs.height;
    let mut at_bottom = false;
    for _ in 0..60 {
        let t = thumb_of(&bar);
        if (t.absolute_position().y + t.size().height - track_bottom).abs() < 1.0 {
            at_bottom = true;
            break;
        }
        flick.scroll(0.0, -120.0);
        pump();
    }
    assert!(
        at_bottom,
        "{}: a pointer scroll moves the thumb to the bottom of its travel",
        p.bar
    );
    // P6-AS9b: the thumb's last pixel is several pixels of a long page: one
    // more notch ends the scroll (a no-op at the end).
    flick.scroll(0.0, -120.0);
    pump();
    let last = find_last(&app, p.last)
        .unwrap_or_else(|| panic!("{}: the last element renders after scrolling", p.flick));
    assert!(
        fully_inside(&last, &flick, h),
        "{}: the last element is fully in view at the end of the scroll ({:?} {:?}; viewport y {:.1} h {:.1})",
        p.flick,
        last.absolute_position(),
        last.size(),
        fp.y,
        fs.height
    );
}

/// At the design size the content fits: no bar, and the last element shows
/// unscrolled.
fn assert_fits_without_bar(p: Page) {
    let h = 700.0;
    let (app, _vm) = app_at(p.screen, 1024.0, h);
    assert!(
        find_id(&app, p.bar).is_none(),
        "{}: no bar at 1024x700 (the content fits)",
        p.bar
    );
    let flick = by_id(&app, p.flick);
    let last = find_last(&app, p.last)
        .unwrap_or_else(|| panic!("{}: the last element renders unscrolled", p.flick));
    assert!(
        fully_inside(&last, &flick, h),
        "{}: the last element is fully in view unscrolled",
        p.flick
    );
}

/// A screen without a page scroll: at the minimum window its last element
/// sits fully inside the window and no scrollbar renders.
fn assert_fits_minimum_window(screen: Screen, label: &str, role: AccessibleRole) {
    let (w, h) = (480.0, 360.0);
    let (app, _vm) = app_at(screen, w, h);
    let e = by_label(&app, label, role);
    let (p, s) = (e.absolute_position(), e.size());
    assert!(
        p.y >= -0.5 && p.y + s.height <= h + 0.5 && p.x >= -0.5 && p.x + s.width <= w + 0.5,
        "{screen:?}: {label:?} fits the 480x360 window ({p:?} {s:?})"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "scroll position")
            .next()
            .is_none(),
        "{screen:?}: no scrollbar (nothing scrolls)"
    );
}

// ── M1: the bar on every page that scrolls ─────────────────────────────────

#[test]
fn settings_shows_the_bar_and_scrolls_to_save_services_at_480x360() {
    assert_bar_scrolls_to_last(SETTINGS);
}

/// The Settings root's sections are taller than the design window too, so the
/// bar shows at 1024x700 as well (the rule is "shown exactly when the content
/// overflows", not "only at the minimum").
#[test]
fn settings_shows_the_bar_at_1024x700_too_its_sections_overflow() {
    let (app, _vm) = app_at(SETTINGS.screen, 1024.0, 700.0);
    let bar = find_id(&app, SETTINGS.bar).expect("the settings bar shows at 1024x700");
    let flick = by_id(&app, SETTINGS.flick);
    assert!(
        (bar.size().height - flick.size().height).abs() < 1.0,
        "the track spans the form's viewport"
    );
}

#[test]
fn settings_network_shows_the_bar_and_scrolls_to_its_last_line_at_480x360() {
    assert_bar_scrolls_to_last(NETWORK);
}

#[test]
fn settings_network_fits_1024x700_without_the_bar() {
    assert_fits_without_bar(NETWORK);
}

#[test]
fn settings_security_shows_the_bar_and_scrolls_to_show_words_at_480x360() {
    assert_bar_scrolls_to_last(SECURITY);
}

#[test]
fn settings_security_shows_the_bar_and_scrolls_to_show_words_at_1024x700() {
    // P6-V20: the password checklist made the form taller than 1024x700
    // (M1/M7: a bar whenever the content is taller; scrolling reaches the end).
    assert_bar_scrolls_to_last_at(SECURITY, 1024.0, 700.0);
}

/// P6-L9: in a narrow, very tall window the form takes the height it needs. It stopped
/// at the height its texts have before they wrap and cut the last button.
#[test]
fn settings_security_shows_its_last_button_whole_at_480x1900() {
    let (app, _vm) = app_at(SECURITY.screen, 480.0, 1900.0);
    assert!(find_id(&app, SECURITY.bar).is_none(), "no bar: it all fits");
    let last = by_label(&app, "Turn 2FA ON", AccessibleRole::Button);
    assert!(fully_inside(&last, &by_id(&app, SECURITY.flick), 1900.0));
}

#[test]
fn about_shows_the_bar_and_scrolls_to_the_slint_badge_at_480x360() {
    assert_bar_scrolls_to_last(ABOUT);
}

#[test]
fn about_fits_1024x700_without_the_bar() {
    assert_fits_without_bar(ABOUT);
}

/// The new About Flickable keeps the page's top-packed look at the design
/// size: a Flickable centres a child shorter than its viewport, so the
/// column is pinned to the viewport's top (the version right under the header:
/// the column's first line since P6-BRAND's order, the owner, 11-22).
#[test]
fn about_column_starts_at_the_top_of_its_viewport_at_1024x700() {
    let (app, _vm) = app_at(Screen::About, 1024.0, 700.0);
    let flick = by_id(&app, ABOUT.flick);
    let first = by_id(&app, "AboutScreen::version-t");
    let (fy, ny) = (flick.absolute_position().y, first.absolute_position().y);
    assert!(
        (ny - fy).abs() < 1.0,
        "the column starts at the viewport's top (version y {ny:.1}, viewport y {fy:.1})"
    );
}

#[test]
fn import_shows_the_bar_and_scrolls_to_the_mode_cards_at_480x360() {
    assert_bar_scrolls_to_last(IMPORT);
}

#[test]
fn import_shows_the_bar_and_scrolls_to_the_mode_cards_at_1024x700() {
    // P6-V20: the checklist and the no-words sentence overflow 1024x700.
    assert_bar_scrolls_to_last_at(IMPORT, 1024.0, 700.0);
}

#[test]
fn restore_shows_the_bar_and_scrolls_to_the_mode_cards_at_480x360() {
    assert_bar_scrolls_to_last(RESTORE);
}

#[test]
fn restore_shows_the_bar_and_scrolls_to_the_mode_cards_at_1024x700() {
    // P6-V20: the checklist overflows 1024x700.
    assert_bar_scrolls_to_last_at(RESTORE, 1024.0, 700.0);
}

#[test]
fn lock_fits_480x360_without_a_scroll() {
    assert_fits_minimum_window(Screen::Lock, "Unlock", AccessibleRole::Button);
}

// Welcome no longer fits 480x360 without a scroll: its fourth choice
// ("Restore from a backup file") was cut off there, so the page scrolls with
// the bar (P6-X59) — see ui_scrollbars_main.rs, `welcome_shows_the_bar_…`.

// ── M14: Back on the Settings subpages lands where Escape lands ────────────

/// On each Settings subpage (Network, Security, About — reached by a click on
/// its Settings row) the page header's Back lands exactly where Escape lands:
/// the Settings root.
fn assert_back_lands_where_escape_lands(w: f32, h: f32) {
    let pages: [(&str, Screen, &str); 3] = [
        ("Network and peers", Screen::SettingsNetwork, "Network"),
        ("Security", Screen::SettingsSecurity, "Security"),
        ("About", Screen::About, "About"),
    ];
    let (app, _vm) = app_at(Screen::Settings, w, h);
    for (row, screen, title) in pages {
        // Escape first: where it lands is where Back must land.
        by_label(&app, row, AccessibleRole::ListItem).mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(app.get_route_mirror(), screen.discriminant(), "{row} opens");
        key(&app, Key::Escape);
        pump();
        let escape_lands = app.get_route_mirror();
        assert_eq!(
            escape_lands,
            Screen::Settings.discriminant(),
            "{row}: Escape returns to Settings ({w}x{h})"
        );

        by_label(&app, row, AccessibleRole::ListItem).mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            screen.discriminant(),
            "{row} opens again"
        );
        // The page header: Back + the page title.
        let _ = by_label(&app, title, AccessibleRole::Text);
        by_label(&app, "Back", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
        pump();
        assert_eq!(
            app.get_route_mirror(),
            escape_lands,
            "{row}: Back lands where Escape lands ({w}x{h})"
        );
        assert!(
            !app.get_can_go_back_mirror(),
            "{row}: back at the Settings root ({w}x{h})"
        );
    }
}

#[test]
fn back_on_each_settings_subpage_lands_where_escape_lands_at_1024x700() {
    assert_back_lands_where_escape_lands(1024.0, 700.0);
}

#[test]
fn back_on_each_settings_subpage_lands_where_escape_lands_at_480x360() {
    assert_back_lands_where_escape_lands(480.0, 360.0);
}

// ── M8: Return in the lock screen's password box unlocks ──────────────────

/// The vault password for this test's wallet (a test constant, never printed).
const LOCK_WORD: &str = "Mt1!cLq7#vXz";

/// Stops the process-wide Core slot even when an assertion fails, so a red
/// run of this test cannot cascade into "core is already started" in the
/// next Core test of the binary.
struct StopOnDrop(Option<CoreHandle>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.stop();
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&p).expect("test temp dir");
    p
}

/// Drain the VM's pending `Core` results until `pred` holds (or 30 s).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let done = pred(&v);
        let _ = v.pump_results();
        drop(v);
        if done {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "pump_until: the expected state was not reached within 30 s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The lock screen's password box (the KitField's text input).
fn password_box(app: &App) -> ElementHandle {
    by_label(app, "Password", AccessibleRole::TextInput)
}

/// FINDINGS M8: with the focus IN the password box (a pointer click puts it
/// there, as the user's does), Return unlocks exactly as the Unlock button:
/// a wrong password shows the error and stays locked, the right one unlocks
/// and returns to where the user was. (The box's text input takes Return
/// itself — `accepted` — so the screen's own Return binding never saw it.)
#[test]
fn return_in_the_password_box_unlocks_like_the_button() {
    init_no_event_loop();

    // A wallet with a known vault password on a fresh regtest dir, locked.
    // A fake endpoint: regtest has no seeds and nothing dials it.
    let dir = temp_dir("mt1c-lock");
    let (core, driver) = LiveDriver::start(
        CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 4,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        },
        Some(vec![("127.0.0.1".to_string(), 18447)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let stop_guard = StopOnDrop(Some(handle.clone()));
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "mt1c-lock".to_owned(),
                password: SecretString::new(LOCK_WORD.to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    assert!(
        rx.recv_timeout(Duration::from_secs(60))
            .expect("create result arrives")
            .is_ok(),
        "create_wallet succeeds"
    );
    let (tx, rx) = mpsc::channel();
    handle.call(
        |core, rt| rt.block_on(core.lock()),
        move |res| {
            let _ = tx.send(res);
        },
    );
    assert!(
        rx.recv_timeout(Duration::from_secs(30))
            .expect("lock result arrives")
            .is_ok(),
        "the wallet locks"
    );

    // The app on Home, then the lock screen.
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::Home,
    )));
    {
        vm.lock().expect("vm lock").start();
    }
    vm::wire(&app, &vm);
    {
        vm.lock().expect("vm lock").show_lock();
    }
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());

    // Wrong password + Return in the box: the error shows, still locked.
    let pw = password_box(&app);
    pw.mock_single_click(PointerEventButton::Left);
    pw.set_accessible_value("definitely-wrong");
    key(&app, Key::Return);
    pump_until(&vm, |v| !v.unlock_in_flight());
    pump();
    assert_eq!(
        app.global::<rl_gui::Lock>().get_error().as_str(),
        "Wrong password",
        "Return tried the password (the wrong one shows the error)"
    );
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    assert!(!vm.lock().expect("vm lock").is_unlocked());

    // Right password + Return in the box: unlocked, back on Home.
    let pw = password_box(&app);
    pw.mock_single_click(PointerEventButton::Left);
    pw.set_accessible_value(LOCK_WORD);
    key(&app, Key::Return);
    pump_until(&vm, |v| !v.unlock_in_flight());
    pump();
    assert!(
        vm.lock().expect("vm lock").is_unlocked(),
        "Return with the right password unlocks"
    );
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "unlock returns to where you were"
    );

    drop(stop_guard);
    let _ = std::fs::remove_dir_all(&dir);
}
