//! Security + About screens UI tests (P5-B3-2, PLAN §7.2): show words
//! (the password first, then the revealed rows, cleared when you leave —
//! decision 1), change password (old, new twice → `change_password`, a
//! wrong old refuses and clears — decision 2), the auto-lock minutes
//! (live validation → `gui.toml`, feeds `lock.rs` — decision 3) and the
//! About screen (version, the update check's tag, the release-notes link
//! ONLY for a verified `github.com/…/releases` URL — decision 4).
//!
//! Show-words / change-password use ONE real node-less Core (the
//! `ui_onboarding_import` pattern — a fresh regtest dir plus a fake
//! endpoint that regtest has no seeds to dial); the auto-lock and About
//! tests are node-less (`None` handle), asserting `gui.toml` and the VM.
//!
//! Closed lane: the tests seed passwords only through the `Security`
//! global's in-out fields (user input), and the BIP39 test vectors never
//! reach a wallet here — `create_wallet` generates its own words.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::core_guard::StopOnDrop;
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CoreError, CreateWallet, SecretString, UpdateInfo, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_gui::config::GuiConfig;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::PointerEventButton;

/// A temp data dir (removed best-effort at the end of each test).
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-security-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// One real node-less Core on a fresh regtest dir with a created wallet
/// (password `Bk3!tYw8#pQz`).
fn real_core(tag: &str) -> (CoreHandle, PathBuf) {
    let dir = temp_dir(tag);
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
    let (ctx, crx) = std::sync::mpsc::channel::<Result<WalletInfo, CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "security-test".into(),
                password: SecretString::new("Bk3!tYw8#pQz".to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = ctx.send(res.and_then(|r| r));
        },
    );
    crx.recv_timeout(Duration::from_secs(60))
        .expect("create_wallet returns")
        .expect("the wallet is created");
    (handle, dir)
}

/// Pump one event-loop pass so the queued `changed` handlers run (1.18.1:
/// change callbacks are NOT invoked immediately — they are queued and run
/// in a later iteration; `set_accessible_value` does not pump that pass).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// Drain the VM's pending `Core` results until `pred` holds (or 60 s).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let start = Instant::now();
    loop {
        let mut v = vm.lock().expect("vm lock");
        let _ = v.pump_results();
        if pred(&v) {
            return;
        }
        drop(v);
        std::thread::sleep(Duration::from_millis(25));
        if start.elapsed() > Duration::from_secs(60) {
            panic!("pump_until: the expected state was not reached within 60 s");
        }
    }
}

/// The app on `initial` wired to `handle` (a real Core or `None`) with
/// `cfg` seeded. The window is set large so the whole form fits in one
/// viewport (the test backend skips clipped elements when searching).
fn app_on(
    initial: Screen,
    handle: Option<CoreHandle>,
    cfg: GuiConfig,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    app_on_at(initial, handle, cfg, 1024.0, 1000.0)
}

