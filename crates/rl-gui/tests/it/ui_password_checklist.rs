//! P6-V20 (finding 064 DECIDED, cards 3-5): the password checklist on all
//! four places a new password is set (Create, Restore from words, Import,
//! Change password), Save gated on Core's rule, the old "Short / OK /
//! Strong" hint gone, the existing-wallet notice after an unlock whose
//! password fails today's rule, and the import screen's no-words sentence.
//!
//! Node-less (`None` handle): the checklist is the VM running rl-core's own
//! `password_rule::check` on every edit, so no Core is needed. Every
//! password is TYPED into the real box (key events) and every press is a
//! real click on an enabled control (finding 010).
//!
//! Closed lane: the passwords here are test constants; no assertion message
//! repeats one.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::password_rule;
use rl_gui::config::GuiConfig;
use rl_gui::vm::password_checklist::{TOO_COMMON, WEAK_SECURITY_LINE, WEAK_UNLOCK_NOTICE};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, VmResult};
use slint::ComponentHandle;

use crate::support::input::{click, type_into};

const STRONG: &str = "Gu7$hYp2!kMz";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-v20-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&p).expect("temp dir");
    p
}

fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// The app on `initial`, node-less, at `w`x`h`.
fn app_at(initial: Screen, w: f32, h: f32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    thread_local! {
        static INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    // The testing platform is set once per thread (several apps per test).
    if !INIT.with(|i| i.replace(true)) {
        init_no_event_loop();
    }
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    for _ in 0..8 {
        pump();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(600),
        initial,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.apply_gui_config(GuiConfig::defaults(temp_dir("cfg")));
    }
    vm::wire(&app, &vm);
    pump();
    (app, vm)
}

fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

/// The four screens: (route, new-password box, repeat box, Save button).
const SCREENS: [(Screen, &str, &str, &str); 4] = [
    (
        Screen::OnboardingCreate,
        "Vault password",
        "Repeat the password",
        "Create wallet",
    ),
    (
        Screen::OnboardingRestore,
        "Vault password",
        "Repeat the password",
        "Restore wallet",
    ),
    (
        Screen::OnboardingImport,
        "Vault password",
        "Repeat the password",
        "Import wallet",
    ),
    (
        Screen::SettingsSecurity,
        "New password",
        "Repeat the new password",
        "Change password",
    ),
];

/// The checklist state the screen's global holds.
fn checks(app: &rl_gui::App, screen: Screen) -> rl_gui::PasswordChecks {
    match screen {
        Screen::OnboardingCreate => app.global::<rl_gui::Onboarding>().get_checks(),
        Screen::OnboardingRestore => app.global::<rl_gui::OnboardingRestore>().get_checks(),
        Screen::OnboardingImport => app.global::<rl_gui::OnboardingImport>().get_checks(),
        _ => app.global::<rl_gui::Security>().get_checks(),
    }
}

/// The five line labels, as announced for `met`.
fn line_labels(c: &rl_gui::PasswordChecks) -> [String; 5] {
    let l = |t: &str, met: bool| format!("{t}: {}", if met { "met" } else { "not met" });
    [
        l("12 characters", c.long),
        l("An upper-case letter", c.upper),
        l("A lower-case letter", c.lower),
        l("A number", c.digit),
        l("A special character", c.special),
    ]
}

const OLD_HINTS: [&str; 3] = [
    "Strong",
    "Short — use at least 8 characters",
    "OK — 16 or more characters is stronger",
];

/// The texts every screen is fed (the finding's three "Strong" cases first).
fn texts() -> Vec<String> {
    vec![
        " ".repeat(16),
        "aaaaaaaaaaaaaaaa".to_owned(),
        "passwordpassword".to_owned(),
        "Password123!".to_owned(),
        "short".to_owned(),
        STRONG.to_owned(),
    ]
}

/// Item 1-3: the same text gives the same checklist on all four screens,
/// equal to rl-core's own report; each line is announced with met / not
/// met; the old hint words never render; `Password123!` is five green and
/// "too common".
#[test]
fn four_screens_show_the_same_checklist_as_core() {
    let mut per_screen: Vec<Vec<rl_gui::PasswordChecks>> = Vec::new();
    for (screen, pw_box, _, _) in SCREENS {
        let (app, _vm) = app_at(screen, 1024.0, 1000.0);
        let mut row = Vec::new();
        for t in texts() {
            type_into(
                app.as_ref(),
                &by_label(app.as_ref(), pw_box, AccessibleRole::TextInput),
                &t,
            );
            pump();
            let c = checks(app.as_ref(), screen);
            // The same judge as Core (the Security screen does not know the
            // wallet's name; no text here contains a name).
            let r = password_rule::check(&t, "");
            assert_eq!(
                (c.long, c.upper, c.lower, c.digit, c.special, c.ok),
                (
                    r.long_enough && !r.too_long,
                    r.has_upper,
                    r.has_lower,
                    r.has_digit,
                    r.has_special,
                    r.is_ok()
                ),
                "{screen:?}: the checklist is rl-core's report"
            );
            for label in line_labels(&c) {
                by_label(app.as_ref(), &label, AccessibleRole::Text);
            }
            for old in OLD_HINTS {
                assert!(
                    ElementHandle::find_by_accessible_label(app.as_ref(), old)
                        .next()
                        .is_none(),
                    "{screen:?}: the old hint \"{old}\" never shows"
                );
            }
            row.push(c);
        }
        // Password123! (index 3): five green, refused, the too-common line.
        let c = &row[3];
        assert!(
            c.long && c.upper && c.lower && c.digit && c.special,
            "{screen:?}"
        );
        assert!(!c.ok, "{screen:?}: Password123! is refused");
        assert_eq!(c.note.as_str(), TOO_COMMON, "{screen:?}");
        assert!(
            row[0].note.as_str() != "",
            "{screen:?}: sixteen spaces get a line"
        );
        assert!(
            row.iter().take(3).all(|c| !c.ok),
            "{screen:?}: none of the three passes"
        );
        assert!(row[5].ok, "{screen:?}: the strong password passes");
        per_screen.push(row);
    }
    for row in &per_screen[1..] {
        assert_eq!(row, &per_screen[0], "the four screens agree");
    }
}

/// Item 3: Save stays disabled until Core's rule passes — a click on it does
/// nothing (the VM never sees the press) — and turns on once it passes.
#[test]
fn save_is_enabled_only_when_cores_rule_passes() {
    for (screen, pw_box, cf_box, save) in SCREENS {
        let (app, vm) = app_at(screen, 1024.0, 1000.0);
        if screen != Screen::SettingsSecurity {
            type_into(
                app.as_ref(),
                &by_label(app.as_ref(), "Wallet name", AccessibleRole::TextInput),
                "main",
            );
        }
        for weak in ["aaaaaaaaaaaaaaaa", "Password123!"] {
            for b in [pw_box, cf_box] {
                type_into(
                    app.as_ref(),
                    &by_label(app.as_ref(), b, AccessibleRole::TextInput),
                    weak,
                );
            }
            pump();
            assert_eq!(
                by_label(app.as_ref(), save, AccessibleRole::Button).accessible_enabled(),
                Some(false),
                "{screen:?}: Save is disabled for a password Core refuses"
            );
        }
        for b in [pw_box, cf_box] {
            type_into(
                app.as_ref(),
                &by_label(app.as_ref(), b, AccessibleRole::TextInput),
                STRONG,
            );
        }
        pump();
        // Enabled: a real click reaches the VM (node-less, it answers with a
        // validation line or "not available" — proof the press went through).
        click(
            app.as_ref(),
            &by_label(app.as_ref(), save, AccessibleRole::Button),
        );
        pump();
        let v = vm.lock().expect("vm lock");
        let reached = match screen {
            Screen::OnboardingCreate => {
                v.onboarding_create().create_in_flight()
                    || !v.onboarding_create().error().is_empty()
            }
            Screen::OnboardingRestore => !v.onboarding_restore().word_error().is_empty(),
            Screen::OnboardingImport => !v.onboarding_import().source_error().is_empty(),
            _ => !v.security().change_error().is_empty(),
        };
        assert!(reached, "{screen:?}: the enabled Save reached the VM");
    }
}

/// The wallet's name inside the password is refused with five green lines
/// (Create: the name field is typed AFTER the password — the checklist
/// follows it).
#[test]
fn the_wallets_name_is_refused() {
    let (app, _vm) = app_at(Screen::OnboardingCreate, 1024.0, 1000.0);
    let pw = "Kestrel#2026qz";
    type_into(
        app.as_ref(),
        &by_label(app.as_ref(), "Vault password", AccessibleRole::TextInput),
        pw,
    );
    pump();
    assert!(
        checks(app.as_ref(), Screen::OnboardingCreate).ok,
        "another name: it passes"
    );
    type_into(
        app.as_ref(),
        &by_label(app.as_ref(), "Wallet name", AccessibleRole::TextInput),
        "kestrel",
    );
    pump();
    let c = checks(app.as_ref(), Screen::OnboardingCreate);
    assert!(c.long && c.upper && c.lower && c.digit && c.special);
    assert!(!c.ok, "the wallet's name inside the password is refused");
    assert_eq!(c.note.as_str(), TOO_COMMON);
    by_label(app.as_ref(), TOO_COMMON, AccessibleRole::Text);
}

/// Item 5: the import screen says the wallet has no recovery words.
#[test]
fn import_shows_the_no_words_sentence() {
    let (app, _vm) = app_at(Screen::OnboardingImport, 1024.0, 1000.0);
    by_label(
        app.as_ref(),
        "This wallet has no recovery words. If you forget this password, the keys in it \
         cannot be recovered. Keep your original key or file.",
        AccessibleRole::Text,
    );
}

/// Item 4: an unlock with a password that fails today's rule shows the
/// notice ONCE per run and a line on the Security page; a compliant
/// password shows neither. The password is typed into the lock box and
/// Unlock clicked; node-less, Core's answer is fed through the VM's result
/// channel (the same path a real `Core::unlock` answer takes).
#[test]
fn weak_unlock_shows_the_notice_once_and_the_security_line() {
    let (app, vm) = app_at(Screen::Lock, 1024.0, 1000.0);
    let unlock_with = |pw: &str| {
        type_into(
            app.as_ref(),
            &by_label(app.as_ref(), "Password", AccessibleRole::TextInput),
            pw,
        );
        click(
            app.as_ref(),
            &by_label(app.as_ref(), "Unlock", AccessibleRole::Button),
        );
        pump();
        let mut v = vm.lock().expect("vm lock");
        let _ = v.pump_results(); // node-less: "not available"
        let _ = v.results_sender().send(VmResult::Unlock(Ok(())));
        let _ = v.pump_results();
        drop(v);
        pump();
    };

    // A compliant password: no notice, no line.
    unlock_with(STRONG);
    assert_ne!(app.get_toast_message().as_str(), WEAK_UNLOCK_NOTICE);
    assert_eq!(
        app.global::<rl_gui::Security>()
            .get_weak_password_line()
            .as_str(),
        ""
    );

    // Lock, then unlock with an old-rule password ("12345678", accepted by
    // the old code): the notice shows once, the Security line shows.
    vm.lock().expect("vm lock").lock_pressed();
    let _ = vm
        .lock()
        .expect("vm lock")
        .results_sender()
        .send(VmResult::Lock);
    let _ = vm.lock().expect("vm lock").pump_results();
    pump();
    unlock_with("12345678");
    assert!(app.get_toast_visible());
    assert_eq!(app.get_toast_message().as_str(), WEAK_UNLOCK_NOTICE);
    assert_eq!(
        app.global::<rl_gui::Security>()
            .get_weak_password_line()
            .as_str(),
        WEAK_SECURITY_LINE
    );
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::SettingsSecurity);
    }
    pump();
    // The line sits above the Change-password boxes; wheel the form to it.
    let flick =
        ElementHandle::find_by_element_id(app.as_ref(), "SettingsSecurityScreen::form-flick")
            .next()
            .expect("the form-flick Flickable renders");
    for _ in 0..80 {
        if ElementHandle::find_by_accessible_label(app.as_ref(), "Password note")
            .next()
            .is_some()
        {
            break;
        }
        flick.scroll(0.0, -24.0);
        pump();
    }
    by_label(app.as_ref(), "Password note", AccessibleRole::Text);

    // Dismiss, lock, unlock weak again: no second notice this run, the
    // line stays.
    vm.lock().expect("vm lock").on_toast_dismissed();
    let _ = vm
        .lock()
        .expect("vm lock")
        .results_sender()
        .send(VmResult::Lock);
    let _ = vm.lock().expect("vm lock").pump_results();
    pump();
    unlock_with("12345678");
    // (A dismissed toast keeps its text but hides — judge what shows.)
    assert!(
        !app.get_toast_visible() || app.get_toast_message().as_str() != WEAK_UNLOCK_NOTICE,
        "the notice shows once per run"
    );
    assert_eq!(
        app.global::<rl_gui::Security>()
            .get_weak_password_line()
            .as_str(),
        WEAK_SECURITY_LINE
    );
}

