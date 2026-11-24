//! P6-V26b (finding 065 part A): the encrypted wallet-file backup in Tools
//! and "Restore from a backup file" on the welcome screen, driven through
//! the real controls (`support::input`: clicks and typed keys on visible,
//! enabled elements).
//!
//! The Core tests run node-less regtest Cores (the runtime slot is
//! process-wide: one Core at a time, stopped by `StopOnDrop` even on a red
//! run). The secret boxes are checked with `is_empty()`: a failure never
//! prints a password or a code. No assert reads the wall clock (the
//! deadlines below only bound a wait).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{CreateWallet, RestoreSource, RestoreWallet, SecretString};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::backup::{
    ALREADY_HERE, BackupResult, DAMAGED, FILE_EXISTS, NAME_TAKEN, WRONG_PASSWORD,
};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm, VmResult};
use rl_gui::{App, OnboardingRestoreBackup, ToolsBackup};
use slint::ComponentHandle;
use slint::platform::WindowEvent;

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, type_append, type_into};
use crate::support::{regtest_cfg, temp_dir};

/// The test wallets' password (12+ characters: today's rule).
const PW: &str = "Kp4!zW9#mQ2x";
/// A wrong password of the same shape.
const WRONG: &str = "Zz9!qW4#mK2p";
/// The watch-only line (always shown: Core has no watch-only flag).
const WATCH_LINE: &str = "A watch-only wallet backs up too. Its file holds no keys.";

// ---- helpers --------------------------------------------------------------