/// `app_on` at an explicit logical window size — the fit tests size the
/// window to the card's requirement (1024x700 / 480-wide).
fn app_on_at(
    initial: Screen,
    handle: Option<CoreHandle>,
    cfg: GuiConfig,
    width: f32,
    height: f32,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    for _ in 0..8 {
        pump();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        handle,
        Duration::from_secs(600),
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

/// The element labelled `label` with role `role` (the kit components
/// self-label their gesture items — the test addresses the control, not
/// the screen instance).
fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

// ── Decisions 1 + 2: show words (the backup) and change password ───────
//
// ONE real Core for BOTH halves: the Core slot is process-wide (a second
// `LiveDriver::start` in the same test binary fails with "core is
// already started"), so the two halves run sequentially in one test.

#[test]
fn show_words_and_change_password_round_trip() {
    let (handle, dir) = real_core("security-core");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (this test
    // has no explicit stop; the guard is the stop).
    let _stop_guard = StopOnDrop::new(&handle);
    let (app, vm) = app_on(
        Screen::SettingsSecurity,
        Some(handle),
        GuiConfig::defaults(dir),
    );
    let sec = || app.global::<rl_gui::Security>();

    // Fresh screen: no words, no error, the password field empty.
    assert!(!sec().get_has_words());
    assert_eq!(sec().get_words_error().as_str(), "");
    assert_eq!(sec().get_words_password().as_str(), "");
    assert_eq!(sec().get_words().row_count(), 0);

    // No password: refused before any core call (validation error).
    sec().invoke_show_words_requested();
    pump();
    assert_eq!(
        sec().get_words_error().as_str(),
        "Enter your password first"
    );
    assert!(!sec().get_has_words());

    // A wrong password: the core refuses (WrongPassword) and the field
    // clears once the result lands.
    sec().set_words_password("wrong-password".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| !v.security().words_in_flight());
    assert!(!sec().get_has_words());
    assert!(
        sec().get_words_error().as_str().contains("Wrong password"),
        "the refusal shows: {:?}",
        sec().get_words_error().as_str()
    );
    assert_eq!(sec().get_words_password().as_str(), "", "the field cleared");

    // The right password: the words render (read-only rows), the field
    // clears, the warning line shows (static markup — the shot checks it).
    sec().set_words_password("Bk3!tYw8#pQz".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| v.security().has_words());
    assert!(sec().get_has_words());
    assert_eq!(sec().get_words_error().as_str(), "");
    assert!(sec().get_words().row_count() > 0, "the words render");
    assert_eq!(sec().get_words_password().as_str(), "", "the field cleared");

    // P6-UI2e: the revealed words render as the numbered grid (the six-row
    // scroll box is gone) — every cell is a content-info labelled
    // "word N: <word>". The wallet's own words (never a fixed vector) come
    // straight from the model the grid renders.
    let words = sec().get_words();
    let n = words.row_count();
    let first_label = format!("word 1: {}", words.row_data(0).unwrap_or_default());
    let first = ElementHandle::find_by_accessible_label(app.as_ref(), &first_label)
        .next()
        .expect("the first word cell renders");
    assert_eq!(first.accessible_role(), Some(AccessibleRole::ContentInfo));
    let last_label = format!("word {n}: {}", words.row_data(n - 1).unwrap_or_default());
    let last = ElementHandle::find_by_accessible_label(app.as_ref(), &last_label)
        .next()
        .expect("the last word cell renders");
    assert_eq!(last.accessible_role(), Some(AccessibleRole::ContentInfo));

    // P6-V14 (finding 020): the Hide row shows the countdown, and the real
    // "Hide words" button wipes the words: the grid goes, and the password
    // box and "Show words" come back — the box empty (one appended key
    // reads back alone).
    {
        use crate::support::input::{click, type_append};
        assert!(
            sec().get_hide_countdown().as_str().starts_with("Hides in "),
            "the countdown shows beside Hide words"
        );
        click(
            app.as_ref(),
            &by_label(app.as_ref(), "Hide words", AccessibleRole::Button),
        );
        pump();
        assert!(!sec().get_has_words(), "has-words is false after Hide");
        assert_eq!(sec().get_words().row_count(), 0, "the model wiped");
        assert!(
            !vm.lock().expect("vm lock").security().has_words(),
            "the VM copy wiped"
        );
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), &first_label)
                .next()
                .is_none(),
            "the grid is gone"
        );
        assert_eq!(
            sec().get_hide_countdown().as_str(),
            "",
            "the countdown is gone"
        );
        by_label(app.as_ref(), "Show words", AccessibleRole::Button);
        type_append(
            app.as_ref(),
            &by_label(app.as_ref(), "Your password", AccessibleRole::TextInput),
            "x",
        );
        pump();
        assert_eq!(
            sec().get_words_password().as_str(),
            "x",
            "the box was empty"
        );
    }
    // Show them again for the leave-wipe below (the password every time).
    sec().set_words_password("Bk3!tYw8#pQz".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| v.security().has_words());
    assert!(sec().get_has_words());

    // Leaving the screen: the words wipe (closed lane — decision 1).
    {
        vm.lock().expect("vm lock").navigate(Screen::Settings);
    }
    pump();
    assert!(!sec().get_has_words());
    assert_eq!(sec().get_words().row_count(), 0, "the model wiped");

    // Re-entering: a fresh VM — nothing leaks back.
    {
        vm.lock()
            .expect("vm lock")
            .navigate(Screen::SettingsSecurity);
    }
    pump();
    assert!(!sec().get_has_words());
    assert_eq!(sec().get_words().row_count(), 0);
    assert_eq!(sec().get_words_error().as_str(), "");

    // ── Change password (decision 2) ────────────────────────────────────
    // The SAME real Core (the slot is process-wide — one per binary):
    // old, then new twice → `Core::change_password`.

    // Validation: an empty old field refuses before any core call.
    sec().invoke_change_requested();
    pump();
    assert_eq!(
        sec().get_change_error().as_str(),
        "Enter your current password"
    );

    // A wrong old: the core refuses (WrongPassword); the fields clear
    // once the result lands and the password is unchanged (the next
    // success proves it with the original password).
    sec().set_old_password("not-the-password".into());
    sec().set_new_password("Cp2!xNv7#qLm".into());
    sec().set_confirm_password("Cp2!xNv7#qLm".into());
    sec().invoke_change_requested();
    pump_until(&vm, |v| !v.security().change_in_flight());
    assert!(
        sec().get_change_error().as_str().contains("Wrong password"),
        "the refusal shows: {:?}",
        sec().get_change_error().as_str()
    );
    assert_eq!(sec().get_old_password().as_str(), "", "the fields cleared");
    assert_eq!(sec().get_new_password().as_str(), "");
    assert_eq!(sec().get_confirm_password().as_str(), "");

    // The mismatch validation (fresh fields, a wrong pair). The three
    // edits' callbacks drain BEFORE the click (a real user types over
    // time — draining first keeps the validation line stable until the
    // next edit).
    sec().set_old_password("Bk3!tYw8#pQz".into());
    sec().set_new_password("Cp2!xNv7#qLm".into());
    sec().set_confirm_password("different".into());
    pump();
    sec().invoke_change_requested();
    assert_eq!(sec().get_change_error().as_str(), "Passwords do not match");

    // Editing the new field re-ran the checklist (live, P6-V20) with the
    // drained callbacks.
    assert!(sec().get_checks().ok, "the checklist passes");

    // The round trip: correct old, the new password twice.
    sec().set_confirm_password("Cp2!xNv7#qLm".into());
    pump(); // the confirm edit's callback queues the re-check
    sec().invoke_change_requested();
    pump_until(&vm, |v| !v.security().change_in_flight());
    // Success: the error is gone and the fields cleared.
    assert_eq!(
        sec().get_change_error().as_str(),
        "",
        "the change succeeded"
    );
    assert_eq!(sec().get_old_password().as_str(), "", "the fields cleared");

    // The change stuck: the NEW password now exports the words (and the
    // old one now refuses).
    sec().set_words_password("Bk3!tYw8#pQz".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| !v.security().words_in_flight());
    assert!(
        sec().get_words_error().as_str().contains("Wrong password"),
        "the old password no longer works"
    );
    sec().set_words_password("Cp2!xNv7#qLm".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| v.security().has_words());
    assert!(sec().get_has_words());
    assert_eq!(sec().get_words_error().as_str(), "");
}

