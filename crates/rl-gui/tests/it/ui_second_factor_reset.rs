//! P6-V21 (finding 066 card 7, lock-2fa spec §5 V21, decision D5): the
//! "Lost your authenticator?" reset form on the lock screen.
//!
//! - The recovery words (with and without a passphrase) and the reset code
//!   each turn two-step unlock off and the wallet stays locked: back on the
//!   lock screen, which asks only the password and says two-step is off.
//! - A wrong input shows the one sentence; Core's wait counts down.
//! - After the unlock, the Security page says how and when it was turned
//!   off.
//! - Every box is empty after each exit (Back, Escape, success).
//!
//! Helpers come from `ui_second_factor.rs`. Two-step is set up through the
//! Core API and Core is locked before the app starts, so the app opens on
//! the lock screen over the Settings page and the unlock returns there.
//! Real controls only; the words, the reset code and the passwords are
//! checked with `is_empty()` and never printed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use rl_core::api::ResetKind;
use rl_gui::vm::router::Screen;
use rl_gui::vm::second_factor::{LOCK_LINE, RESET_FAILED};
use rl_gui::vm::{AppVm, VmResult};
use slint::ComponentHandle;

use crate::support::input::{click, press_key, type_into};
use crate::ui_second_factor::{
    OTHER_WORDS, PW, WRONG_PW, app_locked, button, code_at, core_two_step, find, imported_wallet,
    input, new_wallet, open_security, pump, pump_until, sec, shows, status, unlock, words_of,
};

/// The passphrase of the passphrase test (a test value).
const PASSPHRASE: &str = "Mz3#qL8!vB";
const RESET: &str = "Turn 2FA OFF";
const LOST: &str = "Lost your authenticator?";

fn lr(app: &rl_gui::App) -> rl_gui::LockReset<'_> {
    app.global::<rl_gui::LockReset>()
}

/// On the lock screen (two-step on): "Lost your authenticator?" opens the
/// reset form for Core's kind.
fn open_reset(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, kind: ResetKind) {
    pump_until(vm, |_| app.global::<rl_gui::Lock>().get_code_shown());
    click(app, &button(app, LOST));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::LockReset.discriminant(),
        "the reset form opens"
    );
    pump_until(vm, |v| v.second_factor().reset_kind() == kind);
    pump();
}

fn press_reset(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, RESET));
    pump_until(vm, |v| !v.second_factor().reset().in_flight());
}

/// Every box of the form is empty.
fn assert_form_empty(app: &rl_gui::App, when: &str) {
    let g = lr(app);
    for (name, empty) in [
        ("words", g.get_words().is_empty()),
        ("passphrase", g.get_passphrase().is_empty()),
        ("reset code", g.get_reset_code().is_empty()),
        ("password", g.get_password().is_empty()),
    ] {
        assert!(empty, "{when}: the {name} box is empty");
    }
}

/// A successful reset: back on the lock screen (still locked), the line
/// shows, the code box goes once Core's hint lands, the form is empty, and
/// Core agrees.
fn assert_reset_done(
    app: &rl_gui::App,
    vm: &Rc<Mutex<AppVm>>,
    handle: &rl_gui::core_handle::CoreHandle,
) {
    pump_until(vm, |v| v.route() == Screen::Lock);
    pump_until(vm, |_| !app.global::<rl_gui::Lock>().get_code_shown());
    assert_eq!(
        app.global::<rl_gui::Lock>().get_notice().as_str(),
        LOCK_LINE,
        "the lock screen says two-step is off"
    );
    assert!(
        find(app, "Code", AccessibleRole::TextInput).is_none(),
        "no code box"
    );
    assert_form_empty(app, "after the reset");
    let st = status(handle);
    assert!(!st.second_factor, "Core: two-step unlock is off");
    assert!(!st.unlocked, "Core: still locked (D5)");
}