thread_local! {
    /// This test thread set the testing platform already.
    static PLATFORM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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

/// A node-less regtest `Core` on `dir` (nothing listens on the port).
fn core_on(dir: &Path) -> CoreHandle {
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.to_path_buf()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    CoreHandle::new(core, driver).expect("handle builds")
}

/// Create (and so unlock) a wallet named `name`; returns its xpub.
fn create(handle: &CoreHandle, name: &str) -> String {
    let name = name.to_owned();
    let info = core_call(handle, move |core, rt| {
        rt.block_on(core.create_wallet(CreateWallet {
            name,
            password: SecretString::new(PW.to_owned()),
            passphrase: None,
        }))
    })
    .expect("create_wallet succeeds");
    info.xpub.expect("an HD wallet has an xpub")
}

/// Back up the open wallet through the Core API (the restore tests' input).
fn core_backup(handle: &CoreHandle, dest: &Path) {
    let dest = dest.to_path_buf();
    core_call(handle, move |core, rt| {
        rt.block_on(core.backup_wallet(dest, SecretString::new(PW.to_owned()), None))
    })
    .expect("backup_wallet succeeds");
}

/// The first 30 receive addresses (index order).
fn addresses(handle: &CoreHandle) -> Vec<String> {
    core_call(handle, |core, rt| {
        rt.block_on(core.receive_addresses(0, 30))
    })
    .expect("receive_addresses")
    .into_iter()
    .map(|a| format!("{:?}", a.address))
    .collect()
}

/// The wallet files under `<dir>/regtest/wallets/` (names only).
fn wallet_files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("regtest").join("wallets"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The names of the files in `dir`.
fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The wired app + VM on `screen` in a `w`×`h` window (an hour's idle
/// limit: nothing locks behind the test's back).
fn app_at(
    handle: Option<&CoreHandle>,
    screen: Screen,
    w: f32,
    h: f32,
) -> (Rc<App>, Rc<Mutex<AppVm>>) {
    // The testing platform is set once per test thread (a second set panics).
    PLATFORM.with(|done| {
        if !done.replace(true) {
            init_no_event_loop();
        }
    });
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    tick(4);
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        handle.cloned(),
        Duration::from_secs(3600),
        screen,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    tick(2);
    (app, vm)
}

fn tick(n: usize) {
    for _ in 0..n {
        mock_elapsed_time(Duration::from_millis(10));
    }
}

/// Apply the VM's Core results until `pred` holds (30 s bound on a wait).
fn pump_until(vm: &Rc<Mutex<AppVm>>, what: &str, pred: impl Fn(&AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let _ = v.pump_results();
        let done = pred(&v);
        drop(v);
        tick(1);
        if done {
            return;
        }
        assert!(Instant::now() < deadline, "not reached: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The visible element with this label and role.
fn shown(app: &App, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    let l = label.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| {
            e.accessible_role() == Some(role)
                && e.accessible_label().is_some_and(|x| x.as_str() == l)
        })
        .find_first()
}

fn get(app: &App, label: &str, role: AccessibleRole) -> ElementHandle {
    shown(app, label, role).unwrap_or_else(|| panic!("no visible {role:?} labelled {label:?}"))
}

fn field(app: &App, label: &str) -> ElementHandle {
    get(app, label, AccessibleRole::TextInput)
}

fn press(app: &Rc<App>, label: &str) {
    click(app.as_ref(), &get(app, label, AccessibleRole::Button));
}

fn says(app: &App, text: &str) -> bool {
    let t = text.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| e.accessible_label().is_some_and(|x| x.as_str() == t))
        .find_first()
        .is_some()
}

fn route(vm: &Rc<Mutex<AppVm>>) -> Screen {
    vm.lock().expect("vm lock").route()
}

/// The rail's Tools row.
fn open_tools(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    click(app.as_ref(), &get(app, "Tools", AccessibleRole::ListItem));
    tick(2);
    assert_eq!(route(vm), Screen::Tools);
}

/// Fill the backup section and press Back up; wait for Core's answer.
fn back_up(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>, dest: &Path, password: &str, code: Option<&str>) {
    type_into(
        app.as_ref(),
        &field(app, "Backup file"),
        &dest.to_string_lossy(),
    );
    type_into(app.as_ref(), &field(app, "Wallet password"), password);
    if let Some(c) = code {
        type_into(app.as_ref(), &field(app, "Two-step code"), c);
    }
    press(app, "Back up");
    pump_until(vm, "the backup's answer", |v| !v.backup().busy());
}

/// Welcome → "Restore from a backup file".
fn open_restore(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    press(app, "Restore from a backup file");
    tick(2);
    assert_eq!(route(vm), Screen::OnboardingRestoreBackup);
}

/// Fill the restore form and press Restore; wait for Core's answer.
fn restore(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>, src: &Path, name: &str, password: &str) {
    type_into(
        app.as_ref(),
        &field(app, "Backup file"),
        &src.to_string_lossy(),
    );
    type_into(app.as_ref(), &field(app, "Wallet name"), name);
    type_into(app.as_ref(), &field(app, "Backup password"), password);
    let app2 = app.clone();
    press(app, "Restore");
    pump_until(vm, "the restore's answer", move |v| {
        !app2.global::<OnboardingRestoreBackup>().get_busy() || v.route() == Screen::Lock
    });
}

fn tools_boxes_empty(app: &App) -> bool {
    let g = app.global::<ToolsBackup>();
    g.get_password().is_empty() && g.get_code().is_empty()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn code_at(key: &[u8], step: u64) -> String {
    format!("{:06}", rl_core::totp::hotp(key, step) % 1_000_000)
}

fn scratch(tag: &str) -> PathBuf {
    temp_dir("backup", tag)
}

// ---- Core round trip and refusals -------------------------------------------

/// Round trip through the real controls: Tools backs up the wallet; a fresh
/// data folder restores it from the welcome screen; it opens LOCKED on the
/// lock screen and, after the unlock, has the same receive addresses and
/// balance. The boxes are empty after the done path on both screens.
/// Red: a restore end that goes Home instead of the lock screen.
#[test]
fn a_backup_restores_in_a_fresh_folder_locked_with_the_same_addresses() {
    let out = scratch("rt-out");
    let file = out.join("alpha-copy.rlbackup");

    let dir_a = scratch("rt-a");
    let h = core_on(&dir_a);
    let guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    for _ in 0..3 {
        core_call(&h, |core, rt| rt.block_on(core.new_receive_address()))
            .expect("a new receive address");
    }
    let addrs = addresses(&h);
    let current = core_call(&h, |core, rt| rt.block_on(core.current_receive_address()))
        .map(|a| format!("{a:?}"))
        .expect("current address");
    let balances = format!("{:?}", core_call(&h, |core, _rt| core.snapshot()).balances);

    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);
    back_up(&app, &vm, &file, PW, None);
    let done = app.global::<ToolsBackup>().get_done_text().to_string();
    assert!(
        done.starts_with("Backup saved ("),
        "the success line: {done}"
    );
    assert!(file.is_file(), "the backup file exists");
    assert!(tools_boxes_empty(&app), "done: the boxes are empty");
    drop(vm);
    drop(app);
    drop(guard);
    h.stop();

    let dir_b = scratch("rt-b");
    let h2 = core_on(&dir_b);
    let _guard2 = StopOnDrop::new(&h2);
    assert!(wallet_files(&dir_b).is_empty(), "a fresh folder");
    let (app, vm) = app_at(Some(&h2), Screen::OnboardingWelcome, 1024.0, 900.0);
    open_restore(&app, &vm);
    assert!(
        says(
            &app,
            "The wallet opens locked, then catches up from where the backup was made."
        ),
        "the catch-up line"
    );
    restore(&app, &vm, &file, "alpha", PW);
    pump_until(&vm, "the lock screen", |v| v.route() == Screen::Lock);
    assert!(
        app.global::<OnboardingRestoreBackup>()
            .get_password()
            .is_empty(),
        "done: the restore box is empty"
    );
    let st = core_call(&h2, |core, _rt| core.lock_status());
    assert!(!st.unlocked, "the restored wallet is locked");

    type_into(app.as_ref(), &field(&app, "Password"), PW);
    press(&app, "Unlock");
    pump_until(&vm, "Home after the unlock", |v| v.route() == Screen::Home);
    assert_eq!(addresses(&h2), addrs, "the same receive addresses");
    let current2 = core_call(&h2, |core, rt| rt.block_on(core.current_receive_address()))
        .map(|a| format!("{a:?}"))
        .expect("current address");
    assert_eq!(current2, current, "the same current address");
    let balances2 = format!("{:?}", core_call(&h2, |core, _rt| core.snapshot()).balances);
    assert_eq!(balances2, balances, "the same balance");
    h2.stop();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    let _ = std::fs::remove_dir_all(&out);
}

/// A file that is already there is refused with the brief's sentence and
/// left byte-identical; a wrong password writes nothing (no file, no
/// temporary file) and says "Wrong password". Red: BackupFileExists or
/// WrongPassword mapped to the generic sentence.
#[test]
fn an_existing_file_is_kept_and_a_wrong_password_writes_nothing() {
    let out = scratch("ex-out");
    let existing = out.join("taken.rlbackup");
    std::fs::write(&existing, b"keep these bytes").expect("write the existing file");
    let dir = scratch("ex");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);

    back_up(&app, &vm, &existing, PW, None);
    let g = app.global::<ToolsBackup>();
    assert_eq!(g.get_path_error().as_str(), FILE_EXISTS);
    assert!(g.get_done_text().is_empty(), "no success line");
    assert_eq!(
        std::fs::read(&existing).expect("read back"),
        b"keep these bytes",
        "the existing file is byte-identical"
    );
    assert!(tools_boxes_empty(&app), "refused: the boxes are empty");

    let fresh = out.join("fresh.rlbackup");
    back_up(&app, &vm, &fresh, WRONG, None);
    let g = app.global::<ToolsBackup>();
    assert_eq!(g.get_password_error().as_str(), WRONG_PASSWORD);
    assert_eq!(
        files_in(&out),
        vec!["taken.rlbackup".to_owned()],
        "nothing written"
    );
    assert!(tools_boxes_empty(&app), "wrong: the boxes are empty");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// Two-step unlock on: the code box shows (Core's hint); the password alone
/// is refused with Core's code sentence and writes nothing; with the code
/// the backup is saved. Red: a press that never sends the code.
#[test]
fn a_two_step_wallet_needs_the_code() {
    let out = scratch("2fa-out");
    let file = out.join("two-step.rlbackup");
    let dir = scratch("2fa");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let setup = core_call(&h, |core, rt| rt.block_on(core.begin_second_factor_setup()))
        .expect("two-step setup begins");
    let typed: SecretString = SecretString::new(
        setup
            .setup_key
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    );
    let key = rl_core::totp::base32_decode(&typed).expect("the setup key is Base32");
    let step = rl_core::totp::step_at(unix_now());
    let code = SecretString::new(code_at(&key, step));
    let st = core_call(&h, move |core, rt| {
        rt.block_on(core.confirm_second_factor_setup(SecretString::new(PW.to_owned()), code))
    })
    .expect("two-step setup confirms");
    assert!(st.second_factor, "two-step unlock is on");

    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);
    pump_until(&vm, "the code box", |v| v.backup().code_shown());
    tick(2);
    assert!(shown(&app, "Two-step code", AccessibleRole::TextInput).is_some());

    back_up(&app, &vm, &file, PW, None);
    let code_error = app.global::<ToolsBackup>().get_code_error().to_string();
    assert!(!code_error.is_empty(), "the code is asked for");
    assert!(!file.exists(), "nothing written without the code");
    assert!(tools_boxes_empty(&app));

    back_up(&app, &vm, &file, PW, Some(&code_at(&key, step + 1)));
    let done = app.global::<ToolsBackup>().get_done_text().to_string();
    assert!(
        done.starts_with("Backup saved ("),
        "saved with the code: {done}"
    );
    assert!(file.is_file());
    assert!(tools_boxes_empty(&app), "done: both boxes are empty");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// Restore refusals, each with its own text and no wallet left behind: a
/// damaged file, a wrong password, the wallet already on this computer and
/// a taken name. Red: BackupDamaged mapped to the generic sentence.
#[test]
fn restore_refusals_show_their_text_and_create_no_wallet() {
    let out = scratch("rr-out");
    let alpha_file = out.join("alpha.rlbackup");
    let beta_file = out.join("beta.rlbackup");
    let junk = out.join("junk.rlbackup");
    std::fs::write(&junk, b"not a backup at all").expect("write junk");

    // Alpha's backup, from its own folder.
    let dir_a = scratch("rr-a");
    let h = core_on(&dir_a);
    let guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    core_backup(&h, &alpha_file);
    drop(guard);
    h.stop();

    // Beta is the wallet on "this computer".
    let dir_b = scratch("rr-b");
    let h = core_on(&dir_b);
    let _guard = StopOnDrop::new(&h);
    create(&h, "beta");
    core_backup(&h, &beta_file);
    let before = wallet_files(&dir_b);
    let (app, vm) = app_at(Some(&h), Screen::OnboardingWelcome, 1024.0, 900.0);
    open_restore(&app, &vm);

    restore(&app, &vm, &junk, "gamma", PW);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_path_error().as_str(), DAMAGED);
    assert!(g.get_password().is_empty());

    restore(&app, &vm, &alpha_file, "gamma", WRONG);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_password_error().as_str(), WRONG_PASSWORD);
    assert!(g.get_password().is_empty());

    restore(&app, &vm, &beta_file, "delta", PW);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_form_error().as_str(), ALREADY_HERE);
    assert!(says(&app, ALREADY_HERE), "the form line shows");

    restore(&app, &vm, &alpha_file, "beta", PW);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_name_error().as_str(), NAME_TAKEN);

    assert_eq!(
        route(&vm),
        Screen::OnboardingRestoreBackup,
        "still on the form"
    );
    assert_eq!(wallet_files(&dir_b), before, "no wallet was created");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    let _ = std::fs::remove_dir_all(&out);
}