// ── Decision 3: auto-lock minutes ──────────────────────────────────────

#[test]
fn auto_lock_minutes_validate_persist_and_apply() {
    let dir = temp_dir("auto-lock");
    let (app, vm) = app_on(
        Screen::SettingsSecurity,
        None,
        GuiConfig::defaults(dir.clone()),
    );
    let sec = || app.global::<rl_gui::Security>();

    // The default (10) seeds the field from gui.toml; the limit matches.
    assert_eq!(sec().get_auto_lock().as_str(), "10");
    assert_eq!(sec().get_auto_lock_error().as_str(), "");
    assert_eq!(
        vm.lock().expect("vm lock").auto_lock_limit(),
        Duration::from_secs(600)
    );

    // Out of range: the live error shows and nothing persists.
    sec().set_auto_lock("0".into());
    sec().invoke_auto_lock_edited("0".into());
    pump();
    assert_eq!(
        sec().get_auto_lock_error().as_str(),
        "Enter between 1 and 60 minutes"
    );
    assert_eq!(
        vm.lock().expect("vm lock").auto_lock_limit(),
        Duration::from_secs(600)
    );
    sec().set_auto_lock("61".into());
    sec().invoke_auto_lock_edited("61".into());
    pump();
    assert_eq!(
        sec().get_auto_lock_error().as_str(),
        "Enter between 1 and 60 minutes"
    );

    // In range: persists to gui.toml AND the lock takes effect at once.
    sec().set_auto_lock("45".into());
    sec().invoke_auto_lock_edited("45".into());
    pump();
    assert_eq!(sec().get_auto_lock_error().as_str(), "");
    let saved = GuiConfig::load(dir.as_path()).expect("gui.toml persists");
    assert_eq!(saved.auto_lock_minutes, 45, "gui.toml holds 45");
    assert_eq!(
        vm.lock().expect("vm lock").auto_lock_limit(),
        Duration::from_secs(45 * 60),
        "the idle limit feeds lock.rs"
    );

    // The boundary values accept (1 and 60).
    sec().set_auto_lock("1".into());
    sec().invoke_auto_lock_edited("1".into());
    pump();
    assert_eq!(sec().get_auto_lock_error().as_str(), "");
    sec().set_auto_lock("60".into());
    sec().invoke_auto_lock_edited("60".into());
    pump();
    assert_eq!(sec().get_auto_lock_error().as_str(), "");
}

// ── P6-X30: the Idle minutes box on entry ─────────────────────────────
//
// The `settings-security` ui-shot showed "0" and "Enter between 1 and 60
// minutes". These tests take the product's path: `gui.toml` through
// `GuiConfig::load` (the loader main.rs runs), Home, then the real rail
// pick and the Settings row (two clicks), and read what the box renders.

