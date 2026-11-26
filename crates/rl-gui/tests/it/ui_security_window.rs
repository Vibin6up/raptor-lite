//! P6-V19c (findings 011 + 066, lock-2fa spec §5 V19): the Security page
//! follows the spending window and two-step unlock.
//!
//! - "Ask again before sending": flipping the switch opens a small prompt
//!   (the password, plus the code when turning it off with two-step on);
//!   only Core's answer moves the switch, and Core's `lock_status` agrees
//!   after every try. The state survives a restart.
//! - "Lock now" locks the way the top strip padlock does.
//! - Show words and Change password take a code with two-step on, and call
//!   the `*_with_code` Core API (a wrong or missing code shows nothing).
//! - A wallet without two-step works as before: no code boxes.
//! - Every new password and code box is empty after each exit path (done,
//!   cancel, wrong, lock, leaving the screen).
//! - The new controls fit 1024x700 and 480x360.
//!
//! Each test runs its own node-less `Core` (a fresh regtest dir plus a fake
//! endpoint regtest has no seeds to dial) and stops it at the end: the Core
//! slot is process-wide. Two-step is set up through the Core API with the
//! `rl_core::totp` helpers. Codes are single use, so after the setup's own
//! code (step S) a test has exactly one more usable code (S + 1, inside
//! Core's ±1-step window); the replay of S is Core's deterministic
//! "already used — wait" answer. No assert compares wall-clock times.
//!
//! Real controls only: every press is a click on the rendered element and
//! every value is typed key by key (the click rule). Box contents are
//! checked with `is_empty()` and never printed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{CoreConfig, CoreError, CreateWallet, LockStatus, SecretString};
use rl_core::driver::LiveDriver;
use rl_gui::config::GuiConfig;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, type_into};

/// The test wallet's password (a test value; 12+ characters).
const PW: &str = "Kp4!zW9#mQ2x";
/// The new password of the change-password tests (passes Core's rule).
const NEW_PW: &str = "Rv8#nT3!wLq6";
/// A password that is not the wallet's.
const WRONG_PW: &str = "Hb5!xN7#cJ4e";

const SWITCH: &str = "Ask again before sending";
/// The note under the switch when it is off (finding 011's sentence).
const NOTE: &str = "Anyone at this computer can send while the wallet is unlocked.";
/// The note while the switch is on: what turning it off would mean
/// (P6-X22, a2 GPT F6).
const NOTE_ON: &str =
    "If you turn this off, anyone at this computer can send while the wallet is unlocked.";
const OFF_WITH_CODE: &str =
    "To turn this off, enter your password and the code from your authenticator app.";
const OFF_NO_CODE: &str = "To turn this off, enter your password.";
const BACK_ON: &str = "To turn this back on, enter your password.";
const NOT_CHANGED: &str = "The switch was not changed.";
const CODE_REQUIRED: &str = "Enter the code from your authenticator app.";
const CODE_WRONG: &str = "That code is not right. Try again.";
const WAIT_TAIL: &str = ", then enter a new code.";

// ── Core helpers ───────────────────────────────────────────────────────────

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rl-gui-ui-security-window-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// A node-less `Core` on `dir` (the fake endpoint has no node behind it).
fn start_core(dir: &Path) -> CoreHandle {
    let cfg = CoreConfig {
        data_dir: dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    };
    let (core, driver) = LiveDriver::start(cfg, Some(vec![("127.0.0.1".to_string(), 18445)]))
        .expect("LiveDriver starts without a node");
    CoreHandle::new(core, driver).expect("handle builds")
}

