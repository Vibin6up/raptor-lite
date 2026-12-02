//! P6-V26b (finding 065 part A): the encrypted wallet-file backup in Tools
//! and "Restore from a backup file" on the welcome screen, driven through
//! the real controls (`support::input`: clicks and typed keys on visible,
//! enabled elements). P6-V48: "Save wallet file…" and "Choose wallet
//! file…" open the system's dialogs; here a `ScriptedDialog` answers them
//! (no test opens a real dialog).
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
use rl_gui::config::GuiConfig;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::backup::{
    ALREADY_HERE, BACKUP_FILTER, BackupResult, CHOOSE_BACKUP_FILE, DAMAGED, FILE_EXISTS,
    NAME_TAKEN, NO_FILE_CHOSEN, WRONG_PASSWORD,
};
use rl_gui::vm::file_dialog::{
    ALL_FILES, DialogAsk, IN_DATA_FOLDER, LOCKED_WHILE_SAVING, NO_DIALOG, ScriptedDialog,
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
/// The watch-only line P6-X35 took off the page (the owner, 11-26: it means
/// nothing to most users, and with no watch-only flag in Core it showed for
/// every wallet).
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

/// The scripted Save/Open dialog, installed in the VM (P6-V48); the test
/// queues its answers on the returned clone.
fn fake_dialog(vm: &Rc<Mutex<AppVm>>) -> ScriptedDialog {
    let d = ScriptedDialog::new();
    vm.lock()
        .expect("vm lock")
        .set_file_dialog(Box::new(d.clone()));
    d
}

/// A window that shows the backup card without scrolling (the consolidation
/// and export cards sit above it).
const TALL: f32 = 1_400.0;
/// The Save button (P6-V48).
const SAVE: &str = "Save wallet file…";
/// The restore screen's Open button (P6-V48).
const CHOOSE: &str = "Choose wallet file…";

/// Fill the backup section, press "Save wallet file…" with the dialog set
/// to answer `dest`; wait for Core's answer.
fn back_up(
    app: &Rc<App>,
    vm: &Rc<Mutex<AppVm>>,
    dialog: &ScriptedDialog,
    dest: &Path,
    password: &str,
    code: Option<&str>,
) {
    type_into(app.as_ref(), &field(app, "Wallet password"), password);
    if let Some(c) = code {
        type_into(app.as_ref(), &field(app, "2FA code"), c);
    }
    dialog.answer(Some(dest.to_path_buf()));
    press(app, SAVE);
    pump_until(vm, "the backup's answer", |v| !v.backup().busy());
}

/// "Choose wallet file…" with the dialog set to answer `answer`; wait until
/// the screen took the answer.
fn choose(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>, dialog: &ScriptedDialog, answer: Option<&Path>) {
    dialog.answer(answer.map(Path::to_path_buf));
    press(app, CHOOSE);
    pump_until(vm, "the Open dialog's answer", |v| {
        !v.restore_backup().busy()
    });
}

/// Welcome → "Import a Key or Wallet" → the chooser's backup row (P6-X165:
/// the backup choice left the welcome screen for the chooser page).
fn open_restore(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    press(app, "Import a Key or Wallet");
    tick(2);
    assert_eq!(route(vm), Screen::OnboardingImportChoose);
    click(
        app.as_ref(),
        &get(app, "Raptor Lite backup file", AccessibleRole::ListItem),
    );
    tick(2);
    assert_eq!(route(vm), Screen::OnboardingRestoreBackup);
}

/// Choose `src` in the Open dialog, fill the form and press Restore; wait
/// for Core's answer.
fn restore(
    app: &Rc<App>,
    vm: &Rc<Mutex<AppVm>>,
    dialog: &ScriptedDialog,
    src: &Path,
    name: &str,
    password: &str,
) {
    choose(app, vm, dialog, Some(src));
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

    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);
    back_up(&app, &vm, &dialog, &file, PW, None);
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
    let dialog = fake_dialog(&vm);
    open_restore(&app, &vm);
    assert!(
        says(
            &app,
            "The wallet opens locked, then catches up from where the backup was made."
        ),
        "the catch-up line"
    );
    restore(&app, &vm, &dialog, &file, "alpha", PW);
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

/// P6-V48: the Save dialog's file is written — not the suggested name, not
/// anywhere else. The dialog opened on `raptor-lite-wallet-<date>.rlbackup`
/// with the backup filter. Red (the brief's mutation): the backup written
/// to the suggested name, the dialog's path ignored.
#[test]
fn the_backup_goes_to_the_file_the_save_dialog_returned() {
    let out = scratch("sv-out");
    let chosen = out.join("my-chosen-copy.rlbackup");
    let dir = scratch("sv");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    back_up(&app, &vm, &dialog, &chosen, PW, None);
    let asked = dialog.asked();
    let [
        DialogAsk::Save {
            suggested_name,
            filter,
        },
    ] = asked.as_slice()
    else {
        panic!("one Save dialog: {asked:?}");
    };
    assert!(
        suggested_name.starts_with("raptor-lite-wallet-")
            && suggested_name.ends_with(".rlbackup")
            && !suggested_name.contains(['/', '\\']),
        "a bare suggested name: {suggested_name}"
    );
    assert_eq!(*filter, BACKUP_FILTER);
    assert!(chosen.is_file(), "the chosen file was written");
    assert_eq!(
        files_in(&out),
        vec!["my-chosen-copy.rlbackup".to_owned()],
        "only the chosen file, no temporary file"
    );
    assert!(
        !Path::new(suggested_name).exists(),
        "nothing at the suggested name"
    );
    assert!(tools_boxes_empty(&app), "done: the boxes are empty");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X29 (delta a3 GPT F1): a name the Save dialog returned free was
/// never asked about, so a file that appears there after the dialog
/// answered (another program, within the backup's few seconds) is kept:
/// FILE_EXISTS, its bytes untouched, no temporary file beside it, both
/// boxes empty. Red: V48 replaced any returned name with an extension.
#[test]
fn a_file_that_appears_after_the_dialog_answered_is_kept() {
    let out = scratch("late-out");
    let chosen = out.join("late.rlbackup");
    let dir = scratch("late");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    type_into(app.as_ref(), &field(&app, "Wallet password"), PW);
    // The scripted dialog answers inside the click; the answer waits in the
    // result channel until the next pump.
    dialog.answer(Some(chosen.clone()));
    press(&app, SAVE);
    std::fs::write(&chosen, b"someone else's file").expect("write the late file");
    pump_until(&vm, "the backup's answer", |v| !v.backup().busy());
    let g = app.global::<ToolsBackup>();
    assert_eq!(g.get_file_error().as_str(), FILE_EXISTS);
    assert!(g.get_done_text().is_empty(), "no success line");
    assert_eq!(
        std::fs::read(&chosen).expect("read back"),
        b"someone else's file",
        "the late file is kept"
    );
    assert_eq!(
        files_in(&out),
        vec!["late.rlbackup".to_owned()],
        "no temporary file"
    );
    assert!(tools_boxes_empty(&app), "both boxes are empty");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-V48: Cancel in the Save dialog writes nothing and says nothing: no
/// line, no file (not at the suggested name either). P6-X29 (delta a3 GPT
/// F4): the password box is empty after it (it kept its text before). Red:
/// a cancel that goes on with the suggested name, or keeps the password.
#[test]
fn cancel_in_the_save_dialog_writes_nothing_and_says_nothing() {
    let dir = scratch("cx");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    type_into(app.as_ref(), &field(&app, "Wallet password"), PW);
    dialog.answer(None);
    press(&app, SAVE);
    // Long enough for a backup Core would have written (one KDF run).
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let _ = vm.lock().expect("vm lock").pump_results();
        tick(1);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!vm.lock().expect("vm lock").backup().busy(), "not busy");
    let g = app.global::<ToolsBackup>();
    assert!(
        g.get_done_text().is_empty()
            && g.get_file_error().is_empty()
            && g.get_password_error().is_empty()
            && g.get_code_error().is_empty(),
        "says nothing"
    );
    let asked = dialog.asked();
    let [DialogAsk::Save { suggested_name, .. }] = asked.as_slice() else {
        panic!("one Save dialog: {asked:?}");
    };
    assert!(
        !Path::new(suggested_name).exists(),
        "nothing at the suggested name"
    );
    assert!(
        tools_boxes_empty(&app),
        "Cancel: both secret boxes are empty"
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V48: a file the Save dialog returned that exists (the dialog asked,
/// the user said replace) is replaced atomically: a wrong password leaves
/// it byte-identical with no temporary file beside it; the right one puts
/// the new owner-only backup in its place in one rename. A name without an
/// extension gets `.rlbackup`, which the dialog never asked about, so an
/// existing `.rlbackup` there is kept (V26b's sentence). Red: V26b's
/// no-overwrite (FILE_EXISTS for the dialog's own file).
#[test]
fn a_confirmed_existing_file_is_replaced_atomically() {
    let out = scratch("ex-out");
    let existing = out.join("taken.rlbackup");
    std::fs::write(&existing, b"keep these bytes").expect("write the existing file");
    let dir = scratch("ex");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    back_up(&app, &vm, &dialog, &existing, WRONG, None);
    let g = app.global::<ToolsBackup>();
    assert_eq!(g.get_password_error().as_str(), "Wrong password");
    assert!(g.get_done_text().is_empty(), "no success line");
    assert_eq!(
        std::fs::read(&existing).expect("read back"),
        b"keep these bytes",
        "wrong: the existing file is byte-identical"
    );
    assert_eq!(
        files_in(&out),
        vec!["taken.rlbackup".to_owned()],
        "wrong: no temporary file"
    );
    assert!(tools_boxes_empty(&app), "wrong: the boxes are empty");

    back_up(&app, &vm, &dialog, &out.join("taken"), PW, None);
    let g = app.global::<ToolsBackup>();
    assert_eq!(g.get_file_error().as_str(), FILE_EXISTS);
    assert_eq!(
        std::fs::read(&existing).expect("read back"),
        b"keep these bytes",
        "an added extension never replaces"
    );

    back_up(&app, &vm, &dialog, &existing, PW, None);
    let g = app.global::<ToolsBackup>();
    let done = g.get_done_text().to_string();
    assert!(done.starts_with("Backup saved ("), "replaced: {done}");
    assert!(g.get_file_error().is_empty(), "no file line");
    let bytes = std::fs::read(&existing).expect("read back");
    assert!(
        bytes.len() > 64 && bytes != b"keep these bytes",
        "the new backup is in place"
    );
    assert_eq!(
        files_in(&out),
        vec!["taken.rlbackup".to_owned()],
        "replaced: no temporary file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&existing)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "a new owner-only file, not the old one rewritten"
        );
    }
    assert!(tools_boxes_empty(&app), "done: the boxes are empty");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-V48: the success line names the file only — never its folder.
/// Red: the line naming the whole path (V26b's "to <path>").
#[test]
fn the_success_line_names_the_file_only() {
    let out = scratch("nm-out");
    let file = out.join("named-copy.rlbackup");
    let dir = scratch("nm");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    back_up(&app, &vm, &dialog, &file, PW, None);
    let done = app.global::<ToolsBackup>().get_done_text().to_string();
    assert!(
        done.starts_with("Backup saved (") && done.ends_with(") as named-copy.rlbackup"),
        "the line: {done}"
    );
    let folder = out.to_string_lossy().into_owned();
    assert!(
        !done.contains(folder.as_str()) && !done.contains(['/', '\\']),
        "no folder in the line: {done}"
    );
    assert!(says(&app, &done), "the line shows");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-V48: the restore screen opens the file the Open dialog returned
/// (Core reads it: a junk file is refused as damaged), and Cancel in a
/// second Open dialog leaves the screen as it was (the file, the typed name
/// and password). Restore before any file asks for one. Red: an Open answer
/// that is dropped, or a cancel that forgets the chosen file.
#[test]
fn restore_opens_the_chosen_file_and_cancel_keeps_the_screen() {
    let out = scratch("op-out");
    let junk = out.join("picked-junk.rlbackup");
    std::fs::write(&junk, b"not a backup at all").expect("write junk");
    let dir = scratch("op");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm) = app_at(Some(&h), Screen::OnboardingWelcome, 1024.0, 900.0);
    let dialog = fake_dialog(&vm);
    open_restore(&app, &vm);
    assert!(says(&app, NO_FILE_CHOSEN), "no file yet");

    type_into(app.as_ref(), &field(&app, "Wallet name"), "gamma");
    type_into(app.as_ref(), &field(&app, "Backup password"), PW);
    press(&app, "Restore");
    tick(2);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_file_error().as_str(), CHOOSE_BACKUP_FILE);

    choose(&app, &vm, &dialog, Some(&junk));
    assert_eq!(
        dialog.asked(),
        vec![DialogAsk::Open {
            filters: vec![BACKUP_FILTER, ALL_FILES]
        }],
        "P6-X29 (delta a3 F2): backup files first, then all files"
    );
    assert!(says(&app, "picked-junk.rlbackup"), "the chosen file's name");
    let g = app.global::<OnboardingRestoreBackup>();
    assert!(g.get_file_error().is_empty(), "the file line cleared");
    type_into(app.as_ref(), &field(&app, "Backup password"), PW);

    choose(&app, &vm, &dialog, None);
    let g = app.global::<OnboardingRestoreBackup>();
    assert!(says(&app, "picked-junk.rlbackup"), "cancel: the file stays");
    assert_eq!(g.get_name().as_str(), "gamma", "cancel: the name stays");
    assert!(!g.get_password().is_empty(), "cancel: the password stays");
    assert!(
        g.get_file_error().is_empty() && g.get_form_error().is_empty(),
        "cancel: no line"
    );
    assert_eq!(route(&vm), Screen::OnboardingRestoreBackup);

    let app2 = app.clone();
    press(&app, "Restore");
    pump_until(&vm, "the restore's answer", move |_| {
        !app2.global::<OnboardingRestoreBackup>().get_busy()
    });
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(
        g.get_file_error().as_str(),
        DAMAGED,
        "Core read the chosen file"
    );
    assert!(wallet_files(&dir).is_empty(), "no wallet was created");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-V48: the lock while the Save dialog is open drops its answer: no
/// backup starts and no line shows behind the lock screen. Red: the answer
/// applied after the lock (the emptied box then says "Enter the wallet
/// password").
#[test]
fn a_save_answer_after_the_lock_is_dropped() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);
    type_into(app.as_ref(), &field(&app, "Wallet password"), PW);
    dialog.answer(Some(PathBuf::from("/nowhere/late.rlbackup")));
    // The answer waits in the result channel until the next pump.
    press(&app, SAVE);
    vm.lock().expect("vm lock").show_lock();
    tick(2);
    pump_until(&vm, "the dropped answer", |v| !v.backup().busy());
    let g = app.global::<ToolsBackup>();
    assert!(
        g.get_password_error().is_empty() && g.get_file_error().is_empty(),
        "no line"
    );
    assert!(tools_boxes_empty(&app), "locked: both boxes are empty");
    assert_eq!(route(&vm), Screen::Lock);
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

    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);
    pump_until(&vm, "the code box", |v| v.backup().code_shown());
    tick(2);
    assert!(shown(&app, "2FA code", AccessibleRole::TextInput).is_some());

    back_up(&app, &vm, &dialog, &file, PW, None);
    let code_error = app.global::<ToolsBackup>().get_code_error().to_string();
    assert!(!code_error.is_empty(), "the code is asked for");
    assert!(!file.exists(), "nothing written without the code");
    assert!(tools_boxes_empty(&app));

    back_up(
        &app,
        &vm,
        &dialog,
        &file,
        PW,
        Some(&code_at(&key, step + 1)),
    );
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
    let dialog = fake_dialog(&vm);
    open_restore(&app, &vm);

    restore(&app, &vm, &dialog, &junk, "gamma", PW);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_file_error().as_str(), DAMAGED);
    assert!(g.get_password().is_empty());

    restore(&app, &vm, &dialog, &alpha_file, "gamma", WRONG);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_password_error().as_str(), WRONG_PASSWORD);
    // P6-X29 (delta a3 GPT F7): a damaged password-check header reads the
    // same, so the line names both.
    assert_eq!(
        g.get_password_error().as_str(),
        "Wrong password, or the backup file is damaged."
    );
    assert!(g.get_password().is_empty());

    restore(&app, &vm, &dialog, &beta_file, "delta", PW);
    let g = app.global::<OnboardingRestoreBackup>();
    assert_eq!(g.get_form_error().as_str(), ALREADY_HERE);
    assert!(says(&app, ALREADY_HERE), "the form line shows");

    restore(&app, &vm, &dialog, &alpha_file, "beta", PW);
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

/// A watch-only wallet (restored from an xpub) backs up. P6-X35: the
/// section no longer carries the watch-only line (the owner, 11-26). Red on
/// base: the line was there.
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
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);
    assert!(!says(&app, WATCH_LINE), "the watch-only line is gone");
    back_up(&app, &vm, &dialog, &file, PW, None);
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
    type_into(app.as_ref(), &field(app, "2FA code"), "123456");
    assert!(
        !app.global::<ToolsBackup>().get_password().is_empty(),
        "typed"
    );
}