/// Loads `dir`'s `gui.toml`, opens Settings → Security through the rail
/// and the page's row, and returns what the Idle minutes box shows, whether
/// the auto-lock error line renders, and the value `gui.toml` holds after
/// the visit.
fn idle_minutes_on_entry(dir: &std::path::Path) -> (String, bool, u32) {
    let cfg = GuiConfig::load(dir).expect("gui.toml loads");
    let (app, _vm) = app_on(Screen::Home, None, cfg);
    by_label(app.as_ref(), "Settings", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump();
    by_label(app.as_ref(), "Security", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    // The VM's push and the box's `changed` handler run on later passes.
    for _ in 0..4 {
        pump();
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the two clicks land on Security"
    );
    let shown = by_label(app.as_ref(), "Idle minutes", AccessibleRole::TextInput)
        .accessible_value()
        .map(|v| v.to_string())
        .unwrap_or_default();
    let error_line = ElementHandle::find_by_accessible_label(app.as_ref(), "auto-lock error")
        .next()
        .is_some();
    let stored = GuiConfig::load(dir)
        .expect("gui.toml reloads")
        .auto_lock_minutes;
    (shown, error_line, stored)
}

#[test]
fn idle_minutes_box_shows_the_default_without_an_error() {
    // No gui.toml: a fresh install, the product default (10).
    let dir = temp_dir("idle-default");
    let (shown, error_line, stored) = idle_minutes_on_entry(&dir);
    assert_eq!(shown, "10", "the box shows the default");
    assert!(!error_line, "no auto-lock error line on entry");
    assert_eq!(stored, 10);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_minutes_box_shows_the_stored_value_without_an_error() {
    let dir = temp_dir("idle-stored");
    std::fs::write(dir.join("gui.toml"), "auto_lock_minutes = 15\n").expect("write gui.toml");
    let (shown, error_line, stored) = idle_minutes_on_entry(&dir);
    assert_eq!(shown, "15", "the box shows the stored value");
    assert!(!error_line, "no auto-lock error line on entry");
    assert_eq!(stored, 15, "a visit leaves the stored value as it was");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_minutes_box_never_shows_a_zero_from_gui_toml() {
    // A hand-edited 0 loads as 1 (P6-V19a): no file the product reads can
    // put the shot's "0" in the box.
    let dir = temp_dir("idle-zero");
    std::fs::write(dir.join("gui.toml"), "auto_lock_minutes = 0\n").expect("write gui.toml");
    let (shown, error_line, _) = idle_minutes_on_entry(&dir);
    assert_eq!(shown, "1", "0 loads as 1");
    assert!(!error_line, "no auto-lock error line on entry");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Decision 4: About (version, update check, the gated link) ─────────

#[test]
fn about_shows_the_version_and_hides_unverified_release_links() {
    let dir = temp_dir("about");
    let (app, vm) = app_on(Screen::About, None, GuiConfig::defaults(dir));
    let about = || app.global::<rl_gui::About>();

    // The version line shows this build (the static fact), plus the commit
    // when dist set RL_BUILD_COMMIT (finding 037).
    assert_eq!(
        about().get_version().as_str(),
        rl_gui::vm::about::display_version(
            env!("CARGO_PKG_VERSION"),
            option_env!("RL_BUILD_COMMIT")
        )
    );
    assert_eq!(about().get_update_tag().as_str(), "");
    assert_eq!(about().get_release_notes_url().as_str(), "");

    // A check with a non-github URL: the tag shows, the link hides
    // (decision 4: Fable 027/046 — never link anywhere but the repo's
    // releases page).
    {
        let mut v = vm.lock().expect("vm lock");
        v.about_mut().apply_update(Some(UpdateInfo {
            tag: "v0.2.0".into(),
            url: "https://evil.example.com/dl".into(),
            newer: true,
        }));
        v.sync_about();
    }
    assert_eq!(about().get_update_tag().as_str(), "v0.2.0");
    assert!(
        !about().get_update_newer(),
        "the newer hint follows the link's gate — a spoofed URL shows neither"
    );
    assert_eq!(
        about().get_release_notes_url().as_str(),
        "",
        "a non-github URL never renders as a link"
    );

    // A verified release-page URL renders.
    {
        let mut v = vm.lock().expect("vm lock");
        v.about_mut().apply_update(Some(UpdateInfo {
            tag: "v0.2.0".into(),
            url: "https://github.com/Vibin6up/raptor-lite/releases/tag/v0.2.0".into(),
            newer: true,
        }));
        v.sync_about();
    }
    assert_eq!(
        about().get_release_notes_url().as_str(),
        "https://github.com/Vibin6up/raptor-lite/releases/tag/v0.2.0",
        "the verified link shows"
    );
    assert!(
        about().get_update_newer(),
        "the verified newer release shows the hint"
    );

    // A failed check (None): the tag and link hide again.
    {
        let mut v = vm.lock().expect("vm lock");
        v.about_mut().apply_update(None);
        v.sync_about();
    }
    assert_eq!(about().get_update_tag().as_str(), "");
    assert_eq!(about().get_release_notes_url().as_str(), "");

    // The "Check for updates" button is the screen's one control (the
    // badge and license lines are static markup — the shot checks them).
    let _ = by_label(app.as_ref(), "Check for updates", AccessibleRole::Button);
}

// ── P6-UI2e: the numbered words grid (fits 1024x700; 2 columns at 480) ──

/// The official BIP39 128-bit zero-entropy vector (the published spec
/// example — the same twelve words the repo's shots parse; public data,
/// not a secret).
const VECTOR_12: [&str; 12] = [
    "abandon", "abandon", "abandon", "abandon", "abandon", "abandon", "abandon", "abandon",
    "abandon", "abandon", "abandon", "about",
];

/// 24 words from the vector (twelve, twice) — the grid's 4×6 case.
fn words_24() -> Vec<slint::SharedString> {
    (0..24)
        .map(|i| slint::SharedString::from(VECTOR_12[i % 12]))
        .collect()
}

/// Reveal 24 words straight through the global (node-less: the screen stays
/// read-only and the words never reach a wallet in this test). The VM's
/// security sync writes `has-words` from its own (empty) state whenever it
/// runs, so any deferred startup sync must be DRAINED before the reveal,
/// and nothing may advance the clock after it (no `pump()` after the set —
/// a later sync would revert the reveal).
fn reveal_24_words(app: &rl_gui::App) {
    // Settle the startup (window-size / deferred first-sync) timers.
    for _ in 0..16 {
        pump();
    }
    let sec = app.global::<rl_gui::Security>();
    sec.set_words(slint::ModelRc::new(slint::VecModel::from(words_24())));
    sec.set_has_words(true);
    assert!(sec.get_has_words(), "the reveal sticks");
    // Layout flush only — zero elapsed time, so no pending sync fires.
    slint::platform::update_timers_and_animations();
    assert!(sec.get_has_words(), "the reveal survives the layout flush");
}

/// The cell labelled for word `i` (0-based).
fn word_cell(app: &rl_gui::App, i: usize) -> ElementHandle {
    let words = app.global::<rl_gui::Security>().get_words();
    let w = words.row_data(i).unwrap_or_default();
    let label = format!("word {}: {}", i + 1, w);
    ElementHandle::find_by_accessible_label(app, &label)
        .next()
        .unwrap_or_else(|| panic!("the word {} cell renders ({label:?})", i + 1))
}

#[test]
fn words_grid_fits_1024x700_without_scrolling() {
    let dir = temp_dir("words-fit");
    let (app, _vm) = app_on_at(
        Screen::SettingsSecurity,
        None,
        GuiConfig::defaults(dir),
        1024.0,
        700.0,
    );
    reveal_24_words(&app);
    // The worst case (P6-UI2e-R F1): the auto-lock error line is up too —
    // an invalid minutes value, or the ui-shots world's 0 (the scenes switch
    // the idle lock off). The VM owns this field; the fixture writes it the
    // way `reveal_24_words` writes the words (this module is the frozen
    // click-rule 2 helper, P6-W6d).
    let sec = app.global::<rl_gui::Security>();
    sec.set_auto_lock_error("Enter between 1 and 60 minutes".into());
    slint::platform::update_timers_and_animations();
    let _ = by_label(&app, "auto-lock error", AccessibleRole::Text);

    // Every one of the 24 cells is inside the Flickable's VIEWPORT, not
    // just the window: the test backend reports a cell below the viewport
    // too (clipped in the render), so the window bound alone missed a
    // last row that sat between the viewport's bottom and the window's
    // (UI2e-R F1: grid bottom 696 against a 684 viewport, 700 window).
    let flick =
        ElementHandle::find_by_element_id(app.as_ref(), "SettingsSecurityScreen::form-flick")
            .next()
            .expect("the form-flick Flickable renders");
    let view_top = flick.absolute_position().y;
    let view_bottom = view_top + flick.size().height;
    // P6-V10: the page does not scroll at all — the kit bar (shown only
    // while the content is taller than the viewport) is absent.
    assert!(
        ElementHandle::find_by_element_id(app.as_ref(), "SettingsSecurityScreen::form-bar")
            .next()
            .is_none(),
        "no scroll bar at 1024x700 with 24 words and the error line up (the page fits)"
    );
    assert!(
        view_bottom <= 700.0 + 0.5,
        "the viewport sits inside the window: bottom={view_bottom:.1}"
    );
    for i in 0..24 {
        let cell = word_cell(&app, i);
        let pos = cell.absolute_position();
        let sz = cell.size();
        assert!(
            pos.x >= 0.0 && pos.y >= view_top - 0.5,
            "word {}'s top-left is inside the viewport: {pos:?} (top {view_top:.1})",
            i + 1
        );
        assert!(
            pos.x + sz.width <= 1024.0 + 0.5 && pos.y + sz.height <= view_bottom + 0.5,
            "word {}'s bottom-right is inside the viewport: pos={pos:?} size={sz:?} (bottom {view_bottom:.1})",
            i + 1
        );
    }

    // P6-V14 (finding 020): the Hide row sits above the grid, inside the
    // viewport too.
    let hide = by_label(&app, "Hide words", AccessibleRole::Button);
    let (hp, hs) = (hide.absolute_position(), hide.size());
    assert!(
        hp.y >= view_top - 0.5
            && hp.y + hs.height <= word_cell(&app, 0).absolute_position().y + 0.5,
        "Hide words is in the viewport, above the grid: {hp:?}"
    );

    // Six columns (P6-V10 — 4 rows, so the worst case fits under the
    // permanent top strip): the seventh word starts row two, directly under
    // the first, and words 2..6 run left to right along row one.
    let x = |i: usize| word_cell(&app, i).absolute_position().x;
    assert!(
        (x(6) - x(0)).abs() < 2.0,
        "words 1 and 7 share a column (6 cols): x1={:.1} x7={:.1}",
        x(0),
        x(6)
    );
    for i in 1..6 {
        assert!(
            x(i) > x(i - 1),
            "the columns run left to right: x{}={:.1} x{}={:.1}",
            i,
            x(i - 1),
            i + 1,
            x(i)
        );
    }

    // Nothing scrolls: the first heading still sits at the top of the
    // flick (a scroll offset would push it above the window top), and the
    // last cell's bottom edge (asserted above) is inside the window.
    let heading = by_label(&app, "Auto-lock", AccessibleRole::Text);
    assert!(
        heading.absolute_position().y >= -0.5,
        "no scroll offset: {:?}",
        heading.absolute_position()
    );
}

#[test]
fn words_grid_two_columns_at_480() {
    let dir = temp_dir("words-480");
    // 480 wide (the minimum window), tall enough that all twelve 2-column
    // rows render in one pass (the page scrolls there — the column count
    // is what is under test).
    let (app, _vm) = app_on_at(
        Screen::SettingsSecurity,
        None,
        GuiConfig::defaults(dir),
        480.0,
        1080.0,
    );
    reveal_24_words(&app);

    let x = |i: usize| word_cell(&app, i).absolute_position().x;
    assert!(
        x(1) - x(0) > 80.0,
        "the two columns are apart: x1={:.1} x2={:.1}",
        x(0),
        x(1)
    );
    assert!(
        x(2) < x(1) - 80.0,
        "word 3 wraps under word 1 (2 columns): x1={:.1} x2={:.1} x3={:.1}",
        x(0),
        x(1),
        x(2)
    );
}

#[test]
fn change_password_is_secondary_until_the_fields_are_filled() {
    let dir = temp_dir("change-secondary");
    let (app, _vm) = app_on_at(
        Screen::SettingsSecurity,
        None,
        GuiConfig::defaults(dir),
        1024.0,
        700.0,
    );
    let sec = || app.global::<rl_gui::Security>();

    // The button renders, and it is secondary while its fields are empty.
    by_label(app.as_ref(), "Change password", AccessibleRole::Button);
    assert!(
        !sec().get_change_fields_filled(),
        "empty fields → secondary"
    );

    sec().set_old_password("a-pass".into());
    pump();
    assert!(
        !sec().get_change_fields_filled(),
        "one field → still secondary"
    );
    sec().set_new_password("b-pass".into());
    pump();
    assert!(
        !sec().get_change_fields_filled(),
        "two fields → still secondary"
    );
    sec().set_confirm_password("b-pass".into());
    pump();
    assert!(
        sec().get_change_fields_filled(),
        "all three filled → primary"
    );

    // Clearing a field reverts it.
    sec().set_new_password("".into());
    pump();
    assert!(
        !sec().get_change_fields_filled(),
        "a cleared field → secondary again"
    );
}

// ── P6-V01 (Fable 001 / 009): the password boxes really clear ───────────

/// Change password, typed for real (key events into the three boxes), the
/// button clicked: the call takes the passwords and the three boxes are
/// EMPTY — proven by appending one key to each (a box still holding the old
/// text would report old + key). Node-less: the call itself answers "not
/// started"; the clear happens when the call is taken.
#[test]
fn change_password_boxes_are_empty_after_the_press() {
    use crate::support::input::{click, type_append, type_into};
    let dir = temp_dir("v01-change");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    let sec = || app.global::<rl_gui::Security>();

    let boxes = [
        "Current password",
        "New password",
        "Repeat the new password",
    ];
    type_into(
        app.as_ref(),
        &by_label(app.as_ref(), boxes[0], AccessibleRole::TextInput),
        "old-pass-typed-1",
    );
    for b in &boxes[1..] {
        type_into(
            app.as_ref(),
            &by_label(app.as_ref(), b, AccessibleRole::TextInput),
            "Fresh-Horse-Battery-77",
        );
    }
    pump();
    assert_eq!(sec().get_old_password().as_str(), "old-pass-typed-1");
    click(
        app.as_ref(),
        &by_label(app.as_ref(), "Change password", AccessibleRole::Button),
    );
    // The (node-less) call's answer lands — its one-shot clear runs too.
    pump_until(&vm, |v| !v.security().change_in_flight());
    pump();
    for b in boxes {
        assert_eq!(
            by_label(app.as_ref(), b, AccessibleRole::TextInput)
                .accessible_value()
                .as_deref(),
            Some(""),
            "{b}: a password box hands out no text"
        );
        type_append(
            app.as_ref(),
            &by_label(app.as_ref(), b, AccessibleRole::TextInput),
            "x",
        );
    }
    pump();
    assert_eq!(
        sec().get_old_password().as_str(),
        "x",
        "the old box was empty"
    );
    assert_eq!(
        sec().get_new_password().as_str(),
        "x",
        "the new box was empty"
    );
    assert_eq!(
        sec().get_confirm_password().as_str(),
        "x",
        "the repeat box was empty"
    );
}

/// A password typed into Settings → Security and left there (a rail pick
/// to Home): leaving the screen clears it, so coming back finds an empty
/// box.
#[test]
fn leaving_security_clears_a_typed_password() {
    use crate::support::input::{click, type_append, type_into};
    let dir = temp_dir("v01-leave");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    let sec = || app.global::<rl_gui::Security>();
    type_into(
        app.as_ref(),
        &by_label(app.as_ref(), "Current password", AccessibleRole::TextInput),
        "typed-and-left",
    );
    pump();
    assert_eq!(sec().get_old_password().as_str(), "typed-and-left");

    click(
        app.as_ref(),
        &by_label(app.as_ref(), "Home", AccessibleRole::ListItem),
    );
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert_eq!(sec().get_old_password().as_str(), "", "cleared on leaving");

    vm.lock()
        .expect("vm lock")
        .navigate(Screen::SettingsSecurity);
    pump();
    type_append(
        app.as_ref(),
        &by_label(app.as_ref(), "Current password", AccessibleRole::TextInput),
        "x",
    );
    pump();
    assert_eq!(sec().get_old_password().as_str(), "x", "the box was empty");
}

// ── P6-V14 (finding 020): the 5:00 auto-hide, focus loss, Escape ────────

/// Reveal the twelve vector words (public BIP39 data) through the VM's own
/// result arm — the path a real `Core::export_words` answer takes — so the
/// VM's zeroized copy, its clock and the UI model all hold them.
fn reveal_through_the_vm(vm: &Rc<Mutex<AppVm>>) {
    let mut v = vm.lock().expect("vm lock");
    let words: Vec<String> = VECTOR_12.iter().map(|w| (*w).to_owned()).collect();
    v.results_sender()
        .send(vm::VmResult::WordsExport(Ok(zeroize::Zeroizing::new(
            words,
        ))))
        .expect("the result queues");
    let _ = v.pump_results();
    assert!(v.security().has_words(), "the words are shown");
}

/// The words gone everywhere: the VM copy, the global, the grid and the
/// Hide row; the password box and "Show words" back.
fn assert_words_hidden(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    let sec = app.global::<rl_gui::Security>();
    assert!(
        !vm.lock().expect("vm lock").security().has_words(),
        "the VM copy wiped"
    );
    assert!(!sec.get_has_words(), "has-words is false");
    assert_eq!(sec.get_words().row_count(), 0, "the model wiped");
    assert_eq!(
        sec.get_hide_countdown().as_str(),
        "",
        "the countdown is gone"
    );
    slint::platform::update_timers_and_animations();
    assert!(
        ElementHandle::find_by_accessible_label(app, "Hide words")
            .next()
            .is_none(),
        "the Hide row is gone"
    );
    by_label(app, "Show words", AccessibleRole::Button);
    by_label(app, "Your password", AccessibleRole::TextInput);
}

#[test]
fn shown_words_hide_at_five_minutes_and_activity_does_not_extend_it() {
    let dir = temp_dir("v14-timer");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    let sec = || app.global::<rl_gui::Security>();
    reveal_through_the_vm(&vm);
    slint::platform::update_timers_and_animations();
    by_label(app.as_ref(), "Hide words", AccessibleRole::Button);
    assert_eq!(sec().get_hide_countdown().as_str(), "Hides in 5:00");
    assert_eq!(
        sec().get_hide_countdown_label().as_str(),
        "Words hide in 5 minutes"
    );
    assert!(!sec().get_hide_warning());
    let deadline = vm
        .lock()
        .expect("vm lock")
        .security()
        .words_deadline()
        .expect("the clock runs");
    let t0 = deadline - Duration::from_secs(300);

    // 1:30 in, then activity (a key, a pointer, a password edit): the
    // deadline does not move.
    {
        let mut v = vm.lock().expect("vm lock");
        v.on_words_tick(t0 + Duration::from_secs(90));
        v.note_activity();
        v.security_mut().words_password_edited();
        assert_eq!(
            v.security().words_deadline(),
            Some(deadline),
            "activity never extends it"
        );
    }
    assert_eq!(sec().get_hide_countdown().as_str(), "Hides in 3:30");
    assert_eq!(
        sec().get_hide_countdown_label().as_str(),
        "Words hide in 3 minutes"
    );

    // 4:59: still shown, the last-30-s warning look on.
    vm.lock()
        .expect("vm lock")
        .on_words_tick(t0 + Duration::from_secs(299));
    assert!(sec().get_has_words(), "shown at 4:59");
    assert_eq!(sec().get_hide_countdown().as_str(), "Hides in 0:01");
    assert!(sec().get_hide_warning());

    // 5:00: hidden.
    vm.lock()
        .expect("vm lock")
        .on_words_tick(t0 + Duration::from_secs(300));
    assert_words_hidden(app.as_ref(), &vm);
}

#[test]
fn losing_the_window_front_hides_the_words() {
    let dir = temp_dir("v14-focus");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    reveal_through_the_vm(&vm);
    // In front: nothing changes.
    vm.lock().expect("vm lock").on_window_front_changed(true);
    assert!(app.global::<rl_gui::Security>().get_has_words());
    // Another window in front (or minimized): hidden at once.
    vm.lock().expect("vm lock").on_window_front_changed(false);
    assert_words_hidden(app.as_ref(), &vm);
}

#[test]
fn escape_hides_the_words_first_then_goes_back() {
    use slint::platform::{Key, WindowEvent};
    let dir = temp_dir("v14-escape");
    let (app, vm) = app_on(Screen::Settings, None, GuiConfig::defaults(dir));
    vm.lock()
        .expect("vm lock")
        .navigate(Screen::SettingsSecurity);
    pump();
    reveal_through_the_vm(&vm);
    let esc = || {
        app.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        });
        app.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        });
        pump();
    };
    esc();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the first Escape stays on Security"
    );
    assert_words_hidden(app.as_ref(), &vm);
    esc();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Settings.discriminant(),
        "the second Escape goes back"
    );
}