/// A watch-only wallet (restored from an xpub) backs up, and the section
/// says its file holds no keys. Red: the watch-only line removed.
#[test]
fn a_watch_only_wallet_backs_up() {
    let out = scratch("wo-out");
    let file = out.join("watch.rlbackup");
    let dir_a = scratch("wo-a");
    let h = core_on(&dir_a);
    let guard = StopOnDrop::new(&h);
    let xpub = create(&h, "alpha");
    drop(guard);
    h.stop();

    let dir_w = scratch("wo-w");
    let h = core_on(&dir_w);
    let _guard = StopOnDrop::new(&h);
    core_call(&h, move |core, rt| {
        rt.block_on(core.restore_wallet(RestoreWallet {
            name: "watch".to_owned(),
            password: SecretString::new(PW.to_owned()),
            source: RestoreSource::Xpub(xpub),
            birthday: None,
        }))
    })
    .expect("a watch-only wallet restores from the xpub");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);
    assert!(
        says(&app, WATCH_LINE),
        "the line says the file holds no keys"
    );
    back_up(&app, &vm, &file, PW, None);
    let done = app.global::<ToolsBackup>().get_done_text().to_string();
    assert!(
        done.starts_with("Backup saved ("),
        "a watch-only backup: {done}"
    );
    assert!(file.is_file());
    h.stop();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_w);
    let _ = std::fs::remove_dir_all(&out);
}