/// A refused backup (no Core here: the runtime is not available) empties
/// both boxes; one appended key is then the box's whole text. Red: the
/// dialog's file and Core's answer not clearing the boxes.
#[test]
fn tools_boxes_are_empty_after_a_refusal() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);
    fill_tools_boxes(&app, &vm);
    dialog.answer(Some(PathBuf::from("/nowhere/x.rlbackup")));
    press(&app, SAVE);
    pump_until(&vm, "the refusal", |v| !v.backup().busy());
    assert!(tools_boxes_empty(&app), "refused: both boxes are empty");
    assert!(
        !app.global::<ToolsBackup>().get_password_error().is_empty(),
        "the refusal shows"
    );
    type_append(app.as_ref(), &field(&app, "Wallet password"), "x");
    assert_eq!(app.global::<ToolsBackup>().get_password().as_str(), "x");
}

/// P6-X29 (delta a3 GPT F4): Cancel in the Save dialog empties both boxes
/// (the password and the two-step code) and says nothing; no backup is
/// tried (no Core here, so a try would show the runtime's refusal). Red:
/// the boxes kept their text after a cancel.
#[test]
fn tools_boxes_are_empty_after_a_cancel() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);
    fill_tools_boxes(&app, &vm);
    dialog.answer(None);
    press(&app, SAVE);
    pump_until(&vm, "the cancel", |v| !v.backup().busy());
    assert!(tools_boxes_empty(&app), "cancel: both boxes are empty");
    let g = app.global::<ToolsBackup>();
    assert!(
        g.get_password_error().is_empty()
            && g.get_code_error().is_empty()
            && g.get_file_error().is_empty()
            && g.get_done_text().is_empty(),
        "cancel says nothing (no backup was tried)"
    );
    type_append(app.as_ref(), &field(&app, "Wallet password"), "x");
    assert_eq!(app.global::<ToolsBackup>().get_password().as_str(), "x");
}