/// P6-X54 (a5 Gemini F11): the words landing hide the password box that
/// had the focus (the user typed the password, then clicked "Show words":
/// a kit button's click leaves the focus where it was). The route-18 join
/// hands the focus to the root, so Escape keeps working: the first hides
/// the words, the next (after "Hide words") goes back. Red before: the
/// focus stayed in the hidden box, Slint dropped it with the Escape key,
/// and the words stayed shown until a click or Tab.
#[test]
fn escape_works_after_show_words_and_hide_words_take_the_focused_button() {
    use crate::support::input::{click, press_key};
    use slint::platform::Key;
    let dir = temp_dir("x54-security-focus");
    let (app, vm) = app_on(Screen::Settings, None, GuiConfig::defaults(dir));
    vm.lock()
        .expect("vm lock")
        .navigate(Screen::SettingsSecurity);
    pump();

    // The password typed into its box (a click puts the focus in it).
    click(
        app.as_ref(),
        &by_label(app.as_ref(), "Your password", AccessibleRole::TextInput),
    );
    press_key(app.as_ref(), "x");
    pump();
    assert_eq!(
        app.global::<rl_gui::Security>()
            .get_words_password()
            .as_str(),
        "x",
        "the focus is in the password box"
    );
    // Show words (the click leaves the focus in the box), then the words
    // land and the box hides.
    click(
        app.as_ref(),
        &by_label(app.as_ref(), "Show words", AccessibleRole::Button),
    );
    pump();
    reveal_through_the_vm(&vm);
    pump();
    assert!(
        app.get_root_focused(),
        "the root holds the focus once the box hides"
    );
    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the first Escape stays on Security"
    );
    assert_words_hidden(app.as_ref(), &vm);

    // Hide words (clicked: the focus stays on the root while the box comes
    // back), then Escape goes back.
    reveal_through_the_vm(&vm);
    pump();
    click(
        app.as_ref(),
        &by_label(app.as_ref(), "Hide words", AccessibleRole::Button),
    );
    pump();
    assert_words_hidden(app.as_ref(), &vm);
    assert!(
        app.get_root_focused(),
        "the root holds the focus once Hide words goes"
    );
    press_key(app.as_ref(), Key::Escape);
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Settings.discriminant(),
        "Escape goes back"
    );
}

