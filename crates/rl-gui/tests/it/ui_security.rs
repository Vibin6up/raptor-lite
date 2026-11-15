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

/// A temp data dir (removed best-effort at the end of each test).
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-security-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// One real node-less Core on a fresh regtest dir with a created wallet
/// (password `backup-test-1`).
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
                password: SecretString::new("backup-test-1".to_owned()),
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
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1000.0,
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
    sec().set_words_password("backup-test-1".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| v.security().has_words());
    assert!(sec().get_has_words());
    assert_eq!(sec().get_words_error().as_str(), "");
    assert!(sec().get_words().row_count() > 0, "the words render");
    assert_eq!(sec().get_words_password().as_str(), "", "the field cleared");

    // P5-V N-a: the revealed words overflow the bounded card (24 rows × s5
    // vs the s8*3 card), so the list's own scrollbar indicator shows —
    // Theme.scrollbar-thumb, 2 px wide, inside the card's 112 px track
    // (the fluent bar's 8 %-alpha thumb is unreadable in dark).
    let words_thumb = ElementHandle::find_by_element_id(
        app.as_ref(),
        "SettingsSecurityScreen::words-scroll-thumb",
    )
    .next()
    .expect("the words list's scrollbar thumb");
    let tsz = words_thumb.size();
    assert!(
        tsz.width > 1.0 && tsz.width <= 2.5,
        "a thin indicator: {tsz:?}"
    );
    assert!(
        tsz.height >= 15.9 && tsz.height <= 112.1,
        "the thumb in its track: {tsz:?}"
    );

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
    sec().set_new_password("changed-pass-2".into());
    sec().set_confirm_password("changed-pass-2".into());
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
    sec().set_old_password("backup-test-1".into());
    sec().set_new_password("changed-pass-2".into());
    sec().set_confirm_password("different".into());
    pump();
    sec().invoke_change_requested();
    assert_eq!(sec().get_change_error().as_str(), "Passwords do not match");

    // Editing the new field recomputed the strength hint (live, P5-A2-1)
    // with the drained callbacks.
    assert!(
        !sec().get_strength_hint().as_str().is_empty(),
        "the hint shows"
    );

    // The round trip: correct old, the new password twice.
    sec().set_confirm_password("changed-pass-2".into());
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
    sec().set_words_password("backup-test-1".into());
    sec().invoke_show_words_requested();
    pump_until(&vm, |v| !v.security().words_in_flight());
    assert!(
        sec().get_words_error().as_str().contains("Wrong password"),
        "the old password no longer works"
    );
    sec().set_words_password("changed-pass-2".into());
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

// ── Decision 4: About (version, update check, the gated link) ─────────

#[test]
fn about_shows_the_version_and_hides_unverified_release_links() {
    let dir = temp_dir("about");
    let (app, vm) = app_on(Screen::About, None, GuiConfig::defaults(dir));
    let about = || app.global::<rl_gui::About>();

    // The version line shows this build (the static fact).
    assert_eq!(about().get_version().as_str(), env!("CARGO_PKG_VERSION"));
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
            url: "https://github.com/inodezRW/raptor-lite/releases/tag/v0.2.0".into(),
            newer: true,
        }));
        v.sync_about();
    }
    assert_eq!(
        about().get_release_notes_url().as_str(),
        "https://github.com/inodezRW/raptor-lite/releases/tag/v0.2.0",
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
