//! P6-V21 (finding 066 cards 6-7, lock-2fa spec §5 V21): two-step unlock in
//! the GUI — the setup page, Turn off on the Security page, and the nudge
//! after onboarding. The lock-reset form is `ui_second_factor_reset.rs`,
//! which shares this file's helpers.
//!
//! - Setup: the right code and password turn it on (Core agrees; the next
//!   unlock asks a code); a wrong code, a wrong password and leaving each
//!   leave it off; an imported-keys wallet cannot press Turn on before "I
//!   have saved this"; every global the page holds (QR, key, reset code,
//!   switch, code, password) is empty after leave, timeout and lock, and
//!   the capture exclusion ends.
//! - Turn off needs the password and a code; a wrong one leaves it on.
//! - The nudge shows after Create, Restore and Import; Later leaves the Home
//!   line; the dismiss survives a restart; a wallet with two-step on shows
//!   neither.
//!
//! Each test runs its own node-less `Core` and stops it at the end (the
//! Core slot is process-wide). Codes come from the `rl_core::totp` helpers;
//! the setup accepts its step's code until it succeeds. The 5-minute close
//! runs on the VM's clock seam (`on_second_factor_tick` with a test
//! `now`). The onboarding ends are entered through the VM's own finish
//! functions — node-less, the first scan that ends a real Restore or Import
//! never settles — and Home is reached through the services screen's Done.
//!
//! Real controls only: every press is a click on the rendered element and
//! every value is typed key by key. Secrets are checked with `is_empty()`
//! and never printed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Chain;
use rl_core::api::{
    CoreConfig, CoreError, CreateWallet, LockStatus, ResetKind, RestoreSource, RestoreWallet,
    SecretString,
};
use rl_core::driver::LiveDriver;
use rl_gui::config::{GuiConfig, TwoStepNudge};
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::router::Screen;
use rl_gui::vm::second_factor::{SETUP_LIMIT, SfResult, TURNED_ON};
use rl_gui::vm::{self, AppVm, VmResult};
use slint::ComponentHandle;
use slint::platform::PointerEventButton;
use zeroize::Zeroizing;

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, type_into};

/// The test wallet's password (a test value; 12+ characters).
pub(crate) const PW: &str = "Kp4!zW9#mQ2x";
/// A password that is not the wallet's.
pub(crate) const WRONG_PW: &str = "Hb5!xN7#cJ4e";
/// The regtest WIF of the import tests (a published test key).
const WIF: &str = "cR3XHCh9BeyBZdqNKr6E8MGxfCMNxsWt77nQ7G2caCx8BEbcjZvo";
/// BIP39's published test words (a valid checksum; no test wallet's words).
pub(crate) const OTHER_WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

const ABOUT: &str = "Asks for a code from your authenticator app when you unlock. It protects this app on this computer. Someone with a copy of your wallet file and your password can still open it, so keep a strong password.";
const WORDS_LINE: &str =
    "Your recovery words still open this wallet without a code. Keep them safe.";
const KEEP_LINE: &str = "Without it you will need your original key or file to turn two-step unlock off if you lose your authenticator.";
const CARD: &str = "Add a second step to unlock? An authenticator code stops someone who learns your password from opening Raptor Lite on this computer.";
const LINE: &str = "Two-step unlock is off.";
const DISMISS: &str = "Dismiss the two-step unlock line";
const CODE_REQUIRED: &str = "Enter the code from your authenticator app.";
const CODE_WRONG: &str = "That code is not right. Try again.";
const TURN_ON: &str = "Turn on two-step unlock";
const TURN_OFF: &str = "Turn off two-step unlock";

// ── Core helpers ───────────────────────────────────────────────────────────

pub(crate) fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rl-gui-ui-second-factor-{tag}-{}",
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
pub(crate) fn core_call<T: Send + 'static>(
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
pub(crate) fn status(handle: &CoreHandle) -> LockStatus {
    core_call(handle, |core, _rt| core.lock_status())
}

/// A fresh words wallet (created = unlocked), password [`PW`], with its
/// stop guard.
pub(crate) fn new_wallet(
    tag: &str,
    passphrase: Option<&'static str>,
) -> (CoreHandle, StopOnDrop, PathBuf) {
    let dir = temp_dir(tag);
    let handle = start_core(&dir);
    let stop = StopOnDrop::new(&handle);
    let created = core_call(&handle, move |core, rt| {
        rt.block_on(core.create_wallet(CreateWallet {
            name: "second-factor".to_owned(),
            password: SecretString::new(PW.to_owned()),
            passphrase: passphrase.map(|p| SecretString::new(p.to_owned())),
        }))
    });
    assert!(created.is_ok(), "create_wallet succeeds");
    (handle, stop, dir)
}

/// A wallet restored from `source` (restored = unlocked), password [`PW`].
fn restored(tag: &str, source: RestoreSource) -> (CoreHandle, StopOnDrop, PathBuf) {
    let dir = temp_dir(tag);
    let handle = start_core(&dir);
    let stop = StopOnDrop::new(&handle);
    let restored = core_call(&handle, move |core, rt| {
        rt.block_on(core.restore_wallet(RestoreWallet {
            name: "second-factor".to_owned(),
            password: SecretString::new(PW.to_owned()),
            source,
            birthday: None,
        }))
    });
    assert!(restored.is_ok(), "restore_wallet succeeds");
    (handle, stop, dir)
}