/// Leaving Tools (the rail's Home) empties both boxes. Red: the Tools
/// route wipe without the backup boxes.
#[test]
fn tools_boxes_are_empty_after_leaving_the_page() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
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
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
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
    let dialog = fake_dialog(&vm);
    open_restore(&app, &vm);
    type_into(app.as_ref(), &field(&app, "Backup password"), PW);
    press(&app, "Back");
    tick(2);
    // P6-X165: the page is entered through the chooser; Back returns there.
    assert_eq!(route(&vm), Screen::OnboardingImportChoose);
    assert!(
        app.global::<OnboardingRestoreBackup>()
            .get_password()
            .is_empty(),
        "Back: the box is empty"
    );

    click(
        app.as_ref(),
        &get(&app, "Raptor Lite backup file", AccessibleRole::ListItem),
    );
    tick(2);
    assert_eq!(route(&vm), Screen::OnboardingRestoreBackup);
    restore(
        &app,
        &vm,
        &dialog,
        Path::new("/nowhere/x.rlbackup"),
        "gamma",
        PW,
    );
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

/// Both screens fit: at 1024x700 the restore screen's controls are in view
/// without scrolling, the Tools card's after scrolling; at 480x360 every
/// control comes into view by scrolling and is no wider than the window. Red:
/// a fixed width wider than 480 px.
#[test]
fn the_backup_screens_fit_both_window_sizes() {
    for (size, steps) in [((1024.0_f32, 700.0_f32), 0), ((480.0, 360.0), 30)] {
        let (app, _vm) = app_at(None, Screen::Tools, size.0, size.1);
        reach(&app, "Wallet password", AccessibleRole::TextInput, size, 30);
        reach(&app, SAVE, AccessibleRole::Button, size, 30);
        let (app, _vm) = app_at(None, Screen::OnboardingRestoreBackup, size.0, size.1);
        for f in ["Wallet name", "Backup password"] {
            reach(&app, f, AccessibleRole::TextInput, size, steps);
        }
        for b in [CHOOSE, "Restore", "Back"] {
            reach(&app, b, AccessibleRole::Button, size, steps);
        }
    }
}

