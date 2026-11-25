//! P6-V46: Tools → "Export transactions", driven through the real controls
//! (`support::input`: clicks and typed keys on visible, enabled elements;
//! mouse-wheel notches on the date picker's wheels). The wallet's rows come
//! from a `FixedSource` (made-up transactions; a node-less Core has none),
//! the time zone is a fixed UTC−5 (`FixedZone`), and a `ScriptedDialog`
//! answers the Save dialog (no test opens a real dialog).
//!
//! The Core runs node-less on regtest (the runtime slot is process-wide:
//! one Core at a time, stopped by `StopOnDrop` even on a red run). The VM
//! is unlocked the user's way: the lock screen's Password box and Unlock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Txid;
use rl_core::api::{CreateWallet, SecretString, TxStatus, TxSummary};
use rl_core::driver::LiveDriver;
use rl_gui::App;
use rl_gui::config::GuiConfig;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::date_pick::Ymd;
use rl_gui::vm::export::{
    CSV_FILTER, CSV_HEADER, ExportTx, FixedSource, FixedZone, START_AFTER_END,
};
use rl_gui::vm::file_dialog::{
    DialogAsk, DialogDone, FileDialog, FileFilter, IN_DATA_FOLDER, LOCKED_WHILE_SAVING, NO_DIALOG,
    ScriptedDialog,
};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition};

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, type_into};
use crate::support::{regtest_cfg, temp_dir};

/// The test wallet's password.
const PW: &str = "Kp4!zW9#mQ2x";
/// The card's button.
const OPEN: &str = "Export transactions…";
/// UTC−5, no daylight saving.
const EST: FixedZone = FixedZone {
    offset_secs: -5 * 3600,
    abbrev: "EST",
};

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

/// A wallet named "alpha", created and then locked (the app starts on the
/// lock screen).
fn locked_wallet(handle: &CoreHandle) {
    core_call(handle, |core, rt| {
        rt.block_on(core.create_wallet(CreateWallet {
            name: "alpha".to_owned(),
            password: SecretString::new(PW.to_owned()),
            passphrase: None,
        }))
    })
    .expect("create_wallet succeeds");
    core_call(handle, |core, rt| rt.block_on(core.lock()));
}

fn app_at(handle: Option<&CoreHandle>, screen: Screen) -> (Rc<App>, Rc<Mutex<AppVm>>) {
    // The testing platform is set once per test thread (a second set panics).
    PLATFORM.with(|done| {
        if !done.replace(true) {
            init_no_event_loop();
        }
    });
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    // Tall enough that the Tools column's second card is on screen.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1600.0,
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

/// Let a date picker come to rest: past its settle wait and the snap.
fn settle() {
    for _ in 0..8 {
        mock_elapsed_time(Duration::from_millis(100));
    }
}

/// Apply the VM's results until `pred` holds (30 s bound on a wait).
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

fn button(app: &App, label: &str) -> ElementHandle {
    get(app, label, AccessibleRole::Button)
}

fn press(app: &Rc<App>, label: &str) {
    click(app.as_ref(), &button(app, label));
}

fn enabled(app: &App, label: &str) -> bool {
    button(app, label).accessible_enabled() == Some(true)
}

fn says(app: &App, text: &str) -> bool {
    let t = text.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| e.accessible_label().is_some_and(|x| x.as_str() == t))
        .find_first()
        .is_some()
}

/// One mouse-wheel notch over the date picker's wheel `label` (negative
/// `dy` = scroll down).
fn scroll(app: &App, label: &str, dy: f32) {
    let w = get(app, label, AccessibleRole::Spinbox);
    let p = w.absolute_position();
    let s = w.size();
    let position = LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    app.window().dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.0,
        delta_y: dy,
    });
    settle();
}

/// A made-up transaction on `day` at 12:00 UTC (07:00 EST, the same day).
fn tx(n: u8, day: Ymd, net_sats: i64, status: TxStatus, label: Option<&str>) -> ExportTx {
    let mut b = [0u8; 32];
    b[0] = n;
    let height = (status != TxStatus::Unconfirmed).then_some(1000 + u32::from(n));
    let mut t = ExportTx::of(TxSummary {
        txid: Txid::from_stored(b),
        height,
        timestamp: day.unix_start() + 12 * 3600,
        status,
        net_sats,
        label: label.map(str::to_owned),
        instant_locked: false,
        consolidation: false,
    });
    if net_sats < 0 {
        t.fee_sats = Some(22_600);
    }
    t
}