// ── P6-V14 (finding 021): current, new, repeat in one column ────────────

fn assert_change_fields_stacked(w: f32, h: f32) {
    let dir = temp_dir(&format!("v14-stack-{w}"));
    let (app, _vm) = app_on_at(
        Screen::SettingsSecurity,
        None,
        GuiConfig::defaults(dir),
        w,
        h,
    );
    // At 480x360 the page scrolls (the testing backend yields only elements
    // in view): wheel down in small steps until all three boxes are in view.
    let ids = ["old-pw-field", "new-pw-field", "confirm-pw-field"];
    let found = |id: &str| {
        ElementHandle::find_by_element_id(app.as_ref(), &format!("SettingsSecurityScreen::{id}"))
            .next()
            .is_some()
    };
    let flick =
        ElementHandle::find_by_element_id(app.as_ref(), "SettingsSecurityScreen::form-flick")
            .next()
            .expect("the form-flick Flickable renders");
    for _ in 0..80 {
        if ids.iter().all(|id| found(id)) {
            break;
        }
        flick.scroll(0.0, -12.0);
        pump();
    }
    let field = |id: &str| {
        let e = ElementHandle::find_by_element_id(
            app.as_ref(),
            &format!("SettingsSecurityScreen::{id}"),
        )
        .next()
        .unwrap_or_else(|| panic!("{id} renders at {w}x{h}"));
        (e.absolute_position(), e.size())
    };
    let cur = field("old-pw-field");
    let new = field("new-pw-field");
    let rep = field("confirm-pw-field");
    for (name, f) in [("new", new), ("repeat", rep)] {
        assert!(
            (f.0.x - cur.0.x).abs() < 0.5,
            "{w}x{h}: {name} shares the current field's x ({:.1} vs {:.1})",
            f.0.x,
            cur.0.x
        );
        assert!(
            (f.1.width - cur.1.width).abs() < 0.5,
            "{w}x{h}: {name} shares the current field's width ({:.1} vs {:.1})",
            f.1.width,
            cur.1.width
        );
    }
    assert!(
        cur.0.y < new.0.y && new.0.y < rep.0.y,
        "{w}x{h}: top to bottom current, new, repeat (y {:.1}, {:.1}, {:.1})",
        cur.0.y,
        new.0.y,
        rep.0.y
    );
    assert!(
        cur.1.width <= 640.0 + 0.5,
        "{w}x{h}: the column is capped at content-max-form ({:.1})",
        cur.1.width
    );
    if w >= 1024.0 {
        // P6-V20: the checklist under "New password" pushed the Show-words
        // box down — wheel on until it is in view.
        for _ in 0..80 {
            if found("words-pw-field") {
                break;
            }
            flick.scroll(0.0, -12.0);
            pump();
        }
        let words_pw = field("words-pw-field");
        assert!(
            (words_pw.1.width - cur.1.width).abs() < 0.5,
            "the Show-words password box takes the column width ({:.1} vs {:.1})",
            words_pw.1.width,
            cur.1.width
        );
    }
}