/// An imported-keys wallet (one WIF, no recovery words).
pub(crate) fn imported_wallet(tag: &str) -> (CoreHandle, StopOnDrop, PathBuf) {
    restored(tag, RestoreSource::Wif(WIF.to_owned()))
}

/// The wallet's recovery words, one space apart (read before two-step is
/// on, so no code is needed).
pub(crate) fn words_of(handle: &CoreHandle) -> String {
    core_call(handle, |core, rt| {
        rt.block_on(core.export_words_with_code(SecretString::new(PW.to_owned()), None))
    })
    .expect("the words export")
    .join(" ")
}

/// Unix seconds now — only to pick the authenticator's time step.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The key bytes of a setup key as shown (groups of four).
pub(crate) fn key_of(setup_key: &str) -> Zeroizing<Vec<u8>> {
    let typed = SecretString::new(setup_key.chars().filter(|c| !c.is_whitespace()).collect());
    rl_core::totp::base32_decode(&typed).expect("the setup key is Base32")
}

/// The six digits an authenticator app shows for `step`.
pub(crate) fn code_at(key: &[u8], step: u64) -> String {
    format!("{:06}", rl_core::totp::hotp(key, step) % 1_000_000)
}

/// Six digits that are no valid code anywhere near `step`.
pub(crate) fn wrong_code(key: &[u8], step: u64) -> String {
    (0..100u32)
        .map(|i| format!("{i:06}"))
        .find(|c| (step.saturating_sub(3)..=step + 3).all(|s| code_at(key, s) != *c))
        .expect("a wrong code exists")
}

/// Two-step unlock turned on through the Core API. Returns the key, the
/// step S its code was for (S + 1 is the one code left) and the reset code
/// (an imported-keys wallet only).
pub(crate) fn core_two_step(
    handle: &CoreHandle,
) -> (Zeroizing<Vec<u8>>, u64, Option<Zeroizing<String>>) {
    let setup = core_call(handle, |core, rt| {
        rt.block_on(core.begin_second_factor_setup())
    })
    .expect("two-step setup begins");
    let key = key_of(&setup.setup_key);
    let step = rl_core::totp::step_at(unix_now());
    let code = SecretString::new(code_at(&key, step));
    let st = core_call(handle, move |core, rt| {
        rt.block_on(core.confirm_second_factor_setup(SecretString::new(PW.to_owned()), code))
    })
    .expect("two-step setup confirms");
    assert!(st.second_factor, "two-step unlock is on");
    (key, step, setup.reset_code)
}

/// What Core answers to a confirm with no setup pending (the GUI's leave
/// called `cancel_second_factor_setup`): `Other("Start the setup again.")`.
fn confirm_without_setup(handle: &CoreHandle, key: &[u8]) -> Result<LockStatus, CoreError> {
    let code = SecretString::new(code_at(key, rl_core::totp::step_at(unix_now())));
    core_call(handle, move |core, rt| {
        rt.block_on(core.confirm_second_factor_setup(SecretString::new(PW.to_owned()), code))
    })
}

// ── App helpers ────────────────────────────────────────────────────────────

/// One event-loop pass (queued `changed` handlers, repeaters).
pub(crate) fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// Drain the VM's pending `Core` results until `pred` holds (or 60 s).
pub(crate) fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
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

/// The app on the `root` route at `w`x`h`, wired to `handle`, with the
/// `gui.toml` in `dir` loaded (a restart reads what the last run saved).
pub(crate) fn app_at(
    handle: &CoreHandle,
    dir: &Path,
    w: f32,
    h: f32,
    root: Screen,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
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
        root,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        let cfg = GuiConfig::load(dir).unwrap_or_else(|_| GuiConfig::defaults(dir.to_path_buf()));
        v.apply_gui_config(cfg);
    }
    vm::wire(&app, &vm);
    for _ in 0..4 {
        pump();
    }
    (app, vm)
}

pub(crate) fn find(app: &rl_gui::App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).find(|e| e.accessible_role() == Some(role))
}

pub(crate) fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    find(app, label, role).unwrap_or_else(|| panic!("no {role:?} labelled {label:?} renders"))
}

pub(crate) fn button(app: &rl_gui::App, label: &str) -> ElementHandle {
    by_label(app, label, AccessibleRole::Button)
}

pub(crate) fn input(app: &rl_gui::App, label: &str) -> ElementHandle {
    by_label(app, label, AccessibleRole::TextInput)
}

/// Any rendered element carries `label` (texts, whatever their role).
pub(crate) fn shows(app: &rl_gui::App, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .is_some()
}

pub(crate) fn sec(app: &rl_gui::App) -> rl_gui::Security<'_> {
    app.global::<rl_gui::Security>()
}

fn sf(app: &rl_gui::App) -> rl_gui::SecondFactor<'_> {
    app.global::<rl_gui::SecondFactor>()
}