// ---- P6-X13: the Save guards (V48-R notes) -----------------------------------

/// The app's data folder is `dir`: gui.toml's defaults for it, handed over
/// the way `bootstrap` does at start.
fn data_folder_is(vm: &Rc<Mutex<AppVm>>, dir: &Path) {
    vm.lock()
        .expect("vm lock")
        .apply_gui_config(GuiConfig::defaults(dir.to_path_buf()));
}

/// The lock screen's Password box and Unlock; wait for the unlock.
fn unlock(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    type_into(
        app.as_ref(),
        &get(app, "Password", AccessibleRole::TextInput),
        PW,
    );
    press(app, "Unlock");
    pump_until(vm, "the unlock", AppVm::is_unlocked);
    tick(2);
}

/// This toast is on screen now.
fn toast_shows(app: &App, text: &str) -> bool {
    app.get_toast_visible() && app.get_toast_message().as_str() == text
}

/// P6-X13 item 1: a Save into the app's data folder is refused before
/// anything is written — Core's live wallet file is never replaced (same
/// file, still a database); a new name there, one in a subfolder and one
/// reached through a symlink (Linux) are never created — and the file line
/// says why. A normal folder still saves. Red (`rl_core::in_data_folder`
/// answering `false`, which turns off the app's early check and Core's
/// own): the backup replaces the wallet file. With only the app's early
/// check gone the test stays green: since P6-X29 Core refuses the same
/// target with the same line (P6-X43, fix-check a3 F5c).
#[test]
fn a_save_into_the_data_folder_is_refused() {
    let out = scratch("dg-out");
    let dir = scratch("dg");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    data_folder_is(&vm, &dir);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    let wallets = dir.join("regtest").join("wallets");
    let db = wallets.join("alpha.sqlite");
    assert!(db.is_file(), "the wallet file");
    #[cfg(unix)]
    let ino_before = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&db).expect("meta").ino()
    };
    let mut targets = vec![
        db.clone(),
        dir.join("new-copy.rlbackup"),
        wallets.join("sub-copy.rlbackup"),
    ];
    #[cfg(unix)]
    {
        let link = out.join("into-data");
        std::os::unix::fs::symlink(&dir, &link).expect("symlink");
        targets.push(link.join("sym-copy.rlbackup"));
    }
    for t in &targets {
        back_up(&app, &vm, &dialog, t, PW, None);
        let err = app.global::<ToolsBackup>().get_file_error().to_string();
        assert_eq!(err, IN_DATA_FOLDER, "refused: {}", t.display());
        assert!(
            app.global::<ToolsBackup>().get_done_text().is_empty(),
            "no success line"
        );
        assert!(says(&app, IN_DATA_FOLDER), "the line shows");
        assert!(tools_boxes_empty(&app), "the boxes are empty");
    }
    // Core itself writes its live file (sync state), so its bytes may move;
    // the file is still Core's own (a replace renames a new file over it).
    let after = std::fs::read(&db).expect("read back");
    assert!(
        after.starts_with(b"SQLite format 3\0"),
        "still Core's database"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::metadata(&db).expect("meta").ino(),
            ino_before,
            "the wallet file was never replaced"
        );
    }
    for p in [
        dir.join("new-copy.rlbackup"),
        dir.join("sym-copy.rlbackup"),
        wallets.join("sub-copy.rlbackup"),
    ] {
        assert!(!p.exists(), "never created: {}", p.display());
    }
    for d in [&dir, &wallets] {
        assert!(
            files_in(d).iter().all(|n| !n.starts_with(".rl-save-")),
            "no temporary file"
        );
    }

    let fine = out.join("fine-copy.rlbackup");
    back_up(&app, &vm, &dialog, &fine, PW, None);
    let done = app.global::<ToolsBackup>().get_done_text().to_string();
    assert!(
        done.starts_with("Backup saved ("),
        "a normal folder: {done}"
    );
    assert!(fine.is_file(), "the normal folder's file was written");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// The backup section's answer was the data-folder line, with no success