/// One `Core` call through the handle, waited for.
fn core_call<T: Send + 'static>(
    handle: &CoreHandle,
    f: impl FnOnce(&rl_core::api::Core, &tokio::runtime::Runtime) -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    handle.call(f, move |res| {
        let _ = tx.send(res);
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("the Core answer arrives")
        .expect("the Core call runs")
}

/// Core's own word on the lock state.
fn status(handle: &CoreHandle) -> LockStatus {
    core_call(handle, |core, _rt| core.lock_status())
}

/// What Core answers to `password` without a code (two-step on: the right
/// password gives `SecondFactorRequired`, a wrong one `WrongPassword`).
fn words_answer(handle: &CoreHandle, password: &'static str) -> Result<(), CoreError> {
    core_call(handle, move |core, rt| {
        rt.block_on(core.export_words_with_code(SecretString::new(password.to_owned()), None))
    })
    .map(|_words| ())
}

/// A fresh wallet (created = unlocked), password [`PW`], with the guard
/// that stops its Core even when the test fails (P6-G30).
fn new_wallet(tag: &str) -> (CoreHandle, StopOnDrop, PathBuf) {
    let dir = temp_dir(tag);
    let handle = start_core(&dir);
    let stop = StopOnDrop::new(&handle);
    let created = core_call(&handle, |core, rt| {
        rt.block_on(core.create_wallet(CreateWallet {
            name: "security-window".to_owned(),
            password: SecretString::new(PW.to_owned()),
            passphrase: None,
        }))
    });
    assert!(created.is_ok(), "create_wallet succeeds");
    (handle, stop, dir)
}

/// Unix seconds now — only to pick the authenticator's time step.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The six digits an authenticator app shows for `step`.
fn code_at(key: &[u8], step: u64) -> String {
    format!("{:06}", rl_core::totp::hotp(key, step) % 1_000_000)
}

/// Six digits that are no valid code anywhere near `step`.
fn wrong_code(key: &[u8], step: u64) -> String {
    (0..100u32)
        .map(|i| format!("{i:06}"))
        .find(|c| (step.saturating_sub(3)..=step + 3).all(|s| code_at(key, s) != *c))
        .expect("a wrong code exists")
}

/// An unlocked wallet with two-step unlock on, set up through the Core API
/// (begin → the authenticator's code for step S → confirm). Returns the
/// handle, its stop guard, the dir, the key and S: the one code left is
/// S + 1, and S replayed is Core's "already used" wait.
fn two_step_wallet(
    tag: &str,
) -> (
    CoreHandle,
    StopOnDrop,
    PathBuf,
    zeroize::Zeroizing<Vec<u8>>,
    u64,
) {
    let (handle, stop, dir) = new_wallet(tag);
    let setup = core_call(&handle, |core, rt| {
        rt.block_on(core.begin_second_factor_setup())
    })
    .expect("two-step setup begins");
    let typed = SecretString::new(
        setup
            .setup_key
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    );
    let key = rl_core::totp::base32_decode(&typed).expect("the setup key is Base32");
    let step = rl_core::totp::step_at(unix_now());
    let code = SecretString::new(code_at(&key, step));
    let st = core_call(&handle, move |core, rt| {
        rt.block_on(core.confirm_second_factor_setup(SecretString::new(PW.to_owned()), code))
    })
    .expect("two-step setup confirms");
    assert!(st.second_factor, "two-step unlock is on");
    let st = status(&handle);
    assert!(st.unlocked && st.second_factor, "unlocked, two-step on");
    (handle, stop, dir, key, step)
}

// ── App helpers ────────────────────────────────────────────────────────────

/// One event-loop pass (queued `changed` handlers, repeaters).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// Drain the VM's pending `Core` results until `pred` holds (or 60 s).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let start = Instant::now();
    loop {
        {
            let mut v = vm.lock().expect("vm lock");
            let _ = v.pump_results();
            if pred(&v) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "pump_until: the expected state was not reached within 60 s"
        );
    }
    pump();
}

thread_local! {
    /// The testing platform is set once per test thread.
    static PLATFORM_SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The app on the Settings root at `w`x`h`, wired to `handle`.
fn app_at(handle: &CoreHandle, dir: &Path, w: f32, h: f32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    if !PLATFORM_SET.with(|p| p.replace(true)) {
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
        Some(handle.clone()),
        Duration::from_secs(3600), // the auto-lock never trips here
        Screen::Settings,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.apply_gui_config(GuiConfig::defaults(dir.to_path_buf()));
    }
    vm::wire(&app, &vm);
    for _ in 0..4 {
        pump();
    }
    (app, vm)
}

fn find(app: &rl_gui::App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).find(|e| e.accessible_role() == Some(role))
}

fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    find(app, label, role).unwrap_or_else(|| panic!("no {role:?} labelled {label:?} renders"))
}

fn button(app: &rl_gui::App, label: &str) -> ElementHandle {
    by_label(app, label, AccessibleRole::Button)
}

fn input(app: &rl_gui::App, label: &str) -> ElementHandle {
    by_label(app, label, AccessibleRole::TextInput)
}

fn sec(app: &rl_gui::App) -> rl_gui::Security<'_> {
    app.global::<rl_gui::Security>()
}

/// A click on the Settings row "Security"; waits until Core's lock status
/// has reached the page (the switch is enabled from then on).
fn open_security(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &by_label(app, "Security", AccessibleRole::ListItem));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the Security page opens"
    );
    pump_until(vm, |v| v.security().ask_known());
}