#[test]
fn change_password_fields_stack_in_one_column_at_1024x700() {
    assert_change_fields_stacked(1024.0, 700.0);
}

#[test]
fn change_password_fields_stack_in_one_column_at_480x360() {
    assert_change_fields_stacked(480.0, 360.0);
}

// ── P6-X04 (closing review 121): a late Show-words result is dropped ────

fn vector_words() -> zeroize::Zeroizing<Vec<String>> {
    zeroize::Zeroizing::new(VECTOR_12.iter().map(|w| (*w).to_owned()).collect())
}

/// Post one result on the VM's channel and pump it.
fn deliver(vm: &Rc<Mutex<AppVm>>, r: vm::VmResult) {
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(r).expect("the result queues");
    assert!(vm.lock().expect("vm lock").pump_results());
}

fn assert_no_words_anywhere(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, why: &str) {
    let sec = app.global::<rl_gui::Security>();
    assert!(
        !vm.lock().expect("vm lock").security().has_words(),
        "{why}: the VM holds no words"
    );
    assert!(!sec.get_has_words(), "{why}: has-words is false");
    assert_eq!(sec.get_words().row_count(), 0, "{why}: the model is empty");
}

/// 121: the export's result lands after the user left Security. It is
/// thrown away: nothing in the VM, nothing in the Slint model.
#[test]
fn a_show_words_result_after_leaving_security_is_dropped() {
    let dir = temp_dir("x04-words-left");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    vm.lock().expect("vm lock").navigate(Screen::Settings);
    pump();
    deliver(&vm, vm::VmResult::WordsExport(Ok(vector_words())));
    assert_no_words_anywhere(app.as_ref(), &vm, "landed away from Security");
}