/// After the unlock (the password only): back on Settings; the Security
/// page names the way and the day.
fn assert_note_after_unlock(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, way: &str) {
    unlock(app, vm, None);
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    assert!(
        app.global::<rl_gui::Lock>().get_notice().is_empty(),
        "the lock line went with the unlock"
    );
    open_security(app, vm);
    pump_until(vm, |v| !v.security().two_step_reset_note().is_empty());
    let note = sec(app).get_two_step_reset_note().to_string();
    assert!(
        note.starts_with(&format!("2FA was turned off with {way} on ")),
        "the Security page says how: {note:?}"
    );
    assert!(shows(app, &note), "the note renders");
}

/// The recovery words (no passphrase): wrong words and a wrong password
/// each show the one sentence (the password box empties, the words stay);
/// the right words and password turn two-step off and the wallet stays
/// locked; the notice shows after the unlock.
#[test]
fn a_words_reset_turns_two_step_off_and_stays_locked() {
    let (handle, _stop, dir) = new_wallet("reset-words", None);
    let words = words_of(&handle);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);
    assert!(find(&app, "Recovery words", AccessibleRole::TextInput).is_some());
    assert!(find(&app, "Passphrase (optional)", AccessibleRole::TextInput).is_some());
    assert!(find(&app, "Reset code", AccessibleRole::TextInput).is_none());

    // Other words.
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_reset(&app, &vm);
    assert_eq!(lr(&app).get_error().as_str(), RESET_FAILED);
    assert!(
        lr(&app).get_password().is_empty(),
        "the password box empties"
    );
    assert!(status(&handle).second_factor, "Core: still on");
    // The right words, a wrong password.
    type_into(&*app, &input(&app, "Recovery words"), &words.to_uppercase());
    type_into(&*app, &input(&app, "Wallet password"), WRONG_PW);
    press_reset(&app, &vm);
    assert_eq!(
        lr(&app).get_error().as_str(),
        RESET_FAILED,
        "the same one sentence"
    );
    assert!(
        !lr(&app).get_words().is_empty(),
        "the words stay for a retry"
    );
    assert!(status(&handle).second_factor, "Core: still on");
    // The right words (typed in capitals: one space, lower case is sent)
    // and the password.
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_reset(&app, &vm);
    assert_reset_done(&app, &vm, &handle);
    assert_note_after_unlock(&app, &vm, "the recovery words");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wallet with a passphrase: the words alone do not match; the words and
/// the passphrase turn two-step off, still locked.
#[test]
fn a_words_reset_with_a_passphrase_needs_it() {
    let (handle, _stop, dir) = new_wallet("reset-passphrase", Some(PASSPHRASE));
    let words = words_of(&handle);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);

    type_into(&*app, &input(&app, "Recovery words"), &words);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_reset(&app, &vm);
    assert_eq!(
        lr(&app).get_error().as_str(),
        RESET_FAILED,
        "no passphrase: no match"
    );
    assert!(status(&handle).second_factor, "Core: still on");

    type_into(&*app, &input(&app, "Passphrase (optional)"), PASSPHRASE);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_reset(&app, &vm);
    assert_reset_done(&app, &vm, &handle);

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// An imported-keys wallet: the reset code form; a wrong code shows the
/// one sentence; the reset code and the password turn two-step off, still
/// locked; the notice shows after the unlock.
#[test]
fn a_code_reset_turns_two_step_off_and_stays_locked() {
    let (handle, _stop, dir) = imported_wallet("reset-code");
    let (_, _, reset_code) = core_two_step(&handle);
    let reset_code = reset_code.expect("an imported-keys wallet has a reset code");
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Code);
    assert!(lr(&app).get_code_kind(), "Core's hint picks the code form");
    assert!(find(&app, "Reset code", AccessibleRole::TextInput).is_some());
    assert!(find(&app, "Recovery words", AccessibleRole::TextInput).is_none());

    type_into(&*app, &input(&app, "Reset code"), "ABCD EFGH IJKL MNOP");
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_reset(&app, &vm);
    assert_eq!(lr(&app).get_error().as_str(), RESET_FAILED);
    assert!(status(&handle).second_factor, "Core: still on");

    type_into(&*app, &input(&app, "Reset code"), &reset_code);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_reset(&app, &vm);
    assert_reset_done(&app, &vm, &handle);
    assert_note_after_unlock(&app, &vm, "the reset code");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every wrong input is the one sentence; at Core's wait the line counts