/// The switch, found fresh.
fn switch(app: &rl_gui::App) -> ElementHandle {
    by_label(app, SWITCH, AccessibleRole::Switch)
}

/// Click the switch: the prompt opens; the switch stays at Core's value.
fn flip(app: &rl_gui::App, expect_on: bool) {
    click(app, &switch(app));
    pump();
    assert!(sec(app).get_ask_prompt_open(), "the prompt opens");
    assert_eq!(
        sec(app).get_ask_again(),
        expect_on,
        "the switch stays at Core's value until Core agrees"
    );
}

/// The prompt's confirm, then wait for Core's answer.
fn confirm(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, text: &str) {
    click(app, &button(app, text));
    pump_until(vm, |v| !v.security().ask_in_flight());
}

/// Both prompt boxes are empty.
fn assert_ask_boxes_empty(app: &rl_gui::App, when: &str) {
    assert!(
        sec(app).get_ask_password().is_empty(),
        "{when}: the prompt's password box is empty"
    );
    assert!(
        sec(app).get_ask_code().is_empty(),
        "{when}: the prompt's code box is empty"
    );
}

/// Every password and code box of the page is empty.
fn assert_all_boxes_empty(app: &rl_gui::App, when: &str) {
    let s = sec(app);
    for (name, empty) in [
        ("prompt password", s.get_ask_password().is_empty()),
        ("prompt code", s.get_ask_code().is_empty()),
        ("current password", s.get_old_password().is_empty()),
        ("new password", s.get_new_password().is_empty()),
        ("repeat password", s.get_confirm_password().is_empty()),
        ("change code", s.get_change_code().is_empty()),
        ("words password", s.get_words_password().is_empty()),
        ("words code", s.get_words_code().is_empty()),
    ] {
        assert!(empty, "{when}: the {name} box is empty");
    }
}

/// Type into every box the page shows (the prompt must be open).
fn fill_every_box(app: &rl_gui::App, code: &str) {
    type_into(app, &input(app, "Password"), PW);
    type_into(app, &input(app, "Code"), code);
    type_into(app, &input(app, "Current password"), PW);
    type_into(app, &input(app, "Authenticator code"), code);
    type_into(app, &input(app, "New password"), NEW_PW);
    type_into(app, &input(app, "Repeat the new password"), NEW_PW);
    type_into(app, &input(app, "Your password"), PW);
    type_into(app, &input(app, "Your code"), code);
    pump();
    let s = sec(app);
    assert!(
        !s.get_ask_password().is_empty() && !s.get_words_code().is_empty(),
        "the typing reached the boxes"
    );
}

/// The three change-password boxes, plus the code when `code` is given.
fn fill_change(app: &rl_gui::App, old: &str, new: &str, code: Option<&str>) {
    type_into(app, &input(app, "Current password"), old);
    if let Some(code) = code {
        type_into(app, &input(app, "Authenticator code"), code);
    }
    type_into(app, &input(app, "New password"), new);
    type_into(app, &input(app, "Repeat the new password"), new);
    pump();
}

fn press_change(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, "Change password"));
    pump_until(vm, |v| !v.security().change_in_flight());
}

fn press_show(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, "Show words"));
    pump_until(vm, |v| !v.security().words_in_flight());
}

// ── The switch ─────────────────────────────────────────────────────────────