// ---- exit paths (008/009), no Core needed ------------------------------------

/// Type into both Tools boxes (the code box shown by a two-step hint).
fn fill_tools_boxes(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let tx = vm.lock().expect("vm lock").results_sender();
    let _ = tx.send(VmResult::Backup(BackupResult::TwoStep(true)));
    pump_until(vm, "the code box", |v| v.backup().code_shown());
    tick(2);
    type_into(app.as_ref(), &field(app, "Wallet password"), PW);
    type_into(app.as_ref(), &field(app, "Two-step code"), "123456");
    assert!(
        !app.global::<ToolsBackup>().get_password().is_empty(),
        "typed"
    );
}

/// A refused press (no Core here: the runtime is not available) empties
/// both boxes; one appended key is then the box's whole text. Red: the
/// press and its answer not clearing the boxes.
#[test]
fn tools_boxes_are_empty_after_a_refusal() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);
    fill_tools_boxes(&app, &vm);
    press(&app, "Back up");
    pump_until(&vm, "the refusal", |v| !v.backup().busy());
    assert!(tools_boxes_empty(&app), "refused: both boxes are empty");
    assert!(
        !app.global::<ToolsBackup>().get_password_error().is_empty(),
        "the refusal shows"
    );
    type_append(app.as_ref(), &field(&app, "Wallet password"), "x");
    assert_eq!(app.global::<ToolsBackup>().get_password().as_str(), "x");
}