/// down (test clock) and the button is disabled until it ends.
#[test]
fn every_wrong_reset_is_one_sentence_and_the_wait_counts_down() {
    let (handle, _stop, dir) = new_wallet("reset-wait", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);

    // Core's five free tries, then its wait.
    let mut waited = false;
    for _ in 0..6 {
        type_into(&*app, &input(&app, "Wallet password"), WRONG_PW);
        if lr(&app).get_words().is_empty() {
            type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
        }
        press_reset(&app, &vm);
        let line = lr(&app).get_error().to_string();
        if line == RESET_FAILED {
            // P6-X31: an ordinary refusal keeps the words for a retry.
            assert!(
                !lr(&app).get_words().is_empty(),
                "a refusal keeps the recovery words"
            );
            continue;
        }
        assert!(
            line.starts_with("Wait ") && line.ends_with(" seconds, then try again."),
            "Core's wait counts down: {line:?}"
        );
        // P6-X31 (fix-check a2 GPT F3): the wait wipes what was typed (no
        // try can use it before the wait ends); the wait line stays.
        assert_form_empty(&app, "when the wait begins");
        assert_eq!(
            button(&app, RESET).accessible_enabled(),
            Some(false),
            "the button is disabled during the wait"
        );
        // The test clock: one second later the count drops; at the end the
        // button works again.
        let secs: u64 = line
            .trim_start_matches("Wait ")
            .split(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .expect("a number of seconds");
        {
            let mut v = vm.lock().expect("vm lock");
            v.on_second_factor_tick(Instant::now() + Duration::from_millis(1500));
        }
        pump();
        assert_ne!(
            lr(&app).get_error().to_string(),
            line,
            "the line counts down"
        );
        {
            let mut v = vm.lock().expect("vm lock");
            v.on_second_factor_tick(Instant::now() + Duration::from_secs(secs + 1));
        }
        pump();
        assert_eq!(lr(&app).get_error().as_str(), "", "the wait ended");
        assert_ne!(button(&app, RESET).accessible_enabled(), Some(false));
        waited = true;
        break;
    }
    assert!(waited, "Core's wait came after the free tries");
    assert!(status(&handle).second_factor, "Core: still on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Back and Escape each return to the lock screen with every box empty;
/// the lock screen still asks for the code.
#[test]
fn the_reset_form_empties_on_every_exit() {
    let (handle, _stop, dir) = new_wallet("reset-exits", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    for exit in ["Back", "Escape"] {
        open_reset(&app, &vm, ResetKind::Words);
        type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
        type_into(&*app, &input(&app, "Passphrase (optional)"), PASSPHRASE);
        type_into(&*app, &input(&app, "Wallet password"), PW);
        pump();
        assert!(
            !lr(&app).get_words().is_empty() && !lr(&app).get_password().is_empty(),
            "{exit}: the typing reached the boxes"
        );
        if exit == "Back" {
            let back = ElementHandle::find_by_accessible_label(&*app, "Back")
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .expect("the header's Back");
            click(&*app, &back);
        } else {
            press_key(&*app, slint::platform::Key::Escape);
        }
        pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::Lock.discriminant(),
            "{exit}: back on the lock screen"
        );
        assert_form_empty(&app, exit);
        assert!(
            app.global::<rl_gui::Lock>().get_code_shown(),
            "{exit}: the code box stays"
        );
        // P6-X54 (a5 Gemini F3): the password box has the focus again, so
        // typing goes straight in. Red before: the focus stayed on the
        // hidden reset form (its Back, or the words box), and a key went
        // nowhere. (`lock_field_focused` mirrors the box's wrapper scope,
        // not its input, so the typed key is the check. The next "Lost
        // your authenticator?" wipes the box.)
        press_key(&*app, "k");
        pump();
        assert_eq!(
            app.global::<rl_gui::Lock>().get_password().as_str(),
            "k",
            "{exit}: a typed key lands in the password box"
        );
    }
    assert!(status(&handle).second_factor, "Core: still on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The reset form fits 1024x700 and 480x360 (both forms' controls).
#[test]
fn the_reset_form_fits_1024x700_and_480x360() {
    let (handle, _stop, dir) = new_wallet("reset-fit", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    type_into(&*app, &input(&app, "Wallet password"), WRONG_PW);
    press_reset(&app, &vm);
    let want: [(&str, AccessibleRole); 5] = [
        ("Recovery words", AccessibleRole::TextInput),
        ("Passphrase (optional)", AccessibleRole::TextInput),
        ("Wallet password", AccessibleRole::TextInput),
        (RESET_FAILED, AccessibleRole::Text),
        (RESET, AccessibleRole::Button),
    ];
    crate::ui_second_factor::assert_controls_fit(
        &app,
        "LockResetScreen::form-flick",
        1024.0,
        700.0,
        &want,
    );
    crate::ui_second_factor::assert_controls_fit(
        &app,
        "LockResetScreen::form-flick",
        480.0,
        360.0,
        &want,
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-W31 (the focus join): the reset form (P6-V21, route 24) never joined
/// `focus-current()`. "Lost your authenticator?" (a real click on the lock
/// screen) opens it with the focus in its first box, "Recovery words".
#[test]
fn the_reset_form_focuses_its_first_box_on_arrival() {
    let (handle, _stop, dir) = new_wallet("reset-focus", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);
    let ring = crate::ui_focus::one_ring(&app, "the reset form");
    assert!(
        ring.marks(&crate::ui_focus::Bx::of(&input(&app, "Recovery words"))),
        "the words box holds the focus (ring {ring:?})"
    );
    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// After an unlock: two idle hours on the test clock ask Core to lock (the
/// idle timer skips the lock screen, so this fails while Lock is shown).
fn assert_idle_timer_runs(vm: &Rc<Mutex<AppVm>>, when: &str) {
    let mut v = vm.lock().expect("vm lock");
    let before = v.core_lock_requests();
    let later = Duration::from_secs(2 * 3600);
    v.on_auto_lock_tick_at(Instant::now() + later, SystemTime::now() + later);
    assert_eq!(
        v.core_lock_requests(),
        before + 1,
        "{when}: the idle timer locks the wallet again"
    );
}

/// P6-X22 (a5 Fable F4): an unlock answer that lands while the reset form
/// is open over the lock screen closes the form (every box empty) AND the
/// lock screen: the app ends on the page under the lock, unlocked, and the
/// idle timer runs. (Core's answer is delivered through the VM's own
/// result channel — the path every `Core::unlock` answer takes — because
/// the link now waits for a running unlock; see the next test.)
#[test]
fn an_unlock_that_lands_over_the_reset_form_ends_unlocked() {
    let (handle, _stop, dir) = new_wallet("reset-unlock-race", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    pump();
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(VmResult::Unlock(Ok(())))
        .expect("the VM's result channel");
    pump_until(&vm, |v| v.is_unlocked());
    assert_eq!(
        app.get_route_mirror(),
        Screen::Settings.discriminant(),
        "the page under the lock screen, not Lock or LockReset"
    );
    assert_form_empty(&app, "after the unlock");
    assert_idle_timer_runs(&vm, "over the reset form");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X22 (a5 Fable F4): while an unlock runs, "Lost your authenticator?"
/// is disabled (so the form cannot open under the answer); the unlock then
/// returns to the page under the lock screen and the idle timer runs.
#[test]
fn the_reset_link_waits_for_a_running_unlock() {
    let (handle, _stop, dir) = new_wallet("reset-link-unlock", None);
    let (key, step, _) = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    pump_until(&vm, |_| app.global::<rl_gui::Lock>().get_code_shown());
    assert_ne!(
        button(&app, LOST).accessible_enabled(),
        Some(false),
        "the link works before the unlock"
    );
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &code_at(&key, step + 1));
    pump();
    click(&*app, &button(&app, "Unlock"));
    pump();
    assert!(
        app.global::<rl_gui::Lock>().get_unlock_in_flight(),
        "the unlock runs"
    );
    assert_eq!(
        button(&app, LOST).accessible_enabled(),
        Some(false),
        "the link waits for the unlock's answer"
    );
    pump_until(&vm, |v| v.is_unlocked());
    assert_eq!(
        app.get_route_mirror(),
        Screen::Settings.discriminant(),
        "the unlock returns to the page under the lock screen"
    );
    assert_idle_timer_runs(&vm, "after the unlock");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X22 (a2 Fable F2): the reset form holds the recovery words (a plain
/// box) on a locked wallet, where the idle timer does not run. Five
/// minutes without input close it: every box empties and the lock screen
/// comes back, still asking for the code. Four minutes do not.
#[test]
fn the_reset_form_empties_after_five_idle_minutes() {
    let (handle, _stop, dir) = new_wallet("reset-idle", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    type_into(&*app, &input(&app, "Passphrase (optional)"), PASSPHRASE);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    pump();
    let typed = Instant::now();
    {
        let mut v = vm.lock().expect("vm lock");
        v.on_second_factor_tick(typed + Duration::from_secs(4 * 60));
        assert_eq!(v.route(), Screen::LockReset, "four idle minutes: open");
    }
    pump();
    assert!(
        !lr(&app).get_words().is_empty() && !lr(&app).get_password().is_empty(),
        "four idle minutes: the boxes keep the typing"
    );
    vm.lock()
        .expect("vm lock")
        .on_second_factor_tick(typed + Duration::from_secs(5 * 60 + 1));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "five idle minutes: back on the lock screen"
    );
    assert_form_empty(&app, "after five idle minutes");
    assert!(
        app.global::<rl_gui::Lock>().get_code_shown(),
        "the lock screen still asks for the code"
    );
    assert!(status(&handle).second_factor, "Core: still on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X31 (fix-check a2 Fable F3): the idle close's wall-clock reading,
/// through the clock seam. A suspend stops the monotonic clock on Linux,
/// so 10 s monotonic and 5 min 1 s wall still close the form: every box
/// empties and the lock screen comes back. Red if the wall reading is
/// dropped (only the monotonic 10 s count then).
#[test]
fn the_reset_form_empties_after_a_suspend_of_five_minutes() {
    let (handle, _stop, dir) = new_wallet("reset-suspend", None);
    let _ = core_two_step(&handle);
    let (app, vm) = app_locked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_reset(&app, &vm, ResetKind::Words);
    type_into(&*app, &input(&app, "Recovery words"), OTHER_WORDS);
    type_into(&*app, &input(&app, "Wallet password"), PW);
    pump();
    let (typed, typed_wall) = (Instant::now(), SystemTime::now());
    {
        let mut v = vm.lock().expect("vm lock");
        v.on_second_factor_tick_at(
            typed + Duration::from_secs(10),
            typed_wall + Duration::from_secs(4 * 60),
        );
        assert_eq!(v.route(), Screen::LockReset, "four wall minutes: open");
        v.on_second_factor_tick_at(
            typed + Duration::from_secs(10),
            typed_wall + Duration::from_secs(5 * 60 + 1),
        );
    }
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "five wall minutes (a suspend): back on the lock screen"
    );
    assert_form_empty(&app, "after the suspend");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