/// A click on the Settings row "Security"; waits until Core's lock status
/// has reached the page (the two-step section knows the state).
pub(crate) fn open_security(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &by_label(app, "Security", AccessibleRole::ListItem));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "the Security page opens"
    );
    pump_until(vm, |v| v.security().two_step_known());
}

/// "Turn on two-step unlock": the setup page opens and Core's setup lands.
fn open_setup(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, TURN_ON));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SecondFactorSetup.discriminant(),
        "the setup page opens"
    );
    pump_until(vm, |v| v.second_factor().setup().ready());
}

/// The setup page's code and password boxes.
fn fill_setup(app: &rl_gui::App, code: &str, password: &str) {
    type_into(app, &input(app, "Code from your app"), code);
    type_into(app, &input(app, "Wallet password"), password);
    pump();
}

/// Turn on, then wait for Core's answer.
fn press_turn_on(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, "Turn on"));
    pump_until(vm, |v| !v.second_factor().setup().in_flight());
}

/// Every global the setup page holds is empty, and the window is no
/// longer excluded from capture.
fn assert_setup_empty(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, when: &str) {
    let g = sf(app);
    assert_eq!(g.get_qr().size().width, 0, "{when}: the QR image is gone");
    for (name, empty) in [
        ("setup key", g.get_setup_key().is_empty()),
        ("reset code", g.get_reset_code().is_empty()),
        ("code box", g.get_code().is_empty()),
        ("password box", g.get_password().is_empty()),
    ] {
        assert!(empty, "{when}: the {name} is empty");
    }
    assert!(!g.get_saved(), "{when}: the saved switch is off");
    let v = vm.lock().expect("vm lock");
    assert!(
        !v.second_factor().setup().is_open(),
        "{when}: the page is closed"
    );
    assert!(
        !v.second_factor().content_protected(),
        "{when}: the capture exclusion ended"
    );
}

/// The lock screen's password (and code) boxes, then Unlock; waits until
/// the lock screen is gone.
pub(crate) fn unlock(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, code: Option<&str>) {
    type_into(app, &input(app, "Password"), PW);
    if let Some(code) = code {
        type_into(app, &input(app, "Code"), code);
    }
    pump();
    click(app, &button(app, "Unlock"));
    pump_until(vm, |v| v.route() != Screen::Lock);
}

/// The Core locked before the app starts on `root`; the top strip's closed
/// padlock ("Wallet locked": the VM learns the unlock only from its own
/// unlock) opens the lock screen over `root`.
pub(crate) fn app_locked(
    handle: &CoreHandle,
    dir: &Path,
    w: f32,
    h: f32,
    root: Screen,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    core_call(handle, |core, rt| rt.block_on(core.lock()));
    let (app, vm) = app_at(handle, dir, w, h, root);
    click(&*app, &button(&app, "Wallet locked"));
    pump_until(&vm, |v| v.route() == Screen::Lock);
    pump();
    (app, vm)
}

/// [`app_locked`], then the lock screen's own boxes: back on `root`, and
/// the top strip's padlock shows (the VM knows the wallet is unlocked).
pub(crate) fn app_unlocked(
    handle: &CoreHandle,
    dir: &Path,
    w: f32,
    h: f32,
    root: Screen,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let (app, vm) = app_locked(handle, dir, w, h, root);
    unlock(&app, &vm, None);
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        root,
        "the unlock returns to {root:?}"
    );
    (app, vm)
}

/// The top strip's padlock; waits for the lock screen and Core's hint.
pub(crate) fn lock_from_strip(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    let padlock = ElementHandle::find_by_accessible_label(app, "Lock wallet")
        .next()
        .expect("the top strip's padlock");
    click(app, &padlock);
    pump_until(vm, |v| v.route() == Screen::Lock);
    pump();
}

// ── Setup ──────────────────────────────────────────────────────────────────