/// line and empty boxes.
#[cfg(unix)]
fn refused_as_data_folder(app: &Rc<App>, what: &str) {
    let g = app.global::<ToolsBackup>();
    assert_eq!(g.get_file_error().as_str(), IN_DATA_FOLDER, "{what}");
    assert!(g.get_done_text().is_empty(), "no success line: {what}");
    assert!(tools_boxes_empty(app), "the boxes are empty: {what}");
}

/// The file's inode (a Replace renames a new file over it).
#[cfg(unix)]
fn ino(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).expect("meta").ino()
}

/// P6-X51 (X43-R C1 tests): the wallets folder is a link to another disk.
/// A backup whose Save names the live wallet file by its real path (the
/// dialog asked about Replace), or a new name there, is refused with the
/// data-folder line; the wallet file keeps its inode and no temporary file
/// stays. Red: the shared rule root-only (`rl_core::in_data_folder`, which
/// turns off the app's early check and Core's): the backup is renamed over
/// the wallet file.
#[cfg(unix)]
#[test]
fn a_backup_replace_into_a_linked_wallets_folder_is_refused() {
    let dir = scratch("lw");
    let disk = scratch("lw-disk");
    let real = disk.join("wallets");
    std::fs::create_dir_all(&real).expect("real wallets");
    std::fs::create_dir_all(dir.join("regtest")).expect("chain dir");
    std::os::unix::fs::symlink(&real, dir.join("regtest").join("wallets")).expect("link");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    data_folder_is(&vm, &dir);
    vm.lock()
        .expect("vm lock")
        .set_gui_settings(rl_core::Chain::Regtest, false);
    let dialog = fake_dialog(&vm);
    open_tools(&app, &vm);

    let db = real.join("alpha.sqlite");
    let before = ino(&db);
    for t in [db.clone(), real.join("new-copy.rlbackup")] {
        back_up(&app, &vm, &dialog, &t, PW, None);
        refused_as_data_folder(&app, &t.display().to_string());
    }
    assert_eq!(ino(&db), before, "the wallet file was never replaced");
    assert!(!real.join("new-copy.rlbackup").exists(), "never created");
    assert!(
        files_in(&real).iter().all(|n| !n.starts_with(".rl-")),
        "no temporary file: {:?}",
        files_in(&real)
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&disk);
}