/// 121: the export's result lands after a lock. Dropped; after the unlock
/// the Security page comes back without words.
#[test]
fn a_show_words_result_after_a_lock_is_dropped() {
    let dir = temp_dir("x04-words-lock");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    vm.lock().expect("vm lock").lock_pressed();
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    deliver(&vm, vm::VmResult::WordsExport(Ok(vector_words())));
    assert_no_words_anywhere(app.as_ref(), &vm, "landed on the lock screen");

    deliver(&vm, vm::VmResult::Unlock(Ok(())));
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the unlock returns to Security"
    );
    assert_no_words_anywhere(app.as_ref(), &vm, "after the unlock");
    // The normal reveal still works on the page.
    deliver(&vm, vm::VmResult::WordsExport(Ok(vector_words())));
    assert!(vm.lock().expect("vm lock").security().has_words());
    assert_eq!(app.global::<rl_gui::Security>().get_words().row_count(), 12);
}

/// 121: a request of an earlier visit is dropped with its page. The user
/// asks for the words (the real button), leaves and comes back before the
/// answer lands: that answer must not show on the new visit. The next
/// answer (a fresh request) is taken as usual.
#[test]
fn a_show_words_result_of_an_earlier_visit_is_dropped() {
    use crate::support::input::{click, type_into};
    let dir = temp_dir("x04-words-revisit");
    let (app, vm) = app_on(Screen::SettingsSecurity, None, GuiConfig::defaults(dir));
    let sec = || app.global::<rl_gui::Security>();
    type_into(
        app.as_ref(),
        &by_label(app.as_ref(), "Your password", AccessibleRole::TextInput),
        "any-password",
    );
    click(
        app.as_ref(),
        &by_label(app.as_ref(), "Show words", AccessibleRole::Button),
    );
    // Node-less: the answer (a refusal) is already on the channel, unpumped.
    assert!(
        vm.lock().expect("vm lock").security().words_in_flight(),
        "the request is in flight"
    );
    vm.lock().expect("vm lock").navigate(Screen::Settings);
    vm.lock()
        .expect("vm lock")
        .navigate(Screen::SettingsSecurity);
    assert!(vm.lock().expect("vm lock").pump_results());
    assert_eq!(
        sec().get_words_error().as_str(),
        "",
        "the earlier visit's answer shows nothing on this one"
    );
    assert_no_words_anywhere(app.as_ref(), &vm, "the earlier answer");

    deliver(&vm, vm::VmResult::WordsExport(Ok(vector_words())));
    assert!(
        vm.lock().expect("vm lock").security().has_words(),
        "exactly one result was dropped: the next one is taken"
    );
}