/// A words wallet: the section says off; the page shows the QR, the key and
/// the words line (no reset code). A wrong code, a wrong password and
/// empty boxes are refused with V19a's texts and Core stays off; leaving
/// cancels Core's pending setup. The right code and password turn it on,
/// Core agrees, and the next unlock asks a code.
#[test]
fn turn_on_needs_the_right_code_and_password() {
    let (handle, _stop, dir) = new_wallet("turn-on", None);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    assert!(shows(&app, ABOUT), "the section's sentence is always shown");
    assert_eq!(
        sec(&app).get_two_step_state().as_str(),
        "Two-step unlock is off."
    );

    open_setup(&app, &vm);
    assert!(
        vm.lock()
            .expect("vm lock")
            .second_factor()
            .content_protected(),
        "the window is excluded from capture while the page shows"
    );
    assert!(sf(&app).get_qr().size().width > 0, "the QR shows");
    assert!(shows(&app, WORDS_LINE), "a words wallet: the words line");
    assert!(
        !sf(&app).get_has_reset_code(),
        "a words wallet: no reset code"
    );
    assert!(find(&app, "I have saved this", AccessibleRole::Switch).is_none());
    let key = key_of(&sf(&app).get_setup_key());
    let step = rl_core::totp::step_at(unix_now());

    // Empty boxes: the code's line, no call.
    press_turn_on(&app, &vm);
    assert_eq!(sf(&app).get_code_error().as_str(), CODE_REQUIRED);
    // A wrong code.
    fill_setup(&app, &wrong_code(&key, step), PW);
    press_turn_on(&app, &vm);
    assert_eq!(sf(&app).get_code_error().as_str(), CODE_WRONG);
    assert!(
        !status(&handle).second_factor,
        "Core: still off after a wrong code"
    );
    assert!(
        sf(&app).get_code().is_empty() && sf(&app).get_password().is_empty(),
        "both boxes empty once the press was taken"
    );
    // A wrong password with the right code.
    fill_setup(&app, &code_at(&key, step), WRONG_PW);
    press_turn_on(&app, &vm);
    assert_eq!(sf(&app).get_password_error().as_str(), "Wrong password");
    assert!(
        !status(&handle).second_factor,
        "Core: still off after a wrong password"
    );

    // Leaving (Cancel) leaves it off and drops Core's pending setup.
    fill_setup(&app, &code_at(&key, step), PW);
    click(&*app, &button(&app, "Cancel"));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant()
    );
    assert_setup_empty(&app, &vm, "after Cancel");
    assert!(
        !status(&handle).second_factor,
        "Core: still off after leaving"
    );
    assert!(
        matches!(
            confirm_without_setup(&handle, &key),
            Err(CoreError::Other(_))
        ),
        "Core's pending setup was cancelled"
    );

    // A new setup: the right code and password turn it on.
    open_setup(&app, &vm);
    let key = key_of(&sf(&app).get_setup_key());
    let step = rl_core::totp::step_at(unix_now());
    fill_setup(&app, &code_at(&key, step), PW);
    press_turn_on(&app, &vm);
    pump_until(&vm, |v| v.route() == Screen::SettingsSecurity);
    let st = status(&handle);
    assert!(st.second_factor, "Core: two-step unlock is on");
    assert_eq!(st.reset_kind, ResetKind::Words);
    assert_eq!(
        sec(&app).get_two_step_state().as_str(),
        "Two-step unlock is on."
    );
    assert_setup_empty(&app, &vm, "after Turn on");

    // The next unlock asks a code.
    click(&*app, &button(&app, "Lock now"));
    pump_until(&vm, |v| v.route() == Screen::Lock);
    pump_until(&vm, |_| app.global::<rl_gui::Lock>().get_code_shown());
    assert!(
        find(&app, "Code", AccessibleRole::TextInput).is_some(),
        "the code box shows"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// An imported-keys wallet: the reset code and its line show; Turn on is
/// disabled (a click does nothing) until "I have saved this" is on; then
/// the right code and password turn it on.
#[test]
fn the_imported_keys_wallet_needs_the_tick_first() {
    let (handle, _stop, dir) = imported_wallet("tick");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    open_setup(&app, &vm);
    assert!(
        sf(&app).get_has_reset_code(),
        "an imported-keys wallet: the reset code"
    );
    assert!(!sf(&app).get_reset_code().is_empty());
    assert!(shows(&app, KEEP_LINE), "the reset code's line shows");
    assert!(!shows(&app, WORDS_LINE), "no words line without words");
    let key = key_of(&sf(&app).get_setup_key());
    let step = rl_core::totp::step_at(unix_now());

    fill_setup(&app, &code_at(&key, step), PW);
    let turn_on = button(&app, "Turn on");
    assert_eq!(
        turn_on.accessible_enabled(),
        Some(false),
        "Turn on is disabled before the tick"
    );
    // The user's pointer on the disabled button: nothing happens.
    turn_on.mock_single_click(PointerEventButton::Left);
    pump();
    {
        let v = vm.lock().expect("vm lock");
        assert!(
            !v.second_factor().setup().in_flight(),
            "no call before the tick"
        );
    }
    assert!(!status(&handle).second_factor, "Core: still off");
    assert!(
        !sf(&app).get_code().is_empty(),
        "the boxes still hold the typing"
    );

    click(
        &*app,
        &by_label(&app, "I have saved this", AccessibleRole::Switch),
    );
    pump();
    assert!(sf(&app).get_saved(), "the switch is on");
    press_turn_on(&app, &vm);
    pump_until(&vm, |v| v.route() == Screen::SettingsSecurity);
    let st = status(&handle);
    assert!(st.second_factor, "Core: two-step unlock is on");
    assert_eq!(st.reset_kind, ResetKind::Code);
    assert_setup_empty(&app, &vm, "after Turn on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every global the page holds is empty after each way out: Cancel, the
/// header's Back, the 5-minute timeout (test clock) and the lock. Core's
/// pending setup is gone each time; after the lock, the unlock returns to
/// the Security page, not the setup page.
#[test]
fn every_setup_global_empties_after_leave_timeout_and_lock() {
    let (handle, _stop, dir) = imported_wallet("exits");
    let (app, vm) = app_unlocked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    for exit in ["Cancel", "Back", "timeout", "lock"] {
        let before = Instant::now();
        open_setup(&app, &vm);
        let key = key_of(&sf(&app).get_setup_key());
        click(
            &*app,
            &by_label(&app, "I have saved this", AccessibleRole::Switch),
        );
        fill_setup(&app, &code_at(&key, rl_core::totp::step_at(unix_now())), PW);
        {
            let g = sf(&app);
            assert!(
                g.get_qr().size().width > 0
                    && !g.get_setup_key().is_empty()
                    && !g.get_reset_code().is_empty()
                    && g.get_saved()
                    && !g.get_code().is_empty()
                    && !g.get_password().is_empty(),
                "{exit}: every global holds something before the exit"
            );
        }
        match exit {
            "Cancel" | "Back" => {
                click(&*app, &button(&app, exit));
                pump();
            }
            "timeout" => {
                let mut v = vm.lock().expect("vm lock");
                v.on_second_factor_tick(before + SETUP_LIMIT - Duration::from_secs(1));
                assert!(v.second_factor().setup().is_open(), "open until 5 minutes");
                v.on_second_factor_tick(Instant::now() + SETUP_LIMIT);
                drop(v);
                pump();
            }
            _ => lock_from_strip(&app, &vm),
        }
        assert_setup_empty(&app, &vm, exit);
        if exit == "lock" {
            assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
            unlock(&app, &vm, None);
            assert_eq!(
                app.get_route_mirror(),
                Screen::SettingsSecurity.discriminant(),
                "the unlock returns to the Security page"
            );
        } else {
            assert_eq!(
                app.get_route_mirror(),
                Screen::SettingsSecurity.discriminant(),
                "{exit}: back on the Security page"
            );
        }
        assert!(
            matches!(
                confirm_without_setup(&handle, &key),
                Err(CoreError::Other(_))
            ),
            "{exit}: Core's pending setup is gone"
        );
        assert!(!status(&handle).second_factor, "{exit}: Core: still off");
    }

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The toast shows `message`.
fn toast_says(app: &rl_gui::App, message: &str) -> bool {
    app.get_toast_visible() && app.get_toast_message().as_str() == message
}

/// P6-X22 (a5 GPT-1 F6): while the Turn on call runs, Cancel is disabled —
/// Core may still turn two-step on, so a button named Cancel would claim
/// what it cannot do. Core's answer then lands as usual: on, the toast,
/// back on the Security page with the section saying so, every global
/// empty.
#[test]
fn cancel_waits_for_a_running_turn_on() {
    let (handle, _stop, dir) = new_wallet("cancel-in-flight", None);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    open_setup(&app, &vm);
    let key = key_of(&sf(&app).get_setup_key());
    fill_setup(&app, &code_at(&key, rl_core::totp::step_at(unix_now())), PW);
    assert_ne!(
        button(&app, "Cancel").accessible_enabled(),
        Some(false),
        "Cancel works before the press"
    );
    click(&*app, &button(&app, "Turn on"));
    pump();
    assert!(
        vm.lock()
            .expect("vm lock")
            .second_factor()
            .setup()
            .in_flight(),
        "the Turn on call runs"
    );
    assert_eq!(
        button(&app, "Cancel").accessible_enabled(),
        Some(false),
        "Cancel waits for Core's answer"
    );
    pump_until(&vm, |v| v.route() == Screen::SettingsSecurity);
    assert!(status(&handle).second_factor, "Core: on");
    assert!(toast_says(&app, TURNED_ON), "the toast says it is on");
    assert_eq!(
        sec(&app).get_two_step_state().as_str(),
        "Two-step unlock is on."
    );
    assert_setup_empty(&app, &vm, "after Turn on");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X22 (a5 GPT-1 F6): Back while the Turn on call runs leaves the page
/// (its globals empty at once); whatever Core then decides, the app says
/// the same — on: the toast and the section say on; off (the leave's
/// cancel won the race): no toast and the section says off.
#[test]
fn back_during_turn_on_shows_what_core_decided() {
    let (handle, _stop, dir) = new_wallet("back-in-flight", None);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    open_setup(&app, &vm);
    let key = key_of(&sf(&app).get_setup_key());
    fill_setup(&app, &code_at(&key, rl_core::totp::step_at(unix_now())), PW);
    click(&*app, &button(&app, "Turn on"));
    pump();
    click(&*app, &button(&app, "Back"));
    pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::SettingsSecurity.discriminant(),
        "Back leaves the page at once"
    );
    assert_setup_empty(&app, &vm, "after Back");
    // Core serialises the confirm and the leave's cancel; its own word is
    // the truth the page must follow.
    let on = status(&handle).second_factor;
    pump_until(&vm, |v| v.security().second_factor() == on);
    for _ in 0..10 {
        let _ = vm.lock().expect("vm lock").pump_results();
        std::thread::sleep(Duration::from_millis(20));
    }
    pump();
    assert_eq!(
        sec(&app).get_two_step_state().as_str(),
        if on {
            "Two-step unlock is on."
        } else {
            "Two-step unlock is off."
        },
        "the section follows Core"
    );
    assert_eq!(
        toast_says(&app, TURNED_ON),
        on,
        "the toast says on exactly when Core turned it on"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X22 (a5 whole-Gemini F4): a Turn on success that lands while the
/// lock screen is up (the lock came during the call) refreshes the lock
/// screen from Core, so its code box shows at once, and its toast waits
/// for the unlock instead of showing over the lock screen. The answer is
/// delivered through the VM's own result channel (the path every confirm
/// answer takes), after Core really turned two-step on and locked.
#[test]
fn a_turn_on_that_lands_on_the_lock_screen_shows_the_code_box() {
    let (handle, _stop, dir) = new_wallet("on-after-lock", None);
    let (app, vm) = app_unlocked(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    lock_from_strip(&app, &vm);
    // The lock screen's own status read (two-step off) has landed.
    let _ = status(&handle);
    std::thread::sleep(Duration::from_millis(100));
    let _ = vm.lock().expect("vm lock").pump_results();
    pump();
    assert!(
        !app.global::<rl_gui::Lock>().get_code_shown(),
        "before: no code box"
    );
    // The confirm turned it on in Core; the lock then finished.
    core_call(&handle, |core, rt| {
        rt.block_on(core.unlock(SecretString::new(PW.to_owned())))
    })
    .expect("Core unlocks");
    let (key, step, _) = core_two_step(&handle);
    let st = status(&handle);
    core_call(&handle, |core, rt| rt.block_on(core.lock()));
    assert!(!status(&handle).unlocked, "Core: locked");
    let tx = vm.lock().expect("vm lock").results_sender();
    tx.send(VmResult::SecondFactor(SfResult::Confirm {
        generation: 0,
        res: Ok(st),
    }))
    .expect("the VM's result channel");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !app.global::<rl_gui::Lock>().get_code_shown() {
        assert!(
            Instant::now() < deadline,
            "the lock screen shows the code box once the Turn on lands"
        );
        let _ = vm.lock().expect("vm lock").pump_results();
        pump();
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(app.get_route_mirror(), Screen::Lock.discriminant());
    assert!(
        !toast_says(&app, TURNED_ON),
        "no two-step toast over the lock screen"
    );
    // The unlock asks for the code; the toast comes after it.
    unlock(&app, &vm, Some(&code_at(&key, step + 1)));
    assert_eq!(app.get_route_mirror(), Screen::Settings.discriminant());
    assert!(toast_says(&app, TURNED_ON), "the toast after the unlock");

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Turn off ───────────────────────────────────────────────────────────────

fn press_off(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>) {
    click(app, &button(app, TURN_OFF));
    pump_until(vm, |v| !v.security().off_in_flight());
}

/// Turn off opens a prompt; no code, a wrong password and a wrong code
/// each leave two-step on (Core agrees, both boxes empty after the
/// press); the password and a fresh code turn it off.
#[test]
fn turn_off_needs_the_password_and_a_code() {
    let (handle, _stop, dir) = new_wallet("turn-off", None);
    let (key, step, _) = core_two_step(&handle);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    assert_eq!(
        sec(&app).get_two_step_state().as_str(),
        "Two-step unlock is on."
    );
    assert!(find(&app, TURN_ON, AccessibleRole::Button).is_none());

    click(&*app, &button(&app, TURN_OFF));
    pump();
    assert!(sec(&app).get_off_prompt_open(), "the prompt opens");

    // No code: the code's line, no call.
    type_into(&*app, &input(&app, "Wallet password"), PW);
    press_off(&app, &vm);
    assert_eq!(sec(&app).get_off_code_error().as_str(), CODE_REQUIRED);
    // A wrong password (and a wrong code).
    type_into(&*app, &input(&app, "Wallet password"), WRONG_PW);
    type_into(
        &*app,
        &input(&app, "Code from your app"),
        &wrong_code(&key, step + 1),
    );
    // The boxes empty the moment the press is taken, before Core answers.
    click(&*app, &button(&app, TURN_OFF));
    assert!(
        sec(&app).get_off_password().is_empty() && sec(&app).get_off_code().is_empty(),
        "both boxes empty as soon as the press is taken"
    );
    pump_until(&vm, |v| !v.security().off_in_flight());
    assert_eq!(sec(&app).get_off_error().as_str(), "Wrong password");
    assert!(
        status(&handle).second_factor,
        "Core: still on after a wrong password"
    );
    assert!(
        sec(&app).get_off_password().is_empty() && sec(&app).get_off_code().is_empty(),
        "both boxes empty once the press was taken"
    );
    // A wrong code.
    type_into(&*app, &input(&app, "Wallet password"), PW);
    type_into(
        &*app,
        &input(&app, "Code from your app"),
        &wrong_code(&key, step + 1),
    );
    press_off(&app, &vm);
    assert_eq!(sec(&app).get_off_code_error().as_str(), CODE_WRONG);
    assert!(
        status(&handle).second_factor,
        "Core: still on after a wrong code"
    );

    // The password and a fresh code.
    type_into(&*app, &input(&app, "Wallet password"), PW);
    type_into(
        &*app,
        &input(&app, "Code from your app"),
        &code_at(&key, step + 1),
    );
    press_off(&app, &vm);
    assert!(
        !status(&handle).second_factor,
        "Core: two-step unlock is off"
    );
    pump_until(&vm, |v| !v.security().second_factor());
    assert_eq!(
        sec(&app).get_two_step_state().as_str(),
        "Two-step unlock is off."
    );
    assert!(!sec(&app).get_off_prompt_open(), "the prompt closed");
    assert!(find(&app, TURN_ON, AccessibleRole::Button).is_some());

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── The nudge ──────────────────────────────────────────────────────────────

/// The three onboarding ends.
#[derive(Clone, Copy, Debug)]
enum End {
    Create,
    Restore,
    Import,
}

/// From an onboarding end to Home: the VM's finish for `end`, then the
/// services screen's Done.
fn finish_to_home(app: &rl_gui::App, vm: &Rc<Mutex<AppVm>>, end: End) {
    {
        let mut v = vm.lock().expect("vm lock");
        assert!(
            !v.second_factor().card_shown(),
            "{end:?}: no card before the onboarding ends"
        );
        match end {
            End::Create => v.finish_onboarding(),
            End::Restore => v.finish_restore(),
            End::Import => v.finish_import(),
        }
    }
    pump_until(vm, |v| {
        v.onboarding_services().load_state() == LoadState::Loaded
    });
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingServices.discriminant()
    );
    click(app, &button(app, "Done"));
    pump_until(vm, |v| v.route() == Screen::Home);
}

/// The card after `end`: its sentence and both buttons on Home.
fn card_after(end: End) {
    let tag = format!("nudge-{end:?}").to_lowercase();
    let (handle, _stop, dir) = match end {
        End::Create => new_wallet(&tag, None),
        End::Restore => restored(
            &tag,
            RestoreSource::Mnemonic {
                words: OTHER_WORDS.to_owned(),
                passphrase: None,
            },
        ),
        End::Import => imported_wallet(&tag),
    };
    let (app, vm) = app_at(&handle, &dir, 1024.0, 700.0, Screen::OnboardingWelcome);
    finish_to_home(&app, &vm, end);
    pump_until(&vm, |v| v.second_factor().card_shown());
    assert!(shows(&app, CARD), "{end:?}: the card shows on Home");
    assert!(find(&app, "Set up now", AccessibleRole::Button).is_some());
    assert!(find(&app, "Later", AccessibleRole::Button).is_some());
    assert!(
        !shows(&app, LINE),
        "{end:?}: no Home line while the card shows"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_nudge_shows_after_create() {
    card_after(End::Create);
}

#[test]
fn the_nudge_shows_after_restore() {
    card_after(End::Restore);
}

#[test]
fn the_nudge_shows_after_import() {
    card_after(End::Import);
}

/// "Set up now" opens the setup page; Cancel comes back to Home with no
/// card. "Later" leaves the Home line (saved); it is back after a restart;
/// its dismiss is saved and survives the next restart.
#[test]
fn later_leaves_the_line_and_the_dismiss_survives_a_restart() {
    let (handle, _stop, dir) = new_wallet("nudge-later", None);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 700.0, Screen::OnboardingWelcome);
    finish_to_home(&app, &vm, End::Create);
    pump_until(&vm, |v| v.second_factor().card_shown());
    click(&*app, &button(&app, "Later"));
    pump();
    assert!(!shows(&app, CARD), "Later closes the card");
    assert!(shows(&app, LINE), "Later leaves the Home line");
    assert!(find(&app, "Set it up", AccessibleRole::Button).is_some());
    assert_eq!(
        GuiConfig::load(&dir).expect("gui.toml").two_step_nudge,
        TwoStepNudge::Later,
        "Later is saved"
    );

    // The line's "Set it up" opens the setup page; Cancel returns Home with
    // the line still there.
    click(&*app, &button(&app, "Set it up"));
    pump_until(&vm, |v| v.second_factor().setup().ready());
    click(&*app, &button(&app, "Cancel"));
    pump();
    assert_eq!(app.get_route_mirror(), Screen::Home.discriminant());
    assert!(shows(&app, LINE), "the line stays until dismissed");

    // A restart: the line is back.
    drop(vm);
    drop(app);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 700.0, Screen::Home);
    pump_until(&vm, |v| v.second_factor().home_line_shown());
    assert!(shows(&app, LINE), "the line is back after a restart");
    assert!(!shows(&app, CARD), "no card after a restart");

    // The dismiss.
    let dismiss = ElementHandle::find_by_accessible_label(&*app, DISMISS)
        .next()
        .expect("the dismiss control");
    click(&*app, &dismiss);
    pump();
    assert!(!shows(&app, LINE), "the dismiss hides the line");
    assert_eq!(
        GuiConfig::load(&dir).expect("gui.toml").two_step_nudge,
        TwoStepNudge::Dismissed,
        "the dismiss is saved"
    );

    // The next restart: nothing.
    drop(vm);
    drop(app);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 700.0, Screen::Home);
    for _ in 0..8 {
        let _ = vm.lock().expect("vm lock").pump_results();
        pump();
    }
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.second_factor().card_shown() && !v.second_factor().home_line_shown());
    }
    assert!(
        !shows(&app, LINE) && !shows(&app, CARD),
        "the dismiss survives a restart"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wallet with two-step on shows neither the card (even right after an
/// onboarding end) nor the line "Later" saved.
#[test]
fn no_card_or_line_with_two_step_on() {
    let (handle, _stop, dir) = new_wallet("nudge-on", None);
    let _ = core_two_step(&handle);
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.two_step_nudge = TwoStepNudge::Later;
    cfg.save_two_step_nudge().expect("gui.toml saves");

    // "Later" saved, two-step on: no line on Home.
    let (app, vm) = app_at(&handle, &dir, 1024.0, 700.0, Screen::Home);
    pump_until(&vm, |v| v.second_factor().two_step_on() == Some(true));
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.second_factor().home_line_shown(), "two-step on: no line");
    }
    assert!(!shows(&app, LINE), "two-step on: no line on Home");

    // An onboarding end arms the card; two-step on: it never shows.
    drop(vm);
    drop(app);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 700.0, Screen::OnboardingWelcome);
    finish_to_home(&app, &vm, End::Create);
    pump_until(&vm, |v| v.second_factor().two_step_on() == Some(true));
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.second_factor().card_shown(), "two-step on: no card");
        assert!(!v.second_factor().home_line_shown(), "two-step on: no line");
    }
    assert!(
        !shows(&app, CARD) && !shows(&app, LINE),
        "two-step on: neither shows"
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Fit ────────────────────────────────────────────────────────────────────

/// Scroll the Flickable `flick_id` from its top to its end; every `want`
/// control must show once and fit the page width at `w`x`h`.
pub(crate) fn assert_controls_fit(
    app: &rl_gui::App,
    flick_id: &str,
    w: f32,
    h: f32,
    want: &[(&str, AccessibleRole)],
) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    for _ in 0..8 {
        pump();
    }
    let flick = ElementHandle::find_by_element_id(app, flick_id)
        .next()
        .unwrap_or_else(|| panic!("{flick_id} renders"));
    for _ in 0..40 {
        flick.scroll(0.0, 120.0);
        pump();
    }
    let mut seen = vec![false; want.len()];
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

/// The setup page with every line (an imported-keys wallet, a refusal on
/// each box) and the Security section with its prompt open fit 1024x700
/// and 480x360.
#[test]
fn the_setup_page_and_the_section_fit_1024x700_and_480x360() {
    let (handle, _stop, dir) = imported_wallet("fit");
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    open_setup(&app, &vm);
    let key = key_of(&sf(&app).get_setup_key());
    let step = rl_core::totp::step_at(unix_now());
    click(
        &*app,
        &by_label(&app, "I have saved this", AccessibleRole::Switch),
    );
    fill_setup(&app, &wrong_code(&key, step), PW);
    press_turn_on(&app, &vm); // the code box's line
    let want: [(&str, AccessibleRole); 7] = [
        ("Setup QR code", AccessibleRole::Image),
        (KEEP_LINE, AccessibleRole::Text),
        ("I have saved this", AccessibleRole::Switch),
        ("Code from your app", AccessibleRole::TextInput),
        ("Wallet password", AccessibleRole::TextInput),
        ("Turn on", AccessibleRole::Button),
        ("Cancel", AccessibleRole::Button),
    ];
    assert_controls_fit(
        &app,
        "SecondFactorSetupScreen::form-flick",
        1024.0,
        700.0,
        &want,
    );
    assert_controls_fit(
        &app,
        "SecondFactorSetupScreen::form-flick",
        480.0,
        360.0,
        &want,
    );

    click(&*app, &button(&app, "Cancel"));
    pump();
    let want: [(&str, AccessibleRole); 2] = [
        (ABOUT, AccessibleRole::Text),
        (TURN_ON, AccessibleRole::Button),
    ];
    assert_controls_fit(
        &app,
        "SettingsSecurityScreen::form-flick",
        1024.0,
        700.0,
        &want,
    );
    assert_controls_fit(
        &app,
        "SettingsSecurityScreen::form-flick",
        480.0,
        360.0,
        &want,
    );

    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-W31 (the focus join): the setup page (P6-V21, route 23) never joined
/// `focus-current()`. "Turn on two-step unlock" (a real click) opens it, and
/// once Core's setup lands the first box, "Code from your app", holds the
/// focus.
#[test]
fn the_setup_page_focuses_the_code_box_on_arrival() {
    let (handle, _stop, dir) = new_wallet("setup-focus", None);
    let (app, vm) = app_at(&handle, &dir, 1024.0, 1600.0, Screen::Settings);
    open_security(&app, &vm);
    open_setup(&app, &vm);
    pump();
    let ring = crate::ui_focus::one_ring(&app, "the setup page");
    assert!(
        ring.marks(&crate::ui_focus::Bx::of(&input(&app, "Code from your app"))),
        "the code box holds the focus (ring {ring:?})"
    );
    drop(vm);
    drop(app);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