/// Five transactions, January to May 2026 (given newest first).
fn five() -> FixedSource {
    FixedSource {
        txs: vec![
            tx(
                5,
                Ymd::new(2026, 5, 25),
                25_000_000,
                TxStatus::Unconfirmed,
                None,
            ),
            tx(
                4,
                Ymd::new(2026, 4, 20),
                -50_000_000,
                TxStatus::Confirmed,
                None,
            ),
            tx(
                3,
                Ymd::new(2026, 3, 15),
                100_000_000,
                TxStatus::Conflicted,
                None,
            ),
            tx(
                2,
                Ymd::new(2026, 2, 10),
                -250_000_000,
                TxStatus::Confirmed,
                Some("=SUM(1)"),
            ),
            tx(
                1,
                Ymd::new(2026, 1, 5),
                1_000_000_000,
                TxStatus::Confirmed,
                Some("Salary, Jan"),
            ),
        ],
        tip: Some(1010),
    }
}

/// A locked wallet, the app on the lock screen with the made-up rows, the
/// fixed zone and the scripted dialog installed; unlocked through the
/// Password box and Unlock; then the rail's Tools row.
fn unlocked_at_tools(h: &CoreHandle) -> (Rc<App>, Rc<Mutex<AppVm>>, ScriptedDialog) {
    locked_wallet(h);
    let (app, vm) = app_at(Some(h), Screen::Lock);
    let dialog = ScriptedDialog::new();
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_file_dialog(Box::new(dialog.clone()));
        v.set_export_source(Box::new(five()));
        v.set_export_zone(Arc::new(EST));
    }
    type_into(
        app.as_ref(),
        &get(&app, "Password", AccessibleRole::TextInput),
        PW,
    );
    press(&app, "Unlock");
    pump_until(&vm, "the unlock", AppVm::is_unlocked);
    click(app.as_ref(), &get(&app, "Tools", AccessibleRole::ListItem));
    tick(2);
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Tools);
    (app, vm, dialog)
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

/// "Export transactions…", then the count line's answer.
fn open_sheet(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    press(app, OPEN);
    pump_until(vm, "the sheet's count", |v| {
        v.export().is_open() && matches!(v.export().count(), rl_gui::vm::export::Count::Done(_))
    });
}

/// The toast's text once it shows ("" after the bound).
fn toast_text(app: &App, vm: &Rc<Mutex<AppVm>>) -> String {
    for _ in 0..50 {
        let _ = vm.lock().expect("vm lock").pump_results();
        tick(1);
        if app.get_toast_visible() {
            return app.get_toast_message().to_string();
        }
    }
    String::new()
}

/// A Save dialog that stays open until the test answers it (the scripted
/// one answers at once).
#[derive(Clone, Default)]
struct HeldDialog {
    done: Rc<RefCell<Option<DialogDone>>>,
}

impl HeldDialog {
    /// The user's answer, now.
    fn answer(&self, path: Option<PathBuf>) {
        let done = self.done.borrow_mut().take().expect("a dialog is open");
        done(path);
    }
}

impl FileDialog for HeldDialog {
    fn save_file(&self, _: &slint::Window, _: &str, _: FileFilter, done: DialogDone) {
        *self.done.borrow_mut() = Some(done);
    }

