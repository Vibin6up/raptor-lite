//! P6-X140: "Forgot your password?" on the lock screen: the recovery words
//! set a new password.
//!
//! - The words (with the passphrase, where the wallet has one) set the new
//!   password; the wallet stays locked and the lock screen says so; only the
//!   new password opens it.
//! - Each refusal shows its own line and changes nothing.
//! - With two-step unlock on, the form says it goes off with it.
//! - A wallet with imported keys gets a text and no form.
//! - Every box is empty after each exit (Back, Escape, idle, success).
//!
//! Helpers come from `ui_second_factor.rs`. Real controls only; words and
//! passwords are checked with `is_empty()` and never printed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use i_slint_backend_testing::AccessibleRole;
use rl_core::api::SecretString;
use rl_gui::vm::AppVm;
use rl_gui::vm::router::Screen;
use rl_gui::vm::second_factor::{
    NEW_PASSWORD_2FA_LINE, NEW_PASSWORD_LINE, NOT_THIS_WALLET, RESET_NOT_POSSIBLE, WORDS_EMPTY,
};
use slint::ComponentHandle;

use crate::support::input::{click, press_key, type_into};
use crate::ui_second_factor::{
    OTHER_WORDS, PW, app_locked, button, code_at, core_call, core_two_step, find, imported_wallet,
    input, new_wallet, open_security, pump, pump_until, sec, shows, status, words_of,
};

/// The passphrase of the passphrase test (a test value).
const PASSPHRASE: &str = "Mz3#qL8!vB";
/// The new password (a test value that passes the rule).
const NEW_PW: &str = "Vt8!kR2#wD6h";
const FORGOT: &str = "Forgot your password?";
const SET: &str = "Set new password";
const TWO_STEP: &str = "This also turns Two-Factor Authentication (2FA) off.";

fn lr(app: &rl_gui::App) -> rl_gui::LockReset<'_> {
    app.global::<rl_gui::LockReset>()
}

/// On the lock screen: "Forgot your password?" opens the form, once Core's
/// status is in.
fn open_forgot(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    pump_until(vm, |v| v.second_factor().password_possible().is_some());
    pump();
    click(app, &button(app, FORGOT));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::LockReset.discriminant(),
        "the form opens"
    );
    assert!(
        lr(app).get_password_kind(),
        "as the forgotten-password form"
    );
}

fn type_passwords(app: &rl_gui::App, new: &str, repeat: &str) {
    type_into(app, &input(app, "New password"), new);
    type_into(app, &input(app, "Repeat the new password"), repeat);
    pump();
}

fn press_set(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, SET));
    pump_until(vm, |v| !v.second_factor().reset().in_flight());
    pump();
}

fn error(app: &rl_gui::App) -> String {
    lr(app).get_error().to_string()
}

/// Every box of the form is empty.
fn assert_form_empty(app: &rl_gui::App, when: &str) {
    let g = lr(app);
    for (name, empty) in [
        ("words", g.get_words().is_empty()),
        ("passphrase", g.get_passphrase().is_empty()),
        ("new password", g.get_new_password().is_empty()),
        ("repeat", g.get_repeat_password().is_empty()),
    ] {
        assert!(empty, "{when}: the {name} box is empty");
    }
    assert!(!g.get_checks().ok, "{when}: the checklist starts over");
}

/// The new password is set: back on the lock screen (still locked) with the
/// line, the form empty, no code box.
fn assert_set(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, line: &str) {
    pump_until(vm, |v| v.route() == Screen::Lock);
    pump_until(vm, |_| !app.global::<rl_gui::Lock>().get_code_shown());
    let lock = app.global::<rl_gui::Lock>();
    assert_eq!(lock.get_notice().as_str(), line, "the lock screen says so");
    assert!(lock.get_notice_good(), "as good news, not in red");
    assert!(
        find(app, "Code", AccessibleRole::TextInput).is_none(),
        "no code box"
    );
    assert_form_empty(app, "after the reset");
    assert!(!vm.lock().expect("vm lock").is_unlocked(), "still locked");
}