/// Leaving Tools (the rail's Home) empties both boxes. Red: the Tools
/// route wipe without the backup boxes.
#[test]
fn tools_boxes_are_empty_after_leaving_the_page() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);
    fill_tools_boxes(&app, &vm);
    click(app.as_ref(), &get(&app, "Home", AccessibleRole::ListItem));
    tick(2);
    assert_eq!(route(&vm), Screen::Home);
    assert!(tools_boxes_empty(&app), "left: both boxes are empty");
}

/// The lock empties both Tools boxes. Red: no backup boxes in
/// `clear_secret_globals`, `show_lock` or the Tools route wipe.
#[test]
fn tools_boxes_are_empty_after_the_lock() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, 900.0);
    open_tools(&app, &vm);
    fill_tools_boxes(&app, &vm);
    vm.lock().expect("vm lock").show_lock();
    tick(2);
    assert_eq!(route(&vm), Screen::Lock);
    assert!(tools_boxes_empty(&app), "locked: both boxes are empty");
}

/// The restore screen's password box empties on Back and on a refusal.
/// Red: the restore route wipe removed.
#[test]
fn restore_box_is_empty_after_back_and_a_refusal() {
    let (app, vm) = app_at(None, Screen::OnboardingWelcome, 1024.0, 900.0);
    open_restore(&app, &vm);
    type_into(app.as_ref(), &field(&app, "Backup password"), PW);
    press(&app, "Back");
    tick(2);
    assert_eq!(route(&vm), Screen::OnboardingWelcome);
    assert!(
        app.global::<OnboardingRestoreBackup>()
            .get_password()
            .is_empty(),
        "Back: the box is empty"
    );

    open_restore(&app, &vm);
    restore(&app, &vm, Path::new("/nowhere/x.rlbackup"), "gamma", PW);
    let g = app.global::<OnboardingRestoreBackup>();
    assert!(g.get_password().is_empty(), "refused: the box is empty");
    assert!(!g.get_form_error().is_empty(), "the refusal shows");
}

