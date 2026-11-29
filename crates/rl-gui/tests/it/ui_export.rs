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
    COUNTING, CSV_FILTER, CSV_HEADER, ExportDone, ExportSource, ExportTx, FixedSource, FixedZone,
    START_AFTER_END, TsRange,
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
        reward: None,
        issue: None,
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
    at_tools(h)
}

/// [`unlocked_at_tools`] for a wallet that is already there (and locked).
fn at_tools(h: &CoreHandle) -> (Rc<App>, Rc<Mutex<AppVm>>, ScriptedDialog) {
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
/// one answers at once). It keeps the names it suggested.
#[derive(Clone, Default)]
struct HeldDialog {
    done: Rc<RefCell<Option<DialogDone>>>,
    names: Rc<RefCell<Vec<String>>>,
}

impl HeldDialog {
    /// The user's answer, now.
    fn answer(&self, path: Option<PathBuf>) {
        let done = self.done.borrow_mut().take().expect("a dialog is open");
        done(path);
    }
}

impl FileDialog for HeldDialog {
    fn save_file(&self, _: &slint::Window, name: &str, _: FileFilter, done: DialogDone) {
        self.names.borrow_mut().push(name.to_owned());
        *self.done.borrow_mut() = Some(done);
    }

    fn open_file(&self, _: &slint::Window, _: &[FileFilter], done: DialogDone) {
        done(None);
    }
}

/// A read the source holds until the test lets it go.
type Held = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// P6-X23: a source that holds one kind of read — the file's (`full`) or
/// the count line's — until the test lets it go; the other kind answers at
/// once from `rows`.
#[derive(Clone)]
struct HeldSource {
    rows: FixedSource,
    hold_full: bool,
    held: Held,
}

impl HeldSource {
    fn new(rows: FixedSource, hold_full: bool) -> Self {
        Self {
            rows,
            hold_full,
            held: Arc::default(),
        }
    }

    fn holding(&self) -> bool {
        self.held.lock().expect("held").is_some()
    }

    /// The held read answers now.
    fn release(&self) {
        let go = self.held.lock().expect("held").take().expect("a held read");
        go();
    }
}

impl ExportSource for HeldSource {
    fn fetch(
        &self,
        h: Option<&CoreHandle>,
        range: TsRange,
        network: rl_core::Chain,
        full: bool,
        done: ExportDone,
    ) {
        if full != self.hold_full {
            self.rows.fetch(h, range, network, full, done);
            return;
        }
        let rows = self.rows.clone();
        *self.held.lock().expect("held") = Some(Box::new(move || {
            rows.fetch(None, range, network, full, done);
        }));
    }
}

/// The rail's Home row, then its Tools row (the sheet closes on the way).
fn away_and_back(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    click(app.as_ref(), &get(app, "Home", AccessibleRole::ListItem));
    tick(2);
    assert!(!vm.lock().expect("vm lock").export().is_open());
    click(app.as_ref(), &get(app, "Tools", AccessibleRole::ListItem));
    tick(2);
    assert_eq!(vm.lock().expect("vm lock").route(), Screen::Tools);
}

/// Today's day in the tests' fixed EST (UTC-5).
fn today_est() -> Ymd {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    Ymd::from_unix_secs(i64::try_from(now).expect("fits") - 5 * 3600)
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

/// P6-X23 (delta a5 Fable F6 / GPT F1): the sheet closed (leaving Tools)
/// and opened again while its file is still being written. The new sheet
/// keeps Export off until the write lands, stays open after it, and the
/// toast names the file. Red (base): the reopen cleared the write's state —
/// Export on during the write, the landing closed the new sheet, and the
/// toast said "to " with no name.
#[test]
fn a_sheet_reopened_during_a_write_waits_for_it_and_stays_open() {
    let dir = scratch("reopen-write");
    let out = scratch("reopen-write-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_at_tools(&h);
    let source = HeldSource::new(five(), true);
    vm.lock()
        .expect("vm lock")
        .set_export_source(Box::new(source.clone()));
    open_sheet(&app, &vm);
    dialog.answer(Some(out.join("first.csv")));
    press(&app, "Export");
    pump_until(&vm, "the held read", |_| source.holding());

    away_and_back(&app, &vm);
    open_sheet(&app, &vm);
    assert!(!enabled(&app, "Export"), "one save at a time");
    assert!(
        enabled(&app, "Cancel"),
        "the new sheet's own controls are on"
    );

    source.release();
    pump_until(&vm, "the write", |v| !v.export().busy());
    assert_eq!(
        toast_text(&app, &vm),
        "Exported 5 transactions to first.csv"
    );
    assert!(
        vm.lock().expect("vm lock").export().is_open(),
        "the new sheet stays open"
    );
    assert!(enabled(&app, "Export"), "Export is back");
    assert_eq!(files_in(&out), vec!["first.csv".to_owned()]);
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X23-R (delta a5 Gemini NW F1): the wallet locks while the file is
/// being written. The write finishes, but its toast (the row count and the
/// file's name) does not show over the lock screen; it shows after the
/// unlock. Red: "Exported 5 transactions to locked.csv" over the lock
/// screen as the write landed.
#[test]
fn a_write_that_lands_behind_the_lock_screen_toasts_after_the_unlock() {
    let dir = scratch("lock-write");
    let out = scratch("lock-write-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_at_tools(&h);
    let source = HeldSource::new(five(), true);
    vm.lock()
        .expect("vm lock")
        .set_export_source(Box::new(source.clone()));
    open_sheet(&app, &vm);
    dialog.answer(Some(out.join("locked.csv")));
    press(&app, "Export");
    pump_until(&vm, "the held read", |_| source.holding());

    press(&app, "Lock wallet");
    pump_until(&vm, "the lock", |v| {
        v.route() == Screen::Lock && !v.is_unlocked()
    });
    source.release();
    pump_until(&vm, "the write", |v| !v.export().busy());
    assert_eq!(
        files_in(&out),
        vec!["locked.csv".to_owned()],
        "the write finishes"
    );
    let locked = toast_text(&app, &vm);
    assert!(
        !locked.starts_with("Exported"),
        "nothing about the file over the lock screen: {locked:?}"
    );

    unlock(&app, &vm);
    assert_eq!(
        toast_text(&app, &vm),
        "Exported 5 transactions to locked.csv",
        "the toast after the unlock"
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X23 (delta a5 GPT F1): the sheet closed (leaving Tools) and opened
/// again while its Save dialog is still open: the dialog's late answer
/// writes nothing (leaving dropped it) and the new sheet waits for it.
/// Red (base): the reopen cleared the drop and the open dialog — Export on
/// beside the open dialog, and the late answer wrote the file.
#[test]
fn a_save_dialog_from_before_a_reopen_writes_nothing() {
    let dir = scratch("reopen-dialog");
    let out = scratch("reopen-dialog-out");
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

    away_and_back(&app, &vm);
    open_sheet(&app, &vm);
    assert!(!enabled(&app, "Export"), "the first dialog is still open");

    held.answer(Some(out.join("late.csv")));
    pump_until(&vm, "the answer", |v| !v.export().busy());
    assert!(
        files_in(&out).is_empty(),
        "the dropped answer writes nothing"
    );
    assert!(!toast_text(&app, &vm).starts_with("Exported"));
    assert!(vm.lock().expect("vm lock").export().is_open());
    assert!(enabled(&app, "Export"), "the new sheet can save now");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X23 (delta a5 GPT F7): "Today" ends at today's last second in the
/// sheet's zone — a row dated tomorrow (EST) is neither counted nor
/// written, and the name ends on today's EST date — and Export waits for
/// the count line (the name's default From is the first row it finds).
/// Red (base): Export on while counting; an open end ("6 transactions",
/// six rows in a file named as ending today).
#[test]
fn today_ends_the_range_and_export_waits_for_the_count() {
    let dir = scratch("today");
    let out = scratch("today-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_at_tools(&h);
    let today = today_est();
    let tomorrow = Ymd::from_unix_secs(today.unix_start() + 86_400);
    let mut rows = five();
    rows.txs
        .insert(0, tx(6, tomorrow, 5_000_000, TxStatus::Unconfirmed, None));
    let counts = HeldSource::new(rows, false);
    vm.lock()
        .expect("vm lock")
        .set_export_source(Box::new(counts.clone()));
    press(&app, OPEN);
    tick(2);
    assert!(says(&app, COUNTING));
    assert!(!enabled(&app, "Export"), "Export waits for the count");
    counts.release();
    pump_until(&vm, "the count", |v| {
        matches!(v.export().count(), rl_gui::vm::export::Count::Done(_))
    });
    assert!(
        says(&app, "5 transactions"),
        "tomorrow's row is not in Today"
    );
    assert!(enabled(&app, "Export"));

    let file = out.join("today.csv");
    dialog.answer(Some(file.clone()));
    press(&app, "Export");
    pump_until(&vm, "the write", |v| !v.export().busy());
    assert_eq!(dates_in(&file).len(), 5, "five rows, none from tomorrow");
    let names: Vec<String> = dialog
        .asked()
        .iter()
        .filter_map(|a| match a {
            DialogAsk::Save { suggested_name, .. } => Some(suggested_name.clone()),
            DialogAsk::Open { .. } => None,
        })
        .collect();
    assert_eq!(
        names,
        [format!(
            "raptor-lite-transactions-2026-01-05-to-{}.csv",
            iso(today)
        )]
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X23 (delta a5 GPT F7): the zone and range are captured at Export,
/// once per save: a zone change while the Save dialog is open (the sheet
/// counts again behind it) leaves the file in the zone its name was made
/// in. Red (base): the zone read again at the answer — JST rows.
#[test]
fn a_save_keeps_the_zone_it_was_named_in() {
    let dir = scratch("save-zone");
    let out = scratch("save-zone-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _scripted) = unlocked_at_tools(&h);
    let held = HeldDialog::default();
    vm.lock()
        .expect("vm lock")
        .set_file_dialog(Box::new(held.clone()));
    open_sheet(&app, &vm);
    press(&app, "Export");
    vm.lock()
        .expect("vm lock")
        .set_export_zone(Arc::new(FixedZone {
            offset_secs: 9 * 3600,
            abbrev: "JST",
        }));
    beat(2);
    let file = out.join("est.csv");
    held.answer(Some(file.clone()));
    pump_until(&vm, "the write", |v| !v.export().busy());
    let dates = dates_in(&file);
    assert!(dates.iter().all(|(l, _)| l.ends_with(" EST")), "{dates:?}");
    assert_eq!(dates.len(), 5);
    assert_eq!(held.names.borrow().len(), 1);
    assert!(
        held.names.borrow()[0].ends_with(&format!("-to-{}.csv", iso(today_est()))),
        "{:?}",
        held.names.borrow()
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// P6-X54 (a5 GPT1 F5, T7): the default From ("First transaction") is
/// captured at Export as the first transaction's day, the day the name
/// prints: an older transaction found while the Save dialog is open (the
/// source gains a Dec 2025 row) is not in this file, whose name starts on
/// Jan 5; it goes into the next export. Red before: the From stayed open,
/// and the file held six rows from Dec 20 under a name starting Jan 5.
#[test]
fn a_first_transaction_export_holds_the_days_its_name_says() {
    let dir = scratch("first-day");
    let out = scratch("first-day-out");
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
        held.names.borrow()[0].starts_with("raptor-lite-transactions-2026-01-05-to-"),
        "{:?}",
        held.names.borrow()
    );
    // An older transaction turns up while the dialog is open.
    let mut six = five();
    six.txs.push(tx(
        6,
        Ymd::new(2025, 12, 20),
        300_000_000,
        TxStatus::Confirmed,
        None,
    ));
    vm.lock().expect("vm lock").set_export_source(Box::new(six));
    beat(2);
    let file = out.join("first.csv");
    held.answer(Some(file.clone()));
    pump_until(&vm, "the write", |v| !v.export().busy());
    let dates = dates_in(&file);
    assert_eq!(dates.len(), 5, "the five rows the name covers: {dates:?}");
    assert!(
        dates.iter().all(|(l, _)| l.as_str() >= "2026-01-05"),
        "{dates:?}"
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

/// P6-X51 (X43-R C1): the wallets folder is a link to another disk. An
/// export whose Save names the live wallet file by its real path (a name
/// with an extension: the dialog asked about Replace) or a new name there
/// is refused before anything is written: the toast says why, the wallet
/// file keeps its inode (the CSV is never renamed over it) and no
/// temporary file stays. A folder beside it still works. Red: the shared
/// rule root-only (`rl_core::in_data_folder`): the CSV replaces
/// `alpha.sqlite`.
#[cfg(unix)]
#[test]
fn export_refuses_a_linked_wallets_folder_and_keeps_the_wallet_file() {
    use std::os::unix::fs::MetadataExt;
    let dir = scratch("linked");
    let disk = scratch("linked-disk");
    let real = disk.join("wallets");
    std::fs::create_dir_all(&real).expect("real wallets");
    std::fs::create_dir_all(dir.join("regtest")).expect("chain dir");
    std::os::unix::fs::symlink(&real, dir.join("regtest").join("wallets")).expect("link");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_at_tools(&h);
    {
        let mut v = vm.lock().expect("vm lock");
        v.apply_gui_config(GuiConfig::defaults(dir.clone()));
        v.set_gui_settings(rl_core::Chain::Regtest, false);
    }
    open_sheet(&app, &vm);

    let db = real.join("alpha.sqlite");
    let ino = |p: &Path| std::fs::metadata(p).expect("meta").ino();
    let before = ino(&db);
    for t in [db.clone(), real.join("in-wallets.csv")] {
        dialog.answer(Some(t.clone()));
        press(&app, "Export");
        pump_until(&vm, "the refusal", |v| !v.export().busy());
        assert_eq!(toast_text(&app, &vm), IN_DATA_FOLDER, "{}", t.display());
        assert!(
            vm.lock().expect("vm lock").export().is_open(),
            "the sheet stays"
        );
        vm.lock().expect("vm lock").on_toast_dismissed();
    }
    assert_eq!(ino(&db), before, "the wallet file was never replaced");
    assert!(!real.join("in-wallets.csv").exists(), "never created");
    assert!(
        files_in(&real)
            .iter()
            .all(|n| !n.starts_with(".rl-export-")),
        "no temporary file"
    );
    let fine = disk.join("beside.csv");
    dialog.answer(Some(fine.clone()));
    press(&app, "Export");
    pump_until(&vm, "the write", |v| !v.export().busy());
    assert!(fine.is_file(), "a folder beside it still works");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&disk);
}

/// P6-X51b (P6-X51-R "Tests"): the wallet file itself is a link to
/// another folder. A CSV Save that names its real path (Replace) or a
/// sidecar there is refused before anything is written: the toast says
/// why, the real file keeps its inode and no temporary file stays. A new
/// name beside it that starts with the file's (`alpha.sqlite-2025.csv`)
/// still saves. Red: the shared rule root-only (`rl_core::in_data_folder`
/// comparing the data folder alone): the CSV is renamed over the real
/// wallet file.
#[cfg(unix)]
#[test]
fn export_refuses_a_linked_wallet_file_and_keeps_it() {
    use std::os::unix::fs::MetadataExt;
    let dir = scratch("lf");
    let disk = scratch("lf-disk");
    let h = core_on(&dir);
    let guard = StopOnDrop::new(&h);
    locked_wallet(&h);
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
    let (app, vm, dialog) = at_tools(&h);
    {
        let mut v = vm.lock().expect("vm lock");
        v.apply_gui_config(GuiConfig::defaults(dir.clone()));
        v.set_gui_settings(rl_core::Chain::Regtest, false);
    }
    open_sheet(&app, &vm);

    let ino = |p: &Path| std::fs::metadata(p).expect("meta").ino();
    let before = ino(&real);
    for t in [real.clone(), disk.join("alpha.sqlite-wal")] {
        dialog.answer(Some(t.clone()));
        press(&app, "Export");
        pump_until(&vm, "the refusal", |v| !v.export().busy());
        assert_eq!(toast_text(&app, &vm), IN_DATA_FOLDER, "{}", t.display());
        assert!(
            vm.lock().expect("vm lock").export().is_open(),
            "the sheet stays"
        );
        vm.lock().expect("vm lock").on_toast_dismissed();
    }
    assert_eq!(ino(&real), before, "the wallet file was never replaced");
    assert!(
        files_in(&disk)
            .iter()
            .all(|n| !n.starts_with(".rl-export-")),
        "no temporary file"
    );
    let fine = disk.join("alpha.sqlite-2025.csv");
    dialog.answer(Some(fine.clone()));
    press(&app, "Export");
    pump_until(&vm, "the write", |v| !v.export().busy());
    assert!(fine.is_file(), "a new name beside it still works");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&disk);
}

// ---- P6-V46b: the zone in force ---------------------------------------------
//
// These tests pin no zone: the export follows the time settings
// (`format::time_settings`, P6-V44). The detected zone is injected with
// `format::set_detected_zone` (never the machine's), in zones without summer
// time (Phoenix, Tokyo, Kolkata) or a whole day apart (Pago Pago, Kiritimati),
// so every expected text holds in any season. The settings are process-wide:
// the gate runs this binary serially and `ResetTime` puts the defaults back.

/// Puts the process-wide time settings back to the defaults when a test
/// ends (pass or fail).
struct ResetTime;

impl Drop for ResetTime {
    fn drop(&mut self) {
        rl_gui::vm::format::reset_time_settings();
    }
}

/// The zone line in Phoenix (UTC−7, no summer time).
const PHOENIX_LINE: &str = "Time zone: America/Phoenix (MST, UTC-7)";
/// The zone line in Tokyo (UTC+9).
const TOKYO_LINE: &str = "Time zone: Asia/Tokyo (JST, UTC+9)";
/// The zone line in Kolkata (UTC+5:30).
const KOLKATA_LINE: &str = "Time zone: Asia/Kolkata (IST, UTC+5:30)";
/// The info button's name and its tooltip (= accessible description).
const ZONE_INFO: &str = "About the time zone";
const ZONE_TIP: &str = "How to change the time zone";
use rl_gui::vm::export::ZONE_NOTE;

fn zone(id: &str) -> rl_gui::vm::format::TimeZone {
    rl_gui::vm::format::zone_by_id(id).unwrap_or_else(|| panic!("tzdb has {id}"))
}

/// Today's calendar day in the zone `id` (an independent reading: V44's
/// offset at this instant).
fn today_in(id: &str) -> Ymd {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let now = i64::try_from(now).expect("fits");
    let off = rl_gui::vm::format::offset_at(now, &zone(id)).expect("in range");
    Ymd::from_unix_secs(now + i64::from(off))
}

fn iso(d: Ymd) -> String {
    format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)
}

/// `KitToday`'s day (a read of the global the date picker's bound uses).
fn kit_today(app: &App) -> Ymd {
    let k = app.global::<rl_gui::KitToday>();
    Ymd::new(k.get_year(), k.get_month(), k.get_day())
}

/// The day the picker view opened on (a read of its wheels' global).
fn picker_day(app: &App) -> Ymd {
    let g = app.global::<rl_gui::ToolsExport>();
    Ymd::new(g.get_pick_year(), g.get_pick_month(), g.get_pick_day())
}

/// One key press and release through the window.
fn key(app: &App, k: slint::platform::Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
    app.window()
        .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
    tick(2);
}

/// A received transaction at `unix`.
fn tx_at(n: u8, unix: i64) -> ExportTx {
    let mut b = [0u8; 32];
    b[0] = n;
    ExportTx::of(TxSummary {
        txid: Txid::from_stored(b),
        height: Some(1000 + u32::from(n)),
        timestamp: unix,
        status: TxStatus::Confirmed,
        net_sats: 100_000_000,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward: None,
        issue: None,
    })
}

/// Four transactions around Jan 6, 2026 whose UTC day and Phoenix day
/// (UTC−7) differ (given newest first):
/// 1 at Jan 6 02:00 UTC = Jan 5 19:00 MST; 2 at Jan 6 12:00 UTC = Jan 6
/// 05:00 MST; 3 at Jan 7 03:00 UTC = Jan 6 20:00 MST; 4 at Jan 7 06:30 UTC
/// = Jan 6 23:30 MST. Phoenix's Jan 6 holds 2, 3 and 4; UTC's holds 1 and
/// 2; from Tokyo's Jan 6 on (UTC+9: Jan 5 15:00 UTC) the range holds all
/// four.
fn around_midnight() -> FixedSource {
    let jan6 = Ymd::new(2026, 1, 6).unix_start();
    let jan7 = Ymd::new(2026, 1, 7).unix_start();
    FixedSource {
        txs: vec![
            tx_at(4, jan7 + 6 * 3600 + 1800),
            tx_at(3, jan7 + 3 * 3600),
            tx_at(2, jan6 + 12 * 3600),
            tx_at(1, jan6 + 2 * 3600),
        ],
        tip: Some(1010),
    }
}

/// [`unlocked_at_tools`] with the zone NOT pinned: the detected zone is
/// `detected` (injected after `AppVm::new`, which resets the settings, and
/// before `gui.toml` seeds them — the `ui_time_settings` order), `gui_dir`
/// holds gui.toml (so Settings → Time can save), and `source` gives the rows.
fn unlocked_following(
    h: &CoreHandle,
    gui_dir: &Path,
    detected: &str,
    source: FixedSource,
) -> (Rc<App>, Rc<Mutex<AppVm>>, ScriptedDialog) {
    locked_wallet(h);
    let (app, vm) = app_at(Some(h), Screen::Lock);
    let dialog = ScriptedDialog::new();
    {
        let mut v = vm.lock().expect("vm lock");
        v.set_file_dialog(Box::new(dialog.clone()));
        v.set_export_source(Box::new(source));
        rl_gui::vm::format::set_detected_zone(Some(zone(detected)));
        v.apply_gui_config(rl_gui::config::GuiConfig::defaults(gui_dir.to_path_buf()));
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

/// The 200 ms tick, run a few times (the auto-lock timer's beat).
fn beat(n: usize) {
    for _ in 0..n {
        mock_elapsed_time(Duration::from_millis(250));
    }
}

/// The file's rows' first two cells (`date_local`, `date_utc`).
fn dates_in(path: &Path) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(path).expect("the file");
    text.trim_end_matches("\r\n")
        .split("\r\n")
        .skip(1)
        .map(|l| {
            let mut c = l.split(',');
            (
                c.next().expect("date_local").to_owned(),
                c.next().expect("date_utc").to_owned(),
            )
        })
        .collect()
}

/// (a) P6-V46b: the export follows the effective zone (here the detected
/// Phoenix, UTC−7) where its day and the UTC day differ: the default From
/// is the first row's LOCAL day in the file name (Jan 5; Jan 6 in UTC), the
/// rows' `date_local` is Phoenix time — 24-hour although the app shows
/// 12-hour times — and a picked Jan 6 bounds the range by Phoenix's
/// midnights (rows 2–4, not row 1), named by the local days. Red: the
/// P6-V46 UTC placeholder (`effective_zone` = UTC) — "2026-01-06-to-", UTC
/// cells, four rows on Jan 6.
#[test]
fn the_range_rows_and_file_name_follow_the_zone_where_utc_and_local_days_differ() {
    let _reset = ResetTime;
    let dir = scratch("zone-days");
    let gui = scratch("zone-days-gui");
    let out = scratch("zone-days-out");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, dialog) = unlocked_following(&h, &gui, "America/Phoenix", around_midnight());
    assert!(
        !rl_gui::vm::format::time_settings().hour24,
        "the app shows 12-hour times"
    );

    open_sheet(&app, &vm);
    assert!(says(&app, PHOENIX_LINE), "the zone line");
    assert!(says(&app, "4 transactions"));

    // All time: the file name starts on the first row's local day.
    let today = today_in("America/Phoenix");
    let all = out.join("all.csv");
    dialog.answer(Some(all.clone()));
    press(&app, "Export");
    pump_until(&vm, "the first write", |v| !v.export().busy());
    assert!(all.exists(), "the file is written");
    assert_eq!(
        dates_in(&all),
        [
            ("2026-01-05 19:00:00 MST", "2026-01-06T02:00:00Z"),
            ("2026-01-06 05:00:00 MST", "2026-01-06T12:00:00Z"),
            ("2026-01-06 20:00:00 MST", "2026-01-07T03:00:00Z"),
            ("2026-01-06 23:30:00 MST", "2026-01-07T06:30:00Z"),
        ]
        .map(|(a, b)| (a.to_owned(), b.to_owned())),
        "date_local in Phoenix, 24-hour; date_utc in UTC"
    );
    // P6-X54 (T8a): the first file's toast floats over the sheet's footer, and
    // a click on it now closes it (the click goes no further); close it the
    // way a user would before the next Export.
    let msg = toast_text(&app, &vm);
    assert!(
        msg.starts_with("Exported 4"),
        "the first file's toast: {msg:?}"
    );
    let chip = ElementHandle::find_by_accessible_label(app.as_ref(), &msg)
        .next()
        .expect("the toast chip");
    click(app.as_ref(), &chip);
    tick(1);
    assert!(!app.get_toast_visible(), "the click closed the toast");

    // From Jan 6 (Phoenix): the picker opens on the first row's local day,
    // one notch on the day wheel.
    open_sheet(&app, &vm);
    press(&app, "From: First transaction");
    assert_eq!(
        picker_day(&app),
        Ymd::new(2026, 1, 5),
        "the local first day"
    );
    scroll(&app, "Day", -60.0);
    press(&app, "Done");
    pump_until(&vm, "the Jan 6 count", |v| {
        matches!(v.export().count(), rl_gui::vm::export::Count::Done(3))
    });
    assert_eq!(
        vm.lock().expect("vm lock").export().range_days().0,
        Some(Ymd::new(2026, 1, 6))
    );
    let from6 = out.join("from6.csv");
    dialog.answer(Some(from6.clone()));
    press(&app, "Export");
    pump_until(&vm, "the second write", |v| !v.export().busy());
    assert_eq!(
        dates_in(&from6)
            .into_iter()
            .map(|(local, _)| local)
            .collect::<Vec<_>>(),
        [
            "2026-01-06 05:00:00 MST",
            "2026-01-06 20:00:00 MST",
            "2026-01-06 23:30:00 MST"
        ],
        "Phoenix's Jan 6: rows 2-4 (row 1 is Jan 6 in UTC, Jan 5 here)"
    );

    let names: Vec<String> = dialog
        .asked()
        .iter()
        .filter_map(|a| match a {
            DialogAsk::Save { suggested_name, .. } => Some(suggested_name.clone()),
            DialogAsk::Open { .. } => None,
        })
        .collect();
    assert_eq!(
        names,
        [
            format!("raptor-lite-transactions-2026-01-05-to-{}.csv", iso(today)),
            format!("raptor-lite-transactions-2026-01-06-to-{}.csv", iso(today)),
        ],
        "the file names use the local days"
    );
    h.stop();
    for d in [&dir, &gui, &out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// (b) P6-V46b: the zone line follows the zone in force. While the sheet is
/// open: the machine's zone moves (Phoenix → Tokyo) and the next tick shows
/// Tokyo, and the picked day is counted again in it (from Tokyo's Jan 6
/// on: all four rows). Then by real input: Settings → Time, "Manually adjust
/// time zone" on, Kolkata picked in the drop-down; back on Tools the sheet
/// says Kolkata. Red: the P6-V46 UTC placeholder (no Phoenix line, no
/// recount).
#[test]
fn the_zone_line_follows_the_zone_and_the_time_settings() {
    let _reset = ResetTime;
    let dir = scratch("zone-line");
    let gui = scratch("zone-line-gui");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_following(&h, &gui, "America/Phoenix", around_midnight());

    open_sheet(&app, &vm);
    assert!(says(&app, PHOENIX_LINE), "the zone line");
    press(&app, "From: First transaction");
    scroll(&app, "Day", -60.0);
    press(&app, "Done");
    pump_until(&vm, "the Phoenix Jan 6 count", |v| {
        matches!(v.export().count(), rl_gui::vm::export::Count::Done(3))
    });

    // The machine's zone moves while the sheet is open.
    rl_gui::vm::format::set_detected_zone(Some(zone("Asia/Tokyo")));
    beat(2);
    assert!(says(&app, TOKYO_LINE), "the line follows at the next tick");
    assert!(!says(&app, PHOENIX_LINE));
    pump_until(&vm, "the Tokyo Jan 6 count", |v| {
        matches!(v.export().count(), rl_gui::vm::export::Count::Done(4))
    });
    assert!(says(&app, "4 transactions"), "counted again in Tokyo");

    // Settings → Time by real input: the switch on, Kolkata picked.
    press(&app, "Cancel");
    click(
        app.as_ref(),
        &get(&app, "Settings", AccessibleRole::ListItem),
    );
    tick(2);
    click(
        app.as_ref(),
        &get(&app, "Manually adjust time zone", AccessibleRole::Switch),
    );
    tick(2);
    click(
        app.as_ref(),
        &get(&app, "Time zone", AccessibleRole::Combobox),
    );
    tick(2);
    get(&app, "Search Time zone", AccessibleRole::TextInput).set_accessible_value("kolkata");
    tick(2);
    click(
        app.as_ref(),
        &get(
            &app,
            "Asia/Kolkata (IST, UTC+5:30)",
            AccessibleRole::RadioButton,
        ),
    );
    tick(2);
    click(app.as_ref(), &get(&app, "Tools", AccessibleRole::ListItem));
    tick(2);
    open_sheet(&app, &vm);
    assert!(says(&app, KOLKATA_LINE), "the manual zone");
    assert!(!says(&app, TOKYO_LINE));
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&gui);
}

/// (c) P6-V46b: the zone line's info button — a tooltip that is also its
/// accessible description — opens and closes the note by real input (its
/// press; Escape closes the note before the sheet), and the note closing
/// gives the focus back to the button: after Tab moved it away, Escape
/// closes the note and Space presses the button again. Red: no info
/// button (P6-V46); a screen without the focus return (Space after Tab +
/// Escape lands elsewhere).
#[test]
fn the_zone_note_opens_and_closes_by_real_input_and_the_focus_returns() {
    let dir = scratch("zone-note");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_at_tools(&h);
    open_sheet(&app, &vm);
    assert!(
        says(&app, "Time zone: EST (UTC-5)"),
        "the pinned zone's line"
    );

    let info = button(&app, ZONE_INFO);
    assert_eq!(info.accessible_description().as_deref(), Some(ZONE_TIP));
    assert!(!says(&app, ZONE_NOTE), "the note is closed at first");
    press(&app, ZONE_INFO);
    assert!(says(&app, ZONE_NOTE), "a press opens the note");
    press(&app, ZONE_INFO);
    assert!(!says(&app, ZONE_NOTE), "a second press closes it");

    // Escape closes the note first; the sheet stays, the focus goes to the
    // button (Space opens the note again).
    press(&app, ZONE_INFO);
    key(&app, slint::platform::Key::Escape);
    assert!(!says(&app, ZONE_NOTE), "Escape closes the note");
    assert!(
        vm.lock().expect("vm lock").export().is_open(),
        "not the sheet"
    );
    key(&app, slint::platform::Key::Space);
    assert!(says(&app, ZONE_NOTE), "Space on the button opens it again");

    // Tab moves the focus away; Escape closes the note and gives the focus
    // back to the button.
    key(&app, slint::platform::Key::Tab);
    key(&app, slint::platform::Key::Escape);
    assert!(!says(&app, ZONE_NOTE));
    key(&app, slint::platform::Key::Space);
    assert!(
        says(&app, ZONE_NOTE),
        "the focus came back to the info button"
    );
    assert!(vm.lock().expect("vm lock").export().note_open());

    // Escape twice: the note, then the sheet.
    key(&app, slint::platform::Key::Escape);
    key(&app, slint::platform::Key::Escape);
    assert!(!vm.lock().expect("vm lock").export().is_open());
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The visible focus rings' boxes (x, y, w, h). The testing backend has no
/// focus query, so the focus is read as a user sees it (the ui_focus way):
/// element queries skip hidden items, and `KitFocusRing` is visible only
/// while its control holds keyboard focus.
fn rings(app: &App) -> Vec<(f32, f32, f32, f32)> {
    ElementHandle::find_by_element_type_name(app, "KitFocusRing")
        .map(|e| {
            let (p, s) = (e.absolute_position(), e.size());
            (p.x, p.y, s.width, s.height)
        })
        .filter(|b| b.2 > 0.0 && b.3 > 0.0)
        .collect()
}

/// A ring is drawn around `el` (its box holds the element's).
fn ring_on(app: &App, el: &ElementHandle) -> bool {
    const T: f32 = 0.75;
    let (p, s) = (el.absolute_position(), el.size());
    rings(app).iter().any(|&(x, y, w, h)| {
        p.x >= x - T && p.y >= y - T && p.x + s.width <= x + w + T && p.y + s.height <= y + h + T
    })
}

/// Who holds the focus: the visible rings, and whether the app's root scope
/// (the Escape KeyBinding) holds it.
fn focus_state(app: &App) -> (Vec<(f32, f32, f32, f32)>, bool) {
    (rings(app), app.get_root_focused())
}

/// (e) P6-W35: the ring follows KEYBOARD focus only (P6-V28). A pointer
/// close — the info button's second click — leaves the focus where the
/// clicks left it (a click never focuses the button) and draws no ring on
/// the button; a keyboard close — Escape, or Space on the button — gives the
/// focus to the button with its ring. Red: the V46b focus return (the
/// second click moved the focus to the button and its ring showed).
#[test]
fn a_pointer_close_of_the_zone_note_draws_no_ring_and_a_key_close_does() {
    let dir = scratch("zone-ring");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_at_tools(&h);
    open_sheet(&app, &vm);
    let info = button(&app, ZONE_INFO);
    let before = focus_state(&app);
    assert!(!ring_on(&app, &info), "no ring on the info button at first");

    // By pointer: a click opens the note, a second click closes it.
    press(&app, ZONE_INFO);
    tick(2);
    assert!(says(&app, ZONE_NOTE), "a click opens the note");
    press(&app, ZONE_INFO);
    tick(2);
    assert!(!says(&app, ZONE_NOTE), "a second click closes it");
    assert!(
        !ring_on(&app, &info),
        "no ring on the info button after a pointer close"
    );
    assert_eq!(
        focus_state(&app),
        before,
        "the focus stays where the clicks left it"
    );

    // By keyboard: Escape closes a note the pointer opened; the focus goes
    // to the button, with its ring.
    press(&app, ZONE_INFO);
    tick(2);
    key(&app, slint::platform::Key::Escape);
    assert!(!says(&app, ZONE_NOTE), "Escape closes the note");
    assert!(
        vm.lock().expect("vm lock").export().is_open(),
        "not the sheet"
    );
    assert_eq!(rings(&app).len(), 1, "one ring after the Escape close");
    assert!(ring_on(&app, &info), "the ring is on the info button");
    assert!(!app.get_root_focused(), "the button holds the focus");

    // Space on the button opens the note, Space again closes it: the button
    // keeps the focus and its ring.
    key(&app, slint::platform::Key::Space);
    assert!(says(&app, ZONE_NOTE), "Space opens the note");
    key(&app, slint::platform::Key::Space);
    assert!(!says(&app, ZONE_NOTE), "Space closes it");
    assert_eq!(rings(&app).len(), 1, "one ring after the Space close");
    assert!(ring_on(&app, &info), "the ring stays on the info button");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// (f) P6-W35: the note closes with the sheet (Cancel while it is open), and
/// its focus return waits for an open sheet: nothing in the closing sheet
/// takes the focus, so it stays where it was. Red: without the
/// `ToolsExport.open` guard the closing sheet's info button took the focus
/// and the sheet's teardown dropped it (no ring, not the root scope).
#[test]
fn a_sheet_closed_with_the_note_open_takes_no_focus() {
    let dir = scratch("zone-close");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_at_tools(&h);
    open_sheet(&app, &vm);
    press(&app, ZONE_INFO);
    tick(2);
    assert!(says(&app, ZONE_NOTE), "the note is open");
    let before = focus_state(&app);

    press(&app, "Cancel");
    tick(4);
    assert!(
        !vm.lock().expect("vm lock").export().is_open(),
        "the sheet closed"
    );
    assert!(!says(&app, ZONE_NOTE));
    assert_eq!(focus_state(&app), before, "the focus stays where it was");
    let (r, root) = focus_state(&app);
    assert_eq!(
        r.len() + usize::from(root),
        1,
        "one element holds the focus (rings {r:?}, root scope {root})"
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// (d) P6-V46b: the date picker's "today" (`KitToday`, the wheels' upper
/// bound and the To side's start) is today in the zone in force: Pago Pago
/// (UTC−11), then — while the sheet is open — Kiritimati (UTC+14), always
/// a different day. Red: the P6-V46 UTC placeholder (UTC's day is never
/// both).
#[test]
fn the_pickers_today_follows_the_zone() {
    let _reset = ResetTime;
    let dir = scratch("zone-today");
    let gui = scratch("zone-today-gui");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_following(&h, &gui, "Pacific/Pago_Pago", five());

    open_sheet(&app, &vm);
    let west = today_in("Pacific/Pago_Pago");
    assert_eq!(kit_today(&app), west, "KitToday in Pago Pago");
    press(&app, "To: Today");
    assert_eq!(picker_day(&app), west, "the To picker opens on today");
    press(&app, "Cancel");

    rl_gui::vm::format::set_detected_zone(Some(zone("Pacific/Kiritimati")));
    beat(2);
    let east = today_in("Pacific/Kiritimati");
    assert_ne!(east, west, "a day apart");
    assert_eq!(kit_today(&app), east, "KitToday in Kiritimati");
    press(&app, "To: Today");
    assert_eq!(picker_day(&app), east, "the To picker opens on today");
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&gui);
}

/// Tab until one ring shows, on `el` (at most `max` presses).
fn tab_to(app: &App, el: &ElementHandle, what: &str, max: usize) {
    for _ in 0..max {
        key(app, slint::platform::Key::Tab);
        if rings(app).len() == 1 && ring_on(app, el) {
            return;
        }
    }
    panic!("Tab never reached {what} (rings {:?})", rings(app));
}

/// The visible date button whose label starts with `prefix` ("From: ").
fn side_button(app: &App, prefix: &str) -> ElementHandle {
    let p = prefix.to_owned();
    app.root_element()
        .query_descendants()
        .match_predicate(move |e| {
            e.accessible_role() == Some(AccessibleRole::Button)
                && e.accessible_label()
                    .is_some_and(|x| x.starts_with(p.as_str()))
        })
        .find_first()
        .unwrap_or_else(|| panic!("no visible button labelled {prefix:?}…"))
}

/// One ring shows, on `el`, and the root scope does not hold the focus.
fn only_ring_on(app: &App, el: &ElementHandle) -> bool {
    rings(app).len() == 1 && ring_on(app, el) && !app.get_root_focused()
}

/// P6-W36 (delta review a5 F5): the export sheet keeps the focus by
/// keyboard end to end. Space on the card's button opens the sheet with the
/// focus on From (the page under it leaves the Tab order); Space on From
/// opens the picker with the month wheel focused (Down rolls it); Escape
/// gives the focus back to From; Done (by Tab and Space) too; the ✕ (by Tab
/// and Space) hands it to its date button; Escape closes the sheet and the
/// card's button has it again. Red: every one of those moves destroyed the
/// focused control (or left the focus on the hidden opener), so the next key
/// went nowhere.
#[test]
fn the_export_sheet_keeps_the_focus_by_keyboard_end_to_end() {
    use slint::platform::Key;
    let dir = scratch("sheet-keys");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_at_tools(&h);

    let open = button(&app, OPEN);
    tab_to(&app, &open, "the card's button", 60);
    key(&app, Key::Space);
    pump_until(&vm, "the sheet's count", |v| {
        v.export().is_open() && matches!(v.export().count(), rl_gui::vm::export::Count::Done(_))
    });
    assert!(
        only_ring_on(&app, &button(&app, "From: First transaction")),
        "the sheet opens with the focus on From (rings {:?})",
        rings(&app)
    );
    assert!(
        shown(&app, OPEN, AccessibleRole::Button).is_none(),
        "the page under the sheet is hidden (out of the Tab order)"
    );
    // P6-X54 (a5 Gemini F12): the page header's Back too. Red before: the
    // header stayed visible under the opaque sheet (Tab stopped on it).
    assert!(
        shown(&app, "Back", AccessibleRole::Button).is_none(),
        "the header's Back is hidden under the sheet"
    );

    key(&app, Key::Space);
    assert!(says(&app, "Start date"), "Space on From opens the picker");
    let month = get(&app, "Month", AccessibleRole::Spinbox);
    assert!(
        only_ring_on(&app, &month),
        "the month wheel holds the focus (rings {:?})",
        rings(&app)
    );
    let before = picker_day(&app);
    key(&app, Key::DownArrow);
    settle();
    assert_ne!(picker_day(&app).month, before.month, "Down rolls the month");

    key(&app, Key::Escape);
    assert!(!says(&app, "Start date"), "Escape leaves the picker");
    assert!(
        vm.lock().expect("vm lock").export().is_open(),
        "not the sheet"
    );
    assert!(
        only_ring_on(&app, &button(&app, "From: First transaction")),
        "Escape gives the focus back to From (rings {:?})",
        rings(&app)
    );

    key(&app, Key::Space);
    key(&app, Key::DownArrow);
    settle();
    let done = button(&app, "Done");
    tab_to(&app, &done, "Done", 8);
    key(&app, Key::Space);
    pump_until(&vm, "the new count", |v| {
        v.export().range_days().0.is_some()
            && matches!(v.export().count(), rl_gui::vm::export::Count::Done(_))
    });
    assert!(
        only_ring_on(&app, &side_button(&app, "From: ")),
        "Done gives the focus back to From (rings {:?})",
        rings(&app)
    );

    let clear = button(&app, "Clear start date");
    tab_to(&app, &clear, "the start's ✕", 4);
    key(&app, Key::Space);
    assert_eq!(vm.lock().expect("vm lock").export().range_days().0, None);
    assert!(
        only_ring_on(&app, &button(&app, "From: First transaction")),
        "the ✕ hands the focus to its date button (rings {:?})",
        rings(&app)
    );

    key(&app, Key::Escape);
    assert!(!vm.lock().expect("vm lock").export().is_open());
    assert!(
        only_ring_on(&app, &button(&app, OPEN)),
        "the card's button has the focus again (rings {:?})",
        rings(&app)
    );
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-W36 (delta reviews a5 G1 F9, a5 N1 F4): the From / To buttons are
/// their own keyboard stops (role and label on the focused element, not the
/// pointer area) and answer an assistive tool's default action, which opens
/// the picker as Space does. A pointer open and a pointer move between the
/// views leave the focus with the root scope (no ring, Escape works). Red:
/// role and label sat on the TouchArea, which has no default action in
/// Slint 1.18.1 (nothing opened).
#[test]
fn the_date_buttons_answer_the_default_action_and_the_pointer_draws_no_ring() {
    let dir = scratch("sheet-a11y");
    let h = core_on(&dir);
    let _guard = StopOnDrop::new(&h);
    let (app, vm, _dialog) = unlocked_at_tools(&h);
    open_sheet(&app, &vm);
    let root_only = (Vec::new(), true);
    assert_eq!(focus_state(&app), root_only, "a pointer open: the root");
    press(&app, "From: First transaction");
    assert!(says(&app, "Start date"));
    assert_eq!(focus_state(&app), root_only, "a pointer pick: the root");
    press(&app, "Cancel");
    tick(2);
    assert!(!says(&app, "Start date"));
    assert_eq!(focus_state(&app), root_only, "a pointer cancel: the root");

    for (label, title) in [
        ("From: First transaction", "Start date"),
        ("To: Today", "End date"),
    ] {
        let b = button(&app, label);
        assert_eq!(
            b.type_name().as_deref(),
            Some("ExportDayButton"),
            "{label} is the button's keyboard stop"
        );
        b.invoke_accessible_default_action();
        tick(2);
        assert!(says(&app, title), "the default action opens {title}");
        key(&app, slint::platform::Key::Escape);
        assert!(!says(&app, title), "Escape closes {title}");
    }
    h.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