/// P6-X51 (the note under X43-R C1): the wallet file itself is a link to
/// another folder. A backup whose Save names that real file (Replace) is
/// refused by the app's early check (Core sees only the temporary name
/// beside it, which is outside every folder it knows); the real file keeps
/// its inode, and a new name beside it still saves. Red: the app's check
/// given another chain (whose wallets folder holds no link): the backup
/// is renamed over the real file.
#[cfg(unix)]
#[test]
fn a_backup_replace_over_a_linked_wallet_file_is_refused() {
    let dir = scratch("lf");
    let disk = scratch("lf-disk");
    let h = core_on(&dir);
    let guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    drop(guard);
    h.stop();
    // The wallet file moves to the "other disk" and is linked back.
    let wallets = dir.join("regtest").join("wallets");
    for name in files_in(&wallets) {
        if name.starts_with("alpha.sqlite") {
            std::fs::rename(wallets.join(&name), disk.join(&name)).expect("move");
        }
    }
    let real = disk.join("alpha.sqlite");
    std::os::unix::fs::symlink(&real, wallets.join("alpha.sqlite")).expect("link");

    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm) = app_at(Some(&h), Screen::Lock, 1024.0, TALL);
    data_folder_is(&vm, &dir);
    vm.lock()
        .expect("vm lock")
        .set_gui_settings(rl_core::Chain::Regtest, false);
    let dialog = fake_dialog(&vm);
    unlock(&app, &vm);
    open_tools(&app, &vm);

    let before = ino(&real);
    back_up(&app, &vm, &dialog, &real, PW, None);
    refused_as_data_folder(&app, "the real wallet file");
    assert_eq!(ino(&real), before, "the wallet file was never replaced");
    let fine = disk.join("beside.rlbackup");
    back_up(&app, &vm, &dialog, &fine, PW, None);
    let done = app.global::<ToolsBackup>().get_done_text().to_string();
    assert!(done.starts_with("Backup saved ("), "beside it: {done}");
    assert!(
        files_in(&disk).iter().all(|n| !n.starts_with(".rl-")),
        "no temporary file: {:?}",
        files_in(&disk)
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&disk);
}