/// The lock empties the restore screen's password box. Red: neither
/// `clear_secret_globals` nor the restore route wipe clears it.
#[test]
fn restore_box_is_empty_after_the_lock() {
    let (app, vm) = app_at(None, Screen::OnboardingWelcome, 1024.0, 900.0);
    open_restore(&app, &vm);
    type_into(app.as_ref(), &field(&app, "Backup password"), PW);
    vm.lock().expect("vm lock").show_lock();
    tick(2);
    assert_eq!(route(&vm), Screen::Lock);
    assert!(
        app.global::<OnboardingRestoreBackup>()
            .get_password()
            .is_empty(),
        "locked: the box is empty"
    );
}

/// Scroll the window (wheel steps over the form) until the control's
/// centre is in view, at most `steps` times; then check it is no wider than
/// the window. Panics when it never comes into view.
fn reach(app: &App, label: &str, role: AccessibleRole, (w, h): (f32, f32), steps: usize) {
    let over = slint::LogicalPosition::new(w / 2.0, h * 0.75);
    for _ in 0..=steps {
        if let Some(el) = shown(app, label, role) {
            let p = el.absolute_position();
            let size = el.size();
            let cy = p.y + size.height / 2.0;
            if cy >= 0.0 && cy < h {
                assert!(
                    p.x >= 0.0 && p.x + size.width <= w + 0.5,
                    "{label}: x {} + {} within {w}",
                    p.x,
                    size.width
                );
                return;
            }
        }
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position: over,
            delta_x: 0.0,
            delta_y: -60.0,
        });
        tick(2);
    }
    panic!("{label}: not in view at {w}x{h} after {steps} scroll steps");
}

/// Both screens fit: at 1024x700 every control is in view without
/// scrolling; at 480x360 every control comes into view by scrolling and is
/// no wider than the window. Red: a fixed width wider than 480 px.
#[test]
fn the_backup_screens_fit_both_window_sizes() {
    for (size, steps) in [((1024.0_f32, 700.0_f32), 0), ((480.0, 360.0), 30)] {
        let (app, _vm) = app_at(None, Screen::Tools, size.0, size.1);
        for f in ["Backup file", "Wallet password"] {
            reach(&app, f, AccessibleRole::TextInput, size, steps);
        }
        reach(&app, "Back up", AccessibleRole::Button, size, steps);
        let (app, _vm) = app_at(None, Screen::OnboardingRestoreBackup, size.0, size.1);
        for f in ["Backup file", "Wallet name", "Backup password"] {
            reach(&app, f, AccessibleRole::TextInput, size, steps);
        }
        for b in ["Restore", "Back"] {
            reach(&app, b, AccessibleRole::Button, size, steps);
        }
    }
}