/// Item 6: at 1024x700 and 480x360 the eye, the checklist, the tip and the
/// Save button render inside the window width on every screen (the screens
/// scroll where they already did — the test wheels down, top to bottom,
/// until each one is in view).
#[test]
fn checklist_fits_at_1024x700_and_480x360() {
    let flick_id = |s: Screen| match s {
        Screen::OnboardingCreate => "OnboardingCreateScreen::steps-scroll",
        Screen::OnboardingRestore => "OnboardingRestoreScreen::steps-scroll",
        Screen::OnboardingImport => "OnboardingImportScreen::steps-scroll",
        _ => "SettingsSecurityScreen::form-flick",
    };
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 360.0)] {
        for (screen, _, _, save) in SCREENS {
            let (app, _vm) = app_at(screen, w, h);
            let flick = ElementHandle::find_by_element_id(app.as_ref(), flick_id(screen)).next();
            for label in [
                "Show password",
                "12 characters: not met",
                "A special character: not met",
                "Password tip",
                save,
            ] {
                let find = || {
                    ElementHandle::find_by_accessible_label(app.as_ref(), label)
                        .find(|e| e.size().width > 0.0)
                };
                for _ in 0..160 {
                    if find().is_some() {
                        break;
                    }
                    if let Some(f) = &flick {
                        f.scroll(0.0, -12.0);
                    }
                    pump();
                }
                let e = find()
                    .unwrap_or_else(|| panic!("{screen:?} {w}x{h}: \"{label}\" is reachable"));
                let x1 = e.absolute_position().x + e.size().width;
                assert!(
                    x1 <= w + 0.5,
                    "{screen:?} {w}x{h}: \"{label}\" fits the width (right edge {x1:.1})"
                );
            }
        }
    }
}