/// P6-X13 item 2: the auto-lock fires while the Save dialog is open (an
/// open dialog never pauses it: the tick's clock seam passes the idle
/// limit); the answer that comes after the lock writes nothing; the next
/// unlock says "The wallet locked while the Save dialog was open. Nothing
/// was saved." — not over the lock screen, and once: a later lock and
/// unlock says nothing. Red: V48's silent drop (no line after the unlock).
#[test]
fn a_lock_with_the_save_dialog_open_says_so_once_after_the_unlock() {
    let out = scratch("lk-out");
    let dir = scratch("lk");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    create(&h, "alpha");
    core_call(&h, |core, rt| rt.block_on(core.lock()));
    let (app, vm) = app_at(Some(&h), Screen::Lock, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    unlock(&app, &vm);
    open_tools(&app, &vm);

    type_into(app.as_ref(), &field(&app, "Wallet password"), PW);
    dialog.hold();
    press(&app, SAVE);
    assert!(
        vm.lock().expect("vm lock").backup().busy(),
        "the dialog is open"
    );
    {
        let later = Duration::from_secs(3601);
        let mut v = vm.lock().expect("vm lock");
        v.on_auto_lock_tick_at(Instant::now() + later, SystemTime::now() + later);
    }
    pump_until(&vm, "the auto-lock", |v| {
        v.route() == Screen::Lock && !v.is_unlocked()
    });
    assert!(
        !toast_shows(&app, LOCKED_WHILE_SAVING),
        "nothing over the lock screen"
    );
    // The user picks a file in the still-open dialog: the answer lands now.
    let late = out.join("late-copy.rlbackup");
    assert!(dialog.release(Some(late.clone())), "the dialog was open");
    pump_until(&vm, "the dropped answer", |v| !v.backup().busy());
    assert!(files_in(&out).is_empty(), "nothing written");
    assert!(
        app.global::<ToolsBackup>().get_file_error().is_empty(),
        "no line behind the lock screen"
    );

    unlock(&app, &vm);
    assert!(
        toast_shows(&app, LOCKED_WHILE_SAVING),
        "the note after the unlock: {:?}",
        app.get_toast_message()
    );
    // Once: the toast goes, then a later lock and unlock says nothing.
    vm.lock().expect("vm lock").on_toast_dismissed();
    press(&app, "Lock wallet");
    pump_until(&vm, "the lock", |v| {
        v.route() == Screen::Lock && !v.is_unlocked()
    });
    unlock(&app, &vm);
    assert!(
        !toast_shows(&app, LOCKED_WHILE_SAVING),
        "the note shows once"
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X13 item 3: no dialog can open (Linux without the desktop portal or
/// zenity): "Save wallet file…" says so on its file line instead of
/// nothing. P6-X29 (delta a3 GPT F4): both secret boxes are empty after
/// it (the password stayed in its box before). Red: V48's silent cancel,
/// or a box that keeps its text.
#[test]
fn save_says_when_no_file_dialog_can_open() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
    let dialog = fake_dialog(&vm);
    dialog.set_available(false);
    open_tools(&app, &vm);
    fill_tools_boxes(&app, &vm);
    press(&app, SAVE);
    pump_until(&vm, "the answer", |v| !v.backup().busy());
    assert_eq!(
        app.global::<ToolsBackup>().get_file_error().as_str(),
        NO_DIALOG
    );
    assert!(says(&app, NO_DIALOG), "the line shows");
    assert!(tools_boxes_empty(&app), "no dialog: both boxes are empty");
}

/// P6-X13 item 3: the restore screen's "Choose wallet file…" says so too.
/// Red: V48's silent cancel.
#[test]
fn choose_says_when_no_file_dialog_can_open() {
    let (app, vm) = app_at(None, Screen::OnboardingWelcome, 1024.0, 900.0);
    let dialog = fake_dialog(&vm);
    dialog.set_available(false);
    open_restore(&app, &vm);
    press(&app, CHOOSE);
    pump_until(&vm, "the answer", |v| !v.restore_backup().busy());
    assert_eq!(
        app.global::<OnboardingRestoreBackup>()
            .get_file_error()
            .as_str(),
        NO_DIALOG
    );
    assert!(says(&app, NO_DIALOG), "the line shows");
    assert!(says(&app, NO_FILE_CHOSEN), "still no file");
}

// ---- P6-X80: the old-backup question on Home ----------------------------------
//
// Core's side (the restore holds an old backup's unconfirmed sends, the
// rebroadcast waits for the answer, the answers) is rl-core's
// restore_coverage scenarios 25-28: rl-gui has no access to a wallet file,
// so it cannot age a send inside a backup. These tests inject Core's read as
// it lands and drive the card's real buttons into the real Core.

/// Home on an unlocked wallet with nothing held, after the Home entry's own
/// `Core::held_sends` read landed (the command thread runs calls in order:
/// a later call's answer means the read's answer is in the channel).
fn x80_home(tag: &str) -> (PathBuf, CoreHandle, Rc<App>, Rc<Mutex<AppVm>>) {
    let dir = scratch(tag);
    let h = core_on(&dir);
    create(&h, "alpha");
    let (app, vm) = app_at(Some(&h), Screen::Home, 1024.0, TALL);
    core_call(&h, |_core, _rt| ());
    let _ = vm.lock().expect("vm lock").pump_results();
    assert_eq!(
        vm.lock().expect("vm lock").home().held_sends(),
        None,
        "this wallet holds nothing: no card"
    );
    tick(2);
    (dir, h, app, vm)
}

/// Core's read lands with the question: `count` held sends, the oldest made
/// three days ago.
fn x80_ask(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>, count: u32) -> String {
    let since = i64::try_from(unix_now()).expect("the clock fits") - 3 * 86_400;
    {
        let mut v = vm.lock().expect("vm lock");
        v.results_sender()
            .send(VmResult::HeldSends(Some(rl_core::api::HeldSends {
                count,
                since,
            })))
            .expect("result channel");
        assert!(v.pump_results(), "the read is applied");
    }
    tick(2);
    app.global::<rl_gui::Home>()
        .get_held_sends_text()
        .to_string()
}

/// P6-X80 item 1: **the question shows on Home, and "Don't send" answers
/// it.** The card reads the count (plural) and asks; "Don't send" (the
/// default) goes to Core as `false`, the buttons wait while it is out, and
/// the card goes once Core took it.
/// Red: the buttons' answers swapped (or no card).
#[test]
fn the_old_backup_question_shows_on_home_and_dont_send_answers_it() {
    let (dir, h, app, vm) = x80_home("x80-keep");
    let _guard = StopOnDrop::new(&h);

    let text = x80_ask(&app, &vm, 2);
    assert!(
        text.starts_with("This backup has 2 unconfirmed payments from ")
            && text.ends_with(
                ". They may have been dropped already, and you may have paid again since. \
                 Send them again?"
            ),
        "the question: {text}"
    );
    assert!(
        shown(&app, &text, AccessibleRole::Text).is_some(),
        "the question is on Home"
    );
    assert!(shown(&app, "Send again", AccessibleRole::Button).is_some());

    press(&app, "Don't send");
    assert_eq!(
        vm.lock().expect("vm lock").home().held_answer(),
        Some(false),
        "Don't send goes to Core as `false`"
    );
    tick(1);
    assert!(
        app.global::<rl_gui::Home>().get_held_sends_busy(),
        "the buttons wait for Core"
    );
    pump_until(&vm, "Core's answer", |v| v.home().held_answer().is_none());
    tick(2);
    assert!(
        !app.global::<rl_gui::Home>().get_held_sends_shown(),
        "answered: the card goes"
    );
    assert!(shown(&app, "Don't send", AccessibleRole::Button).is_none());
    assert!(shown(&app, &text, AccessibleRole::Text).is_none());

    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X80 item 1: **"Send again" answers the question with `true`.** One
/// held send reads in the singular.
/// Red: the buttons' answers swapped.
#[test]
fn send_again_answers_the_old_backup_question() {
    let (dir, h, app, vm) = x80_home("x80-again");
    let _guard = StopOnDrop::new(&h);

    let text = x80_ask(&app, &vm, 1);
    assert!(
        text.starts_with("This backup has 1 unconfirmed payment from ")
            && text.ends_with(
                ". It may have been dropped already, and you may have paid again since. \
                 Send it again?"
            ),
        "the singular: {text}"
    );
    press(&app, "Send again");
    assert_eq!(
        vm.lock().expect("vm lock").home().held_answer(),
        Some(true),
        "Send again goes to Core as `true`"
    );
    pump_until(&vm, "Core's answer", |v| v.home().held_answer().is_none());
    tick(2);
    assert!(
        !app.global::<rl_gui::Home>().get_held_sends_shown(),
        "answered: the card goes"
    );
    assert!(shown(&app, "Send again", AccessibleRole::Button).is_none());

    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X80 item 1: **a refused answer keeps the question.** Core refused it
/// (here a lock that raced the click): the card stays with its buttons
/// working again, and a toast says the answer was not saved.
/// Red: a refusal that hides the card.
#[test]
fn a_refused_answer_keeps_the_old_backup_question() {
    let (app, vm) = app_at(None, Screen::Home, 1024.0, TALL);
    let text = x80_ask(&app, &vm, 2);
    assert!(shown(&app, &text, AccessibleRole::Text).is_some());
    {
        let mut v = vm.lock().expect("vm lock");
        v.results_sender()
            .send(VmResult::HeldSendsAnswered(Err(
                rl_core::api::CoreError::WalletLocked,
            )))
            .expect("result channel");
        assert!(v.pump_results(), "the refusal is applied");
    }
    tick(2);
    let g = app.global::<rl_gui::Home>();
    assert!(g.get_held_sends_shown(), "the card stays");
    assert!(!g.get_held_sends_busy(), "its buttons work again");
    assert!(shown(&app, "Don't send", AccessibleRole::Button).is_some());
    assert!(
        toast_shows(&app, rl_gui::vm::home::HELD_SENDS_NOT_SAVED),
        "the toast says so"
    );
}