    fn open_file(&self, _: &slint::Window, _: FileFilter, done: DialogDone) {
        done(None);
    }
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .expect("ls")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn scratch(tag: &str) -> PathBuf {
    temp_dir("export", tag)
}

// ---- tests ----------------------------------------------------------------

/// Locked: the card's button is off and a line says why; the sheet cannot
/// open. Red: a card button without the `unlocked` condition.
#[test]
fn the_export_button_is_off_while_the_wallet_is_locked() {
    let (app, vm) = app_at(None, Screen::Tools);
    assert!(!vm.lock().expect("vm lock").is_unlocked());
    assert!(!enabled(&app, OPEN), "the button is off while locked");
    assert!(says(&app, "Unlock the wallet to export."));
    assert!(!vm.lock().expect("vm lock").export().is_open());
}

/// The sheet through real input: the count of the default range, a start
/// day set with the wheels (the count follows), an end day before it (the
/// reason line, Export off, no count), the end's ✕ (Today again).
/// Red: a VM that ignores Done (the range and count stay).
#[test]
fn the_sheet_sets_the_range_with_the_wheels_and_counts_it() {
    let dir = scratch("sheet");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_at_tools(&h);

    open_sheet(&app, &vm);
    assert!(
        says(&app, "5 transactions"),
        "the default range: all of them"
    );
    assert!(enabled(&app, "Export"));
    assert!(shown(&app, "Clear start date", AccessibleRole::Button).is_none());

    // From: the picker opens on the first transaction's day (Jan 5, 2026);
    // two notches down on the month wheel → Mar 5, 2026.
    press(&app, "From: First transaction");
    assert!(says(&app, "Start date"), "the picker view");
    scroll(&app, "Month", -60.0);
    scroll(&app, "Month", -60.0);
    press(&app, "Done");
    pump_until(&vm, "the new count", |v| {
        matches!(v.export().count(), rl_gui::vm::export::Count::Done(3))
    });
    assert_eq!(
        vm.lock().expect("vm lock").export().range_days().0,
        Some(Ymd::new(2026, 3, 5))
    );
    assert!(shown(&app, "From: Mar 5, 2026", AccessibleRole::Button).is_some());
    assert!(says(&app, "3 transactions"), "Mar 15, Apr 20, May 25");

    // To: years up to the picker's floor (2021) — before the start.
    press(&app, "To: Today");
    assert!(says(&app, "End date"));
    for _ in 0..8 {
        scroll(&app, "Year", 60.0);
    }
    press(&app, "Done");
    tick(2);
    let (from, to) = vm.lock().expect("vm lock").export().range_days();
    assert!(to.is_some_and(|t| t.year == 2021) && to < from, "{to:?}");
    assert!(says(&app, START_AFTER_END), "the reason line");
    assert!(!enabled(&app, "Export"), "Export is off");
    assert!(
        !says(&app, "3 transactions"),
        "no count for an invalid range"
    );

    // The end's ✕: back to Today, a valid range again.
    press(&app, "Clear end date");
    pump_until(&vm, "the count again", |v| {
        matches!(v.export().count(), rl_gui::vm::export::Count::Done(3))
    });
    assert!(shown(&app, "To: Today", AccessibleRole::Button).is_some());
    assert!(!says(&app, START_AFTER_END));
    assert!(enabled(&app, "Export"));
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Export writes the chosen file: the dialog opened on the suggested name
/// with the `.csv` filter; the file is the header and the five rows oldest
/// first, CRLF, the formula guard on the label; the toast names the file
/// and the count only. Cancel in the dialog writes nothing and says
/// nothing. Red: rows in the source's order (newest first).
#[test]
fn export_writes_the_chosen_file_and_cancel_writes_nothing() {
    let dir = scratch("write");
    let out = scratch("write-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_at_tools(&h);

    // Cancel first: no file, no toast, the sheet stays.
    open_sheet(&app, &vm);
    dialog.answer(None);
    press(&app, "Export");
    pump_until(&vm, "the cancel", |v| !v.export().busy());
    assert!(vm.lock().expect("vm lock").export().is_open());
    assert_eq!(toast_text(&app, &vm), "", "Cancel says nothing");
    assert!(files_in(&out).is_empty(), "Cancel writes nothing");

    let chosen = out.join("my-export.csv");
    dialog.answer(Some(chosen.clone()));
    press(&app, "Export");
    pump_until(&vm, "the write", |v| !v.export().busy());
    let asked = dialog.asked();
    let [
        _,
        DialogAsk::Save {
            suggested_name,
            filter,
        },
    ] = asked.as_slice()
    else {
        panic!("two Save dialogs: {asked:?}");
    };
    assert!(
        suggested_name.starts_with("raptor-lite-transactions-2026-01-05-to-")
            && suggested_name.ends_with(".csv"),
        "{suggested_name}"
    );
    assert_eq!(*filter, CSV_FILTER);
    assert_eq!(
        files_in(&out),
        vec!["my-export.csv".to_owned()],
        "no temporary file"
    );
    let text = std::fs::read_to_string(&chosen).expect("the file");
    assert!(text.ends_with("\r\n") && !text.contains("\r\n\r\n"));
    let lines: Vec<&str> = text.trim_end_matches("\r\n").split("\r\n").collect();
    assert_eq!(lines.len(), 6, "a header and five rows");
    assert_eq!(lines[0], CSV_HEADER.join(","));
    let days: Vec<&str> = lines[1..].iter().map(|l| &l[..23]).collect();
    assert_eq!(
        days,
        [
            "2026-01-05 07:00:00 EST",
            "2026-02-10 07:00:00 EST",
            "2026-03-15 07:00:00 EST",
            "2026-04-20 07:00:00 EST",
            "2026-05-25 07:00:00 EST"
        ],
        "oldest first, in the zone"
    );
    assert!(lines[1].contains(",2026-01-05T12:00:00Z,"));
    assert!(lines[1].contains(",Received,10.00000000,,Confirmed,"));
    assert!(lines[1].contains(",\"Salary, Jan\","));
    assert!(lines[2].contains(",Sent,-2.50000000,0.00022600,"));
    assert!(lines[2].contains(",'=SUM(1),"), "the formula guard");
    assert!(lines[3].contains(",Conflicted,"));
    assert!(lines[5].contains(",Unconfirmed,0,,"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&chosen)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "owner-only");
    }
    let toast = toast_text(&app, &vm);
    assert_eq!(toast, "Exported 5 transactions to my-export.csv");
    assert!(
        !toast.contains(&*out.to_string_lossy()),
        "no folder in the toast"
    );
    assert!(
        !vm.lock().expect("vm lock").export().is_open(),
        "the sheet closed"
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// The wallet locks while the Save dialog is open: its answer, landing
/// after the lock, writes nothing. Red: a VM that writes whatever the
/// dialog answers. P6-X13 item 2: the next unlock says "The wallet locked
/// while the Save dialog was open. Nothing was saved." once (a later lock
/// and unlock says nothing). Red: V46's silent drop.
#[test]
fn a_dialog_answer_after_the_lock_writes_nothing() {
    let dir = scratch("lock");
    let out = scratch("lock-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _scripted) = unlocked_at_tools(&h);
    let held = HeldDialog::default();
    vm.lock()
        .expect("vm lock")
        .set_file_dialog(Box::new(held.clone()));
    open_sheet(&app, &vm);

    press(&app, "Export");
    assert!(
        vm.lock().expect("vm lock").export().busy(),
        "the dialog is open"
    );
    press(&app, "Lock wallet");
    pump_until(&vm, "the lock", |v| {
        v.route() == Screen::Lock && !v.is_unlocked()
    });
    // The user picks a file in the still-open dialog: the answer lands now.
    held.answer(Some(out.join("late.csv")));
    pump_until(&vm, "the answer", |v| !v.export().busy());
    assert!(!vm.lock().expect("vm lock").export().is_open());
    assert!(files_in(&out).is_empty(), "nothing written after the lock");
    assert!(!toast_text(&app, &vm).starts_with("Exported"));

    unlock(&app, &vm);
    assert!(
        toast_shows(&app, LOCKED_WHILE_SAVING),
        "the note after the unlock: {:?}",
        app.get_toast_message()
    );
    vm.lock().expect("vm lock").on_toast_dismissed();
    press(&app, "Lock wallet");
    pump_until(&vm, "the second lock", |v| {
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

/// P6-X13 item 1: an export into the app's data folder is refused before
/// anything is written (the toast says why, the sheet stays for another
/// try); item 3: when no dialog can open, Export says so instead of
/// nothing; a normal folder still works. Red: the guard off (the CSV lands
/// in the data folder) and V46's silent cancel.
#[test]
fn export_refuses_the_data_folder_and_says_when_no_dialog_opens() {
    let dir = scratch("guard");
    let out = scratch("guard-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_at_tools(&h);
    vm.lock()
        .expect("vm lock")
        .apply_gui_config(GuiConfig::defaults(dir.clone()));
    open_sheet(&app, &vm);

    let wallets = dir.join("regtest").join("wallets");
    let inside = wallets.join("in-data.csv");
    dialog.answer(Some(inside.clone()));
    press(&app, "Export");
    pump_until(&vm, "the refusal", |v| !v.export().busy());
    assert_eq!(toast_text(&app, &vm), IN_DATA_FOLDER);
    assert!(!inside.exists(), "nothing written in the data folder");
    assert!(
        files_in(&wallets)
            .iter()
            .all(|n| !n.starts_with(".rl-export-")),
        "no temporary file"
    );
    assert!(
        vm.lock().expect("vm lock").export().is_open(),
        "the sheet stays for another try"
    );

    vm.lock().expect("vm lock").on_toast_dismissed();
    dialog.set_available(false);
    press(&app, "Export");
    pump_until(&vm, "the answer", |v| !v.export().busy());
    assert_eq!(toast_text(&app, &vm), NO_DIALOG);
    assert!(vm.lock().expect("vm lock").export().is_open());

    vm.lock().expect("vm lock").on_toast_dismissed();
    dialog.set_available(true);
    let fine = out.join("fine.csv");
    dialog.answer(Some(fine.clone()));
    press(&app, "Export");
    pump_until(&vm, "the write", |v| !v.export().busy());
    assert!(fine.is_file(), "a normal folder still works");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}