/// Unlock on the lock screen with `pw`.
fn unlock_with(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, pw: &str) {
    type_into(app, &input(app, "Password"), pw);
    pump();
    click(app, &button(app, "Unlock"));
    pump_until(vm, |v| v.route() != Screen::Lock);
}

/// The whole path on a plain wallet: every refusal has its line and changes
/// nothing; then the words set the new password and only that one opens it.
#[test]
fn the_recovery_words_set_a_new_password() {
    let (handle, _stop, dir) = new_wallet("forgot-words", None);
    let words = words_of(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_forgot(&app, &vm);
    assert!(find(&app, "Passphrase (optional)", AccessibleRole::TextInput).is_some());
    for gone in ["Reset code", "Wallet password"] {
        assert!(
            find(&app, gone, AccessibleRole::TextInput).is_none(),
            "no {gone} box"
        );
    }
    assert!(!shows(&app, TWO_STEP), "two-step is off: no line about it");

    // No words typed.
    type_passwords(&app, NEW_PW, NEW_PW);
    press_set(&app, &vm);
    assert_eq!(error(&app), WORDS_EMPTY);
    // A word that is not on the list.
    type_into(
        &*app,
        &input(&app, "Recovery words"),
        &OTHER_WORDS.replacen(" ", " zz", 1),
    );
    press_set(&app, &vm);
    assert_eq!(error(&app), "Word 2 isn't in the list");
    // Real words, of another wallet.
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    press_set(&app, &vm);
    assert_eq!(error(&app), NOT_THIS_WALLET);
    assert!(
        shows(&app, NOT_THIS_WALLET) && !lr(&app).get_new_password().is_empty(),
        "the line shows and the boxes stay for a retry"
    );
    // The right words, two different passwords.
    type_into(&*app, &input(&app, "Recovery words"), &words.to_uppercase());
    type_into(&*app, &input(&app, "Repeat the new password"), PW);
    press_set(&app, &vm);
    assert_eq!(error(&app), "The passwords don't match");

    // The right words (in capitals: lower case is sent) and the password.
    type_into(&*app, &input(&app, "Repeat the new password"), NEW_PW);
    press_set(&app, &vm);
    assert_set(&app, &vm, NEW_PASSWORD_LINE);

    // The old password no longer opens it, the new one does.
    type_into(&*app, &input(&app, "Password"), PW);
    pump();
    click(&*app, &button(&app, "Unlock"));
    pump_until(&vm, |_| {
        !app.global::<rl_gui::Lock>().get_unlock_in_flight()
    });
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    assert!(
        !app.global::<rl_gui::Lock>().get_error().is_empty(),
        "the old password is wrong now"
    );
    unlock_with(&app, &vm, NEW_PW);
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    assert!(
        app.global::<rl_gui::Lock>().get_notice().is_empty(),
        "the line went with the unlock"
    );
    open_security(&app, &vm);
    assert!(
        sec(&app).get_two_step_reset_note().is_empty(),
        "two-step was never on: no note about it"
    );
    // The words are still the wallet's own.
    let again = core_call(&handle, |core, rt| {
        rt.block_on(core.export_words_with_code(SecretString::new(NEW_PW.to_owned()), None))
    })
    .expect("the words export with the new password")
    .join(" ");
    assert!(again == words, "the same recovery words");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The button waits for a password that passes the rule; the checklist
/// follows the typing.
#[test]
fn the_button_waits_for_a_strong_password() {
    let (handle, _stop, dir) = new_wallet("forgot-weak", None);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_forgot(&app, &vm);
    let enabled = || button(&app, SET).accessible_enabled() != Some(false);
    assert!(!enabled(), "nothing typed");
    type_into(&*app, &input(&app, "New password"), "short1!");
    pump();
    assert!(!enabled() && !lr(&app).get_checks().long, "too short");
    type_into(&*app, &input(&app, "New password"), NEW_PW);
    pump();
    assert!(enabled() && lr(&app).get_checks().ok, "strong enough");
    // Enter in a box cannot get around it either.
    type_into(&*app, &input(&app, "New password"), "short1!");
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    press_key(&*app, slint::platform::Key::Return);
    pump();
    assert!(
        !vm.lock()
            .expect("vm lock")
            .second_factor()
            .reset()
            .in_flight()
            && !error(&app).is_empty(),
        "Enter with a weak password shows its line and asks nothing"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two-step unlock on: the form says it goes off, and it does. The lock
/// screen asks only the new password, and the Security page says how 2FA
/// went off.
#[test]
fn a_new_password_turns_two_step_off() {
    let (handle, _stop, dir) = new_wallet("forgot-two-step", None);
    let words = words_of(&handle);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    pump_until(&vm, |_| app.global::<rl_gui::Lock>().get_code_shown());
    open_forgot(&app, &vm);
    assert!(shows(&app, TWO_STEP), "the form says 2FA goes off");
    assert!(find(&app, "Code", AccessibleRole::TextInput).is_none());

    type_into(&*app, &input(&app, "Recovery words"), &words);
    type_passwords(&app, NEW_PW, NEW_PW);
    press_set(&app, &vm);
    assert_set(&app, &vm, NEW_PASSWORD_2FA_LINE);
    assert!(!status(&handle).second_factor, "Core: two-step is off");

    unlock_with(&app, &vm, NEW_PW);
    open_security(&app, &vm);
    pump_until(&vm, |v| !v.security().two_step_reset_note().is_empty());
    assert!(
        sec(&app)
            .get_two_step_reset_note()
            .starts_with("2FA was turned off with the recovery words on "),
        "the Security page says how"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wallet with a passphrase: the words alone are refused, the words and
/// the passphrase set the new password.
#[test]
fn a_wallet_with_a_passphrase_needs_it() {
    let (handle, _stop, dir) = new_wallet("forgot-passphrase", Some(PASSPHRASE));
    let words = words_of(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_forgot(&app, &vm);
    type_into(&*app, &input(&app, "Recovery words"), &words);
    type_passwords(&app, NEW_PW, NEW_PW);
    press_set(&app, &vm);
    assert_eq!(error(&app), NOT_THIS_WALLET, "no passphrase: refused");
    type_into(&*app, &input(&app, "Passphrase (optional)"), PASSPHRASE);
    press_set(&app, &vm);
    assert_set(&app, &vm, NEW_PASSWORD_LINE);
    unlock_with(&app, &vm, NEW_PW);

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wallet made from a private key: the words cannot bring it back, so
/// there is a text and no box or button. Back and Escape leave it.
#[test]
fn a_wallet_with_imported_keys_gets_a_text_and_no_form() {
    let (handle, _stop, dir) = imported_wallet("forgot-imported");
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 700.0, Screen::Settings);
    for exit in ["Back", "Escape"] {
        open_forgot(&app, &vm);
        assert!(lr(&app).get_blocked(), "{exit}: no form");
        assert!(shows(&app, RESET_NOT_POSSIBLE), "{exit}: the text says why");
        for label in [
            "Recovery words",
            "Passphrase (optional)",
            "Reset code",
            "Wallet password",
            "New password",
            "Repeat the new password",
        ] {
            assert!(
                find(&app, label, AccessibleRole::TextInput).is_none(),
                "{exit}: no {label} box"
            );
        }
        assert!(
            find(&app, SET, AccessibleRole::Button).is_none(),
            "{exit}: no button"
        );
        if exit == "Back" {
            click(&*app, &button(&app, "Back"));
        } else {
            press_key(&*app, slint::platform::Key::Escape);
        }
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Lock.discriminant(),
            "{exit}: back on the lock screen"
        );
    }
    unlock_with(&app, &vm, PW);

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Back, Escape and five idle minutes each return to the lock screen with
/// every box empty, and the password is still the old one. "Lost your
/// authenticator?" opened after it is its own form again.
#[test]
fn the_form_empties_on_every_exit() {
    let (handle, _stop, dir) = new_wallet("forgot-exits", None);
    let words = words_of(&handle);
    let (key, step, _) = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    pump_until(&vm, |_| app.global::<rl_gui::Lock>().get_code_shown());
    for exit in ["Back", "Escape", "idle"] {
        open_forgot(&app, &vm);
        type_into(&*app, &input(&app, "Recovery words"), &words);
        type_into(&*app, &input(&app, "Passphrase (optional)"), PASSPHRASE);
        type_passwords(&app, NEW_PW, NEW_PW);
        assert!(
            !lr(&app).get_words().is_empty() && !lr(&app).get_repeat_password().is_empty(),
            "{exit}: the typing reached the boxes"
        );
        match exit {
            "Back" => click(&*app, &button(&app, "Back")),
            "Escape" => press_key(&*app, slint::platform::Key::Escape),
            _ => vm
                .lock()
                .expect("vm lock")
                .on_second_factor_tick(Instant::now() + Duration::from_secs(5 * 60 + 1)),
        }
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Lock.discriminant(),
            "{exit}: back on the lock screen"
        );
        assert_form_empty(&app, exit);
        press_key(&*app, "k");
        pump();
        assert_eq!(
            app.global::<rl_gui::Lock>().get_password().as_str(),
            "k",
            "{exit}: a typed key lands in the password box"
        );
        click(&*app, &button(&app, "Lost your authenticator?"));
        pump();
        assert!(
            !lr(&app).get_password_kind(),
            "{exit}: the authenticator form is its own"
        );
        assert!(find(&app, "New password", AccessibleRole::TextInput).is_none());
        press_key(&*app, slint::platform::Key::Escape);
        pump();
    }
    assert!(status(&handle).second_factor, "Core: two-step is still on");
    // The old password and a code still open it.
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &code_at(&key, step + 1));
    pump();
    click(&*app, &button(&app, "Unlock"));
    pump();
    assert_eq!(
        button(&app, FORGOT).accessible_enabled(),
        Some(false),
        "the link waits for the unlock's answer"
    );
    pump_until(&vm, |v| v.is_unlocked());

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The link fits the lock screen and the form fits its page at 1024x700 and
/// 480x360, and the first box has the focus on arrival.
#[test]
fn the_link_and_the_form_fit_and_take_the_focus() {
    let (handle, _stop, dir) = new_wallet("forgot-fit", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 480.0, 360.0, Screen::Settings);
    pump_until(&vm, |_| app.global::<rl_gui::Lock>().get_code_shown());
    let link = button(&app, FORGOT);
    let (p, s) = (link.absolute_position(), link.size());
    assert!(
        p.x >= 0.0 && p.x + s.width <= 480.0 && p.y >= 0.0 && p.y + s.height <= 360.0,
        "the link is inside a 480x360 window ({}, {} {}x{})",
        p.x,
        p.y,
        s.width,
        s.height
    );
    open_forgot(&app, &vm);
    let ring = crate::ui_focus::one_ring(&app, "the forgotten-password form");
    assert!(
        ring.marks(&crate::ui_focus::Bx::of(&input(&app, "Recovery words"))),
        "the words box holds the focus (ring {ring:?})"
    );
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    let want: [(&str, AccessibleRole); 6] = [
        (TWO_STEP, AccessibleRole::Text),
        ("Recovery words", AccessibleRole::TextInput),
        ("Passphrase (optional)", AccessibleRole::TextInput),
        ("New password", AccessibleRole::TextInput),
        ("Repeat the new password", AccessibleRole::TextInput),
        (SET, AccessibleRole::Button),
    ];
    for (w, h) in [(480.0, 360.0), (1024.0, 700.0)] {
        crate::ui_second_factor::assert_controls_fit(
            &app,
            "LockResetScreen::form-flick",
            w,
            h,
            &want,
        );
    }

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