/// With two-step on: turning the switch off needs the right password AND a
/// fresh code; every refusal (empty, wrong password, no code, wrong code,
/// a used code's wait) leaves it on, and Core agrees. Turning it back on
/// needs the password only; a wrong one leaves it off, and Core agrees.
#[test]
fn switch_moves_only_with_the_right_password_and_code() {
    let (handle, _stop, dir, key, step) = two_step_wallet("switch");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    assert!(status(&handle).ask_again, "Core: on by default");
    assert_eq!(
        switch(&app).accessible_checked(),
        Some(true),
        "the switch shows on"
    );
    let _ = by_label(&app, NOTE_ON, AccessibleRole::Text);
    assert!(
        find(&app, NOTE, AccessibleRole::Text).is_none(),
        "on: the note says what turning it off means, not that it is off"
    );
    let wrong = wrong_code(&key, step);

    flip(&app, true);
    let _ = by_label(&app, OFF_WITH_CODE, AccessibleRole::Text);
    assert_eq!(sec(&app).get_ask_confirm_text().as_str(), "Turn off");
    assert_eq!(
        switch(&app).accessible_enabled(),
        Some(false),
        "the switch waits for the prompt"
    );

    // Empty: refused before any Core call.
    confirm(&app, &vm, "Turn off");
    assert_eq!(
        sec(&app).get_ask_error().as_str(),
        "Enter your password first"
    );

    // A wrong password (with a wrong code): the password line, not changed.
    type_into(&*app, &input(&app, "Password"), WRONG_PW);
    type_into(&*app, &input(&app, "Code"), &wrong);
    confirm(&app, &vm, "Turn off");
    assert_eq!(sec(&app).get_ask_error().as_str(), "Wrong password");
    let _ = by_label(&app, NOT_CHANGED, AccessibleRole::Text);
    assert_ask_boxes_empty(&app, "wrong password");
    assert!(
        sec(&app).get_ask_prompt_open(),
        "the prompt stays for another try"
    );
    assert!(
        sec(&app).get_ask_again() && status(&handle).ask_again,
        "still on; Core agrees"
    );

    // The right password, no code: Core asks for it.
    type_into(&*app, &input(&app, "Password"), PW);
    confirm(&app, &vm, "Turn off");
    assert_eq!(sec(&app).get_ask_error().as_str(), "");
    assert_eq!(sec(&app).get_ask_code_error().as_str(), CODE_REQUIRED);
    let _ = by_label(&app, CODE_REQUIRED, AccessibleRole::Text);
    assert!(
        sec(&app).get_ask_again() && status(&handle).ask_again,
        "still on; Core agrees"
    );

    // A wrong code.
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &wrong);
    confirm(&app, &vm, "Turn off");
    assert_eq!(sec(&app).get_ask_code_error().as_str(), CODE_WRONG);
    let _ = by_label(&app, NOT_CHANGED, AccessibleRole::Text);
    assert_ask_boxes_empty(&app, "wrong code");
    assert!(
        sec(&app).get_ask_again() && status(&handle).ask_again,
        "still on; Core agrees"
    );

    // The setup's code again: used already — V19a's countdown, and the
    // confirm button waits.
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &code_at(&key, step));
    confirm(&app, &vm, "Turn off");
    let line = sec(&app).get_ask_code_error().to_string();
    assert!(
        line.starts_with("Wait ") && line.ends_with(WAIT_TAIL),
        "the wait counts down: {line:?}"
    );
    assert!(sec(&app).get_ask_waiting());
    assert_eq!(button(&app, "Turn off").accessible_enabled(), Some(false));
    assert!(
        sec(&app).get_ask_again() && status(&handle).ask_again,
        "still on; Core agrees"
    );
    // The page's clock passes the wait (Core's replay wait is not stored).
    vm.lock()
        .expect("vm lock")
        .on_security_tick(Instant::now() + Duration::from_secs(61));
    pump();
    assert_eq!(
        sec(&app).get_ask_code_error().as_str(),
        "",
        "the wait ended"
    );
    assert_eq!(button(&app, "Turn off").accessible_enabled(), Some(true));

    // The right password and a fresh code: off, and Core agrees.
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &code_at(&key, step + 1));
    confirm(&app, &vm, "Turn off");
    assert!(!sec(&app).get_ask_prompt_open(), "the prompt closes");
    assert_ask_boxes_empty(&app, "turned off");
    assert_eq!(
        switch(&app).accessible_checked(),
        Some(false),
        "the switch shows off"
    );
    assert!(!status(&handle).ask_again, "Core: off");
    let _ = by_label(&app, NOTE, AccessibleRole::Text);
    assert!(
        find(&app, NOTE_ON, AccessibleRole::Text).is_none(),
        "off: the note says it is off"
    );

    // Back on: the password only (no code box).
    flip(&app, false);
    let _ = by_label(&app, BACK_ON, AccessibleRole::Text);
    assert!(
        find(&app, "Code", AccessibleRole::TextInput).is_none(),
        "no code to turn it on"
    );
    type_into(&*app, &input(&app, "Password"), WRONG_PW);
    confirm(&app, &vm, "Turn on");
    assert_eq!(sec(&app).get_ask_error().as_str(), "Wrong password");
    assert_ask_boxes_empty(&app, "wrong password (on)");
    assert!(
        !sec(&app).get_ask_again() && !status(&handle).ask_again,
        "still off; Core agrees"
    );
    type_into(&*app, &input(&app, "Password"), PW);
    confirm(&app, &vm, "Turn on");
    assert!(!sec(&app).get_ask_prompt_open(), "the prompt closes");
    assert_ask_boxes_empty(&app, "turned on");
    assert_eq!(
        switch(&app).accessible_checked(),
        Some(true),
        "the switch shows on"
    );
    assert!(status(&handle).ask_again, "Core: on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A password-only wallet: the prompt has no code box; turned off, the
/// switch stays off after Core restarts and the page shows Core's value.
#[test]
fn switch_state_survives_a_restart() {
    let (handle, stop1, dir) = new_wallet("restart");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    flip(&app, true);
    let _ = by_label(&app, OFF_NO_CODE, AccessibleRole::Text);
    assert!(
        find(&app, "Code", AccessibleRole::TextInput).is_none(),
        "no code box without two-step"
    );
    type_into(&*app, &input(&app, "Password"), PW);
    confirm(&app, &vm, "Turn off");
    assert!(!sec(&app).get_ask_again(), "off");
    assert!(!status(&handle).ask_again, "Core: off");
    drop(vm);
    drop(app);
    handle.stop();
    drop(stop1);

    // A new Core on the same wallet.
    let handle = start_core(&dir);
    let _stop = StopOnDrop::new(&handle);
    core_call(&handle, |core, rt| {
        rt.block_on(core.unlock_with_code(SecretString::new(PW.to_owned()), None))
    })
    .expect("the wallet unlocks");
    assert!(!status(&handle).ask_again, "Core kept the switch off");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    assert!(!sec(&app).get_ask_again(), "the page shows Core's value");
    assert_eq!(
        switch(&app).accessible_checked(),
        Some(false),
        "the switch shows off"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Lock now ───────────────────────────────────────────────────────────────

/// "Lock now" on the page locks like the top strip padlock: one Core lock,
/// the lock screen, and Core reports locked.
#[test]
fn lock_now_locks_the_wallet() {
    let (handle, _stop, dir) = new_wallet("lock-now");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    let before = vm.lock().expect("vm lock").core_lock_requests();
    click(&*app, &button(&app, "Lock now"));
    pump_until(&vm, |v| v.route() == Screen::Lock);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Lock.discriminant(),
        "the lock screen shows"
    );
    assert_eq!(
        vm.lock().expect("vm lock").core_lock_requests() - before,
        1,
        "one Core::lock for one click"
    );
    assert!(!status(&handle).unlocked, "Core: locked");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Show words and Change password with two-step ───────────────────────────

/// Two-step on: the code box shows; no code → Core asks for it, a wrong
/// code → its line; neither shows the words. A fresh code shows them.
#[test]
fn show_words_takes_the_code_with_two_step() {
    let (handle, _stop, dir, key, step) = two_step_wallet("words");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    let _ = input(&app, "Your code");

    type_into(&*app, &input(&app, "Your password"), PW);
    press_show(&app, &vm);
    assert!(!sec(&app).get_has_words(), "no words without the code");
    assert_eq!(sec(&app).get_words_code_error().as_str(), CODE_REQUIRED);
    let _ = by_label(&app, CODE_REQUIRED, AccessibleRole::Text);
    assert!(sec(&app).get_words_password().is_empty() && sec(&app).get_words_code().is_empty());

    type_into(&*app, &input(&app, "Your password"), PW);
    type_into(&*app, &input(&app, "Your code"), &wrong_code(&key, step));
    press_show(&app, &vm);
    assert!(!sec(&app).get_has_words(), "no words with a wrong code");
    assert_eq!(sec(&app).get_words_code_error().as_str(), CODE_WRONG);
    assert!(
        sec(&app).get_words_password().is_empty() && sec(&app).get_words_code().is_empty(),
        "wrong: both boxes are empty"
    );

    type_into(&*app, &input(&app, "Your password"), PW);
    type_into(&*app, &input(&app, "Your code"), &code_at(&key, step + 1));
    press_show(&app, &vm);
    assert!(sec(&app).get_has_words(), "a fresh code shows the words");
    assert_eq!(sec(&app).get_words_code_error().as_str(), "");
    assert!(
        sec(&app).get_words_password().is_empty() && sec(&app).get_words_code().is_empty(),
        "done: both boxes are empty"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two-step on: Change password has a code box; no code or a wrong code
/// leaves the password as it was (Core agrees); a fresh code changes it.
#[test]
fn change_password_takes_the_code_with_two_step() {
    let (handle, _stop, dir, key, step) = two_step_wallet("change");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    let _ = input(&app, "Authenticator code");
    let unchanged = |handle: &CoreHandle| {
        assert!(
            matches!(
                words_answer(handle, PW),
                Err(CoreError::SecondFactorRequired)
            ),
            "Core: the old password still opens"
        );
        assert!(
            matches!(words_answer(handle, NEW_PW), Err(CoreError::WrongPassword)),
            "Core: the new password does not"
        );
    };

    fill_change(&app, PW, NEW_PW, None);
    press_change(&app, &vm);
    assert_eq!(sec(&app).get_change_code_error().as_str(), CODE_REQUIRED);
    let _ = by_label(&app, CODE_REQUIRED, AccessibleRole::Text);
    assert_all_boxes_empty(&app, "no code");
    unchanged(&handle);

    fill_change(&app, PW, NEW_PW, Some(&wrong_code(&key, step)));
    press_change(&app, &vm);
    assert_eq!(sec(&app).get_change_code_error().as_str(), CODE_WRONG);
    assert_eq!(
        sec(&app).get_change_error().as_str(),
        "",
        "a code answer is not a password line"
    );
    assert_all_boxes_empty(&app, "wrong code");
    unchanged(&handle);

    fill_change(&app, PW, NEW_PW, Some(&code_at(&key, step + 1)));
    press_change(&app, &vm);
    assert_eq!(sec(&app).get_change_code_error().as_str(), "");
    assert_eq!(sec(&app).get_change_error().as_str(), "");
    assert_all_boxes_empty(&app, "done");
    assert!(
        matches!(
            words_answer(&handle, NEW_PW),
            Err(CoreError::SecondFactorRequired)
        ),
        "Core: the new password opens"
    );
    assert!(
        matches!(words_answer(&handle, PW), Err(CoreError::WrongPassword)),
        "Core: the old password does not"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wallet without two-step works as before: no code boxes; Show words
/// and Change password take the password alone.
#[test]
fn a_wallet_without_two_step_shows_no_code_boxes() {
    let (handle, _stop, dir) = new_wallet("plain");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    for label in ["Your code", "Authenticator code", "Code"] {
        assert!(
            find(&app, label, AccessibleRole::TextInput).is_none(),
            "no {label:?} box without two-step"
        );
    }

    fill_change(&app, PW, NEW_PW, None);
    press_change(&app, &vm);
    assert_eq!(sec(&app).get_change_error().as_str(), "");
    assert_eq!(sec(&app).get_change_code_error().as_str(), "");
    assert!(
        words_answer(&handle, NEW_PW).is_ok(),
        "Core: the new password opens"
    );

    type_into(&*app, &input(&app, "Your password"), NEW_PW);
    press_show(&app, &vm);
    assert!(
        sec(&app).get_has_words(),
        "the password alone shows the words"
    );
    assert_eq!(sec(&app).get_words_code_error().as_str(), "");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X22 (a2 GPT F3 = a2 Gemini F2): the words showing fold the Turn off
/// prompt away like the switch's prompt — it closes and its password and
/// code empty; hiding the words does not bring them back.
#[test]
fn show_words_closes_the_turn_off_prompt_and_empties_it() {
    let (handle, _stop, dir, key, step) = two_step_wallet("words-off");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);

    click(&*app, &button(&app, "Turn off two-step unlock"));
    pump();
    assert!(sec(&app).get_off_prompt_open(), "the prompt opens");
    type_into(&*app, &input(&app, "Wallet password"), PW);
    type_into(
        &*app,
        &input(&app, "Code from your app"),
        &wrong_code(&key, step),
    );
    pump();
    assert!(
        !sec(&app).get_off_password().is_empty() && !sec(&app).get_off_code().is_empty(),
        "the typing reached the prompt"
    );

    type_into(&*app, &input(&app, "Your password"), PW);
    type_into(&*app, &input(&app, "Your code"), &code_at(&key, step + 1));
    press_show(&app, &vm);
    assert!(sec(&app).get_has_words(), "a fresh code shows the words");
    assert!(
        !sec(&app).get_off_prompt_open(),
        "the Turn off prompt folds away beside the words"
    );
    assert!(
        sec(&app).get_off_password().is_empty() && sec(&app).get_off_code().is_empty(),
        "its password and code are empty"
    );

    click(&*app, &button(&app, "Hide words"));
    pump();
    assert!(!sec(&app).get_has_words(), "the words are hidden");
    assert!(
        !sec(&app).get_off_prompt_open(),
        "hiding the words does not bring the prompt back"
    );
    assert!(
        sec(&app).get_off_password().is_empty() && sec(&app).get_off_code().is_empty(),
        "the prompt's boxes stay empty"
    );
    assert!(status(&handle).second_factor, "Core: two-step still on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X22 (a2 GPT F5 = a2 Gemini F3): Core asked for a code on all three
/// forms; once two-step is turned off, no code box, line or wait is left
/// behind, and the password alone shows the words.
#[test]
fn turning_two_step_off_drops_the_code_boxes() {
    let (handle, _stop, dir, key, step) = two_step_wallet("off-boxes");
    // Tall: every form's line and both prompts show at once, unscrolled.
    let (app, vm) = app_at(&handle, &dir, 1024.0, 2400.0);
    open_security(&app, &vm);
    // Core's "enter the code" on all three forms, without spending a code.
    flip(&app, true);
    type_into(&*app, &input(&app, "Password"), PW);
    confirm(&app, &vm, "Turn off");
    fill_change(&app, PW, NEW_PW, None);
    press_change(&app, &vm);
    type_into(&*app, &input(&app, "Your password"), PW);
    press_show(&app, &vm);
    assert_eq!(sec(&app).get_ask_code_error().as_str(), CODE_REQUIRED);
    assert_eq!(sec(&app).get_change_code_error().as_str(), CODE_REQUIRED);
    assert_eq!(sec(&app).get_words_code_error().as_str(), CODE_REQUIRED);

    click(&*app, &button(&app, "Turn off two-step unlock"));
    pump();
    type_into(&*app, &input(&app, "Wallet password"), PW);
    type_into(
        &*app,
        &input(&app, "Code from your app"),
        &code_at(&key, step + 1),
    );
    click(&*app, &button(&app, "Turn off two-step unlock"));
    pump_until(&vm, |v| !v.security().off_in_flight());
    assert!(!status(&handle).second_factor, "Core: two-step is off");
    assert!(!vm.lock().expect("vm lock").security().second_factor());

    for label in ["Your code", "Authenticator code", "Code"] {
        assert!(
            find(&app, label, AccessibleRole::TextInput).is_none(),
            "two-step off: no {label:?} box is left"
        );
    }
    let s = sec(&app);
    assert_eq!(s.get_words_code_error().as_str(), "", "no words code line");
    assert_eq!(
        s.get_change_code_error().as_str(),
        "",
        "no change code line"
    );
    assert_eq!(s.get_ask_code_error().as_str(), "", "no switch code line");
    assert!(
        !s.get_words_waiting() && !s.get_change_waiting() && !s.get_ask_waiting(),
        "no wait is left on any form"
    );

    type_into(&*app, &input(&app, "Your password"), PW);
    press_show(&app, &vm);
    assert!(
        sec(&app).get_has_words(),
        "the password alone shows the words"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── 008/009: every box empties on every exit path ──────────────────────────

/// Wrong, cancel, leaving the screen and lock each leave every password and
/// code box empty (done is covered by the tests above); the prompt closes
/// on cancel, leave and lock.
#[test]
fn every_new_box_is_empty_after_each_exit_path() {
    let (handle, _stop, dir, key, step) = two_step_wallet("exits");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    let wrong = wrong_code(&key, step);

    // Wrong: the prompt's boxes empty, the prompt stays.
    flip(&app, true);
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &wrong);
    confirm(&app, &vm, "Turn off");
    assert_eq!(sec(&app).get_ask_code_error().as_str(), CODE_WRONG);
    assert_ask_boxes_empty(&app, "wrong");

    // Cancel: the prompt closes, its boxes empty, the switch stays on.
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &wrong);
    click(&*app, &button(&app, "Cancel"));
    pump();
    assert!(!sec(&app).get_ask_prompt_open(), "cancel closes the prompt");
    assert_ask_boxes_empty(&app, "cancel");
    assert!(
        sec(&app).get_ask_again() && status(&handle).ask_again,
        "still on; Core agrees"
    );

    // Leaving the screen (Back): every box empties; back in, still empty.
    flip(&app, true);
    fill_every_box(&app, &wrong);
    click(&*app, &button(&app, "Back"));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::Settings.discriminant(),
        "back on Settings"
    );
    assert_all_boxes_empty(&app, "leave");
    open_security(&app, &vm);
    assert!(
        !sec(&app).get_ask_prompt_open(),
        "a new visit starts with the prompt closed"
    );
    assert_all_boxes_empty(&app, "back in");

    // Lock: every box empties; after the unlock the page is back, empty,
    // with the prompt closed.
    flip(&app, true);
    fill_every_box(&app, &wrong);
    click(&*app, &button(&app, "Lock now"));
    pump_until(&vm, |v| v.route() == Screen::Lock);
    assert_all_boxes_empty(&app, "lock");
    assert!(
        !sec(&app).get_ask_prompt_open(),
        "the lock closes the prompt"
    );
    let lock = || app.global::<rl_gui::Lock>();
    pump_until(&vm, |_| lock().get_code_shown());
    type_into(&*app, &input(&app, "Password"), PW);
    type_into(&*app, &input(&app, "Code"), &code_at(&key, step + 1));
    click(&*app, &button(&app, "Unlock"));
    pump_until(&vm, |v| v.is_unlocked());
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the unlock returns to the page"
    );
    assert_all_boxes_empty(&app, "after the unlock");
    assert!(!sec(&app).get_ask_prompt_open(), "the prompt stays closed");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Fit ────────────────────────────────────────────────────────────────────

/// Scroll the page top to bottom and check that every `(label, role)` shows
/// at some point with its whole width inside the page's viewport.
fn assert_controls_fit(app: &rl_gui::App, w: f32, h: f32, want: &[(&str, AccessibleRole)]) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    for _ in 0..8 {
        pump();
    }
    let flick = ElementHandle::find_by_element_id(app, "SettingsSecurityScreen::form-flick")
        .next()
        .expect("the page's Flickable renders");
    // From the top (the focused box may have scrolled the page).
    for _ in 0..40 {
        flick.scroll(0.0, 120.0);
        pump();
    }
    let mut seen = vec![false; want.len()];
    // 40 wheel steps of 120 px pass the end of the page at either size.
    for _ in 0..40 {
        let (fp, fs) = (flick.absolute_position(), flick.size());
        for (i, (label, role)) in want.iter().enumerate() {
            for e in ElementHandle::find_by_accessible_label(app, label)
                .filter(|e| e.accessible_role() == Some(*role))
            {
                let (p, s) = (e.absolute_position(), e.size());
                assert!(
                    s.width > 0.0 && p.x >= fp.x - 0.5 && p.x + s.width <= fp.x + fs.width + 0.5,
                    "{label:?} fits the page width at {w}x{h} (x {:.1}, w {:.1}; page x {:.1}, w {:.1})",
                    p.x,
                    s.width,
                    fp.x,
                    fs.width
                );
                seen[i] = true;
            }
        }
        if seen.iter().all(|s| *s) {
            break;
        }
        flick.scroll(0.0, -120.0);
        pump();
    }
    for (i, (label, role)) in want.iter().enumerate() {
        assert!(
            seen[i],
            "{label:?} ({role:?}) shows at {w}x{h} when scrolled to"
        );
    }
}

/// With two-step on, the prompt open and every new line up, the new
/// controls fit 1024x700 and 480x360 (the page scrolls; nothing spills
/// past its width).
#[test]
fn new_controls_fit_1024x700_and_480x360() {
    let (handle, _stop, dir, _key, _step) = two_step_wallet("fit");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0);
    open_security(&app, &vm);
    // Every new line up without spending a code: the right password and no
    // code gives Core's "enter the code" on all three forms.
    flip(&app, true);
    type_into(&*app, &input(&app, "Password"), PW);
    confirm(&app, &vm, "Turn off");
    fill_change(&app, PW, NEW_PW, None);
    press_change(&app, &vm);
    type_into(&*app, &input(&app, "Your password"), PW);
    press_show(&app, &vm);
    assert_eq!(sec(&app).get_ask_code_error().as_str(), CODE_REQUIRED);
    assert_eq!(sec(&app).get_change_code_error().as_str(), CODE_REQUIRED);
    assert_eq!(sec(&app).get_words_code_error().as_str(), CODE_REQUIRED);

    let want: [(&str, AccessibleRole); 12] = [
        ("Lock now", AccessibleRole::Button),
        (SWITCH, AccessibleRole::Switch),
        (NOTE_ON, AccessibleRole::Text),
        (OFF_WITH_CODE, AccessibleRole::Text),
        ("Password", AccessibleRole::TextInput),
        ("Code", AccessibleRole::TextInput),
        (CODE_REQUIRED, AccessibleRole::Text),
        (NOT_CHANGED, AccessibleRole::Text),
        ("Turn off", AccessibleRole::Button),
        ("Cancel", AccessibleRole::Button),
        ("Authenticator code", AccessibleRole::TextInput),
        ("Your code", AccessibleRole::TextInput),
    ];
    assert_controls_fit(&app, 1024.0, 700.0, &want);
    assert_controls_fit(&app, 480.0, 360.0, &want);

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
