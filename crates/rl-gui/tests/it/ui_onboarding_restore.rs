//! Onboarding restore screen UI test (P5-A2-2 decisions 1–4) — the full
//! flow against a real `Core` on fresh regtest data dirs, node-less (both
//! `check_words` and `restore_wallet` are vault-side operations, same
//! shape as tests/ui_onboarding_create.rs):
//!
//!   (a) an unknown word     → `Core::check_words` names its position
//!   (b) a bad checksum      → the checksum lands at the end of the phrase
//!   (c) the valid vector    → "All 12 words valid"
//!   (d) the birthday        → the picker covers the chain's genesis month
//!                              through the current month (newest first,
//!                              P5-A2-2-F1), and the month pick sends the
//!                              Unix time of the day before that month's
//!                              first day ("I don't know" → `None` = full
//!                              history)
//!   (e) Fast                → the mode pick, and `fast_restore_config`
//!                              flips Electrum on with the gui.toml servers
//!   (f) cancel during scan  → the scan PAUSES through `LiveDriver::cancel_scan`
//!                              (P5-FX-004b, D5 — never the shutdown flag).
//!                              While the result is still in flight the form
//!                              comes back with the words field wiped
//!                              (P5-FX-014; the password stays); when the
//!                              stale result lands (the vault work may have
//!                              finished in Core), the UI converges on the
//!                              wallet — route Home, the "Scan paused —
//!                              Resume" banner, the lock mirrors the unlock —
//!                              and Resume continues the scan from its
//!                              persisted batch (P5-FX-004a)
//!   (g) the Fast success    → back on the restore screen (back stack), the
//!                              phrase re-typed, the Core restarts with
//!                              Electrum on + the servers, the restore lands
//!                              and the first scan settles, route reaches
//!                              the services screen (P5-FX-002a item 5)
//!   (h) the mode notes     → P5-FX-016i (the owner's 11-14 call), reworded
//!                              by P6-X106: under the Private / Fast rows the
//!                              Private card warns it can miss futures and
//!                              assets you created or minted more than about
//!                              a day ago, and the Fast card warns it can
//!                              miss tokens other people sent you — present
//!                              for whichever mode is selected, with their
//!                              exact text, inside the scroll content and
//!                              unclipped at 1024×700 and 480×360 (the
//!                              screen scrolls since T6; the minimum-size
//!                              check wheel-scrolls the Flickable to the
//!                              bottom first)
//!
//! (f) runs BEFORE (g): v0 holds one wallet per data dir, and (f)'s
//! Core-side vault work creates the first one — so the base config the
//! Fast restart lands on points at the fresh dir. ONE test: a process
//! handles one `Core` (the runtime slot is global).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, type_into};
use crate::ui_focus;
use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CoreConfig, SyncPhase, SyncProgress, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_core::spv::FastRestoreStatus;
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::UiFlush;
use rl_gui::vm::onboarding_restore::{Mode, RestoreOutcome, ScanContext, Step};
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model};

/// The vault password for this test's wallets (a test constant, never
/// printed — closed lane: the assertion messages below never repeat it
/// either).
const PASSWORD: &str = "Gu7$hYp2!kMz";

/// A valid 12-word BIP39 test vector — the only word oracle is
/// `Core::check_words`; rl-gui never parses BIP39 itself (decision 1).
const GOOD_WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// Twelve list-valid words with a broken checksum (last word swapped:
/// `about` → `ability`) → `WordError::Checksum`.
const BAD_CHECKSUM: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon ability";

/// Twelve words with an unknown word at 0-indexed position 1 →
/// `WordError::Unknown { position: 1 }`, shown 1-indexed as "word 2".
const UNKNOWN_WORD: &str =
    "abandon quux abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// Twelve month names, index 0 = January (the label parser's table).
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Parse a picker label ("November 2026") into (year, month 1..=12).
fn parse_month_label(label: &str) -> (i32, i32) {
    let mut parts = label.rsplitn(2, ' ');
    let year = parts
        .next()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or_else(|| panic!("label {label:?} has no year"));
    let name = parts
        .next()
        .unwrap_or_else(|| panic!("label {label:?} has no month name"));
    let month = MONTH_NAMES
        .iter()
        .position(|m| *m == name)
        .map(|p| p as i32 + 1)
        .unwrap_or_else(|| panic!("label {label:?} has an unknown month"));
    (year, month)
}

/// Test oracle: the Unix seconds of the midnight BEFORE (year, month)'s
/// first day — a plain days loop, independent of the VM's civil math
/// (decision 3's mapping, verified against a separate implementation).
fn birthday_oracle(year: i32, month: i32) -> i64 {
    let month_days = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = |y: i32| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mut days: i64 = 0;
    for y in 1970..year {
        days += if leap(y) { 366 } else { 365 };
    }
    for m in 1..month {
        days += if m == 2 && leap(year) {
            29
        } else {
            month_days[(m - 1) as usize] as i64
        };
    }
    days * 86_400 - 86_400 // the day before the month's first day
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-{tag}-{}-{nanos}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

fn cfg(data_dir: PathBuf, servers: Vec<String>, electrum: bool) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: electrum,
        electrum_servers: servers,
        paranoid: false,
    }
}

/// Drain the VM's pending `Core` results until `pred` holds (or the
/// deadline).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let done = pred(&v);
        let _ = v.pump_results();
        drop(v);
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until: the expected state was not reached within 60 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Flush one pending Slint evaluation pass: `set_accessible_value` updates
/// the bound value synchronously, but a `changed value` handler runs on the
/// next evaluation — `mock_elapsed_time`'s synchronous step (P5-A2-1).
fn flush() {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
}

/// Wait for the cancelled restore's Core-side wallet file (the vault work
/// finishes regardless — Cancel stops the SCAN, not the vault), then keep
/// pumping until the stale result has reached the channel and converged on
/// the wallet (P5-FX-004b: created, unlocked, route Home + the paused
/// banner) — the CONDITION, not a fixed second (P6-T1: the stale `Ok` only
/// lands after the vault's Argon2id work, which runs well past one second
/// under load; the old fixed 1 s drain flaked G0 runs at load ~5-11). One
/// 30 s deadline covers both waits; on a miss the caller's asserts name what
/// never converged.
fn drain_stale(vm: &Rc<Mutex<AppVm>>, wallet_file: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let _ = v.pump_results();
        let landed = wallet_file.exists();
        let converged =
            v.onboarding_restore().created() && v.is_unlocked() && v.home().paused_scan();
        drop(v);
        if landed && converged {
            return;
        }
        if Instant::now() >= deadline {
            if !landed {
                panic!(
                    "drain_stale: {} did not appear within 30 s",
                    wallet_file.display()
                );
            }
            return; // the caller's asserts report what did not converge
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn restore_flow_check_words_birthday_fast_cancel() {
    init_no_event_loop();

    // 1. A real Core on a fresh regtest dir, node-less (fake endpoint:
    //    regtest has no embedded seeds — nothing dials it). The startup
    //    config and the Fast-restart base carry SEPARATE data dirs: the
    //    cancel phase (8) creates the first wallet in `dir1` inside Core,
    //    and the success phase (9) must land in the fresh `dir2` (v0: one
    //    wallet per data dir).
    let dir1 = temp_dir("ui-restore1");
    let dir2 = temp_dir("ui-restore2");
    let servers = vec!["127.0.0.1:50001".to_string(), "127.0.0.1:50002".to_string()];
    let (core, driver) = LiveDriver::start(
        cfg(dir1.clone(), servers.clone(), false),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    // P6-G30: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);

    // 2. The app + VM start ON the restore screen (the route a wallet-less
    //    install picks). Auto-lock effectively off for the test.
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingRestore,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        // The startup config is the Fast-restart base (decision 2): the
        // Electrum fast path is OFF here, like main's startup config.
        v.set_base_config(cfg(dir2.clone(), servers.clone(), false));
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant()
    );
    let g = || app.global::<rl_gui::OnboardingRestore>();
    assert_eq!(g().get_step(), 0, "the form shows first");

    // P5-V N-a: the month list overflows its bounded card (genesis → now), so
    // its own scrollbar indicator shows — Theme.scrollbar-thumb, 2 px wide,
    // inside the card's 64 px track (the fluent bar's 8 %-alpha thumb is
    // unreadable in dark).
    //
    // The window is given ROOM for the whole form (1024×900, the ui_receive /
    // ui_onboarding_import precedent) rather than the 1024×700 default:
    // the mode notes add lines under the Private/Fast rows, and
    // at 700 the "Restore wallet" button then sits below the Flickable's fold
    // — where the testing backend reports it clipped and the flow's
    // unscrolled click misses it. (The 480×360 / 1024×700 folded layouts are
    // verified by the mode_notes_unclipped_at_* tests below, which scroll.)
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    flush();
    // P5-V N-a's scrollbar-thumb check moved into step 6 below: the month
    // list now lives in a PopupWindow (P6-UI2f), so its thumb exists only
    // while the popup is open.

    // 3. (a) A bad word names its position: the phrase is checked as typed
    //    through `Core::check_words` — a complete 12-word phrase fires one
    //    check, and Core's 0-indexed position is shown 1-indexed.
    let words_field = ElementHandle::find_by_accessible_label(app.as_ref(), "Your 12 or 24 words")
        .next()
        .expect("the words field");
    words_field.set_accessible_value(UNKNOWN_WORD);
    flush();
    pump_until(&vm, |v| {
        v.onboarding_restore().word_error() == "Word 2 isn't in the list"
    });
    assert_eq!(g().get_word_error().as_str(), "Word 2 isn't in the list");

    // 4. (b) List-valid words with a broken checksum: the checksum lands at
    //    the end of the phrase (decision 1).
    words_field.set_accessible_value(BAD_CHECKSUM);
    flush();
    pump_until(&vm, |v| {
        v.onboarding_restore().word_error() == "The checksum doesn't match — re-check the words"
    });
    assert_eq!(
        g().get_word_error().as_str(),
        "The checksum doesn't match — re-check the words"
    );

    // 5. (c) The valid vector: the counter lands on "All 12 words valid".
    words_field.set_accessible_value(GOOD_WORDS);
    flush();
    pump_until(&vm, |v| v.onboarding_restore().words_ok());
    assert_eq!(g().get_word_error().as_str(), "");
    assert_eq!(g().get_word_counter().as_str(), "All 12 words valid");

    // 6. (d) The birthday: "I don't know" (sel 0) sends `None` = full
    //    history; the FIRST month row is the current month (newest first,
    //    P5-A2-2-F1) and picking it sends the midnight UTC of the day
    //    before its first day. The range itself — genesis month through
    //    the current month — is asserted on the VM's label list (the
    //    ListView only instantiates its visible rows).
    let first_month;
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            v.onboarding_restore().birthday_unix(),
            None,
            "\"I don't know\" = full history"
        );
        // D3 (P5-FX-004b item 3) + P6-X136 item 3: the full-history cost line
        // is a Private-mode fact; this flow runs in Fast mode, so the line is
        // empty (a picked month is empty in either mode).
        assert_eq!(
            v.onboarding_restore().birthday_hint(),
            "",
            "Fast mode: no cost line"
        );
        let labels = v.onboarding_restore().month_labels();
        assert_eq!(labels[0], "I don't know");
        assert_eq!(
            *labels.last().unwrap(),
            "February 2021",
            "the range reaches the chain's genesis month"
        );
        first_month = labels[1].clone();
    }
    // P6-X136 item 3: in Fast mode the cost line is hidden (Private-only) —
    // the select still reads "I don't know", but no cost line is shown for it.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Full history cost")
            .next()
            .is_none(),
        "Fast mode: the full-history cost line is not shown"
    );
    // P6-UI2f: the month list is a PopupWindow over the select button.
    // The button shows the current pick ("I don't know" = sel 0); pressing
    // it opens the list.
    let bday_sel = ElementHandle::find_by_accessible_label(app.as_ref(), "I don't know")
        .next()
        .expect("the birthday select showing \"I don't know\"");
    bday_sel.mock_single_click(PointerEventButton::Left);
    flush();
    // P5-V N-a: the month list overflows the popup (genesis → now), so its
    // own scrollbar indicator shows — Theme.scrollbar-thumb, 2 px wide,
    // inside the popup's 66 px track (fluent bar's 8 %-alpha thumb unreadable
    // in dark).
    let bday_thumb = ElementHandle::find_by_element_id(
        app.as_ref(),
        "OnboardingRestoreScreen::bday-scroll-thumb",
    )
    .next()
    .expect("the month list's scrollbar thumb (popup open)");
    let tsz = bday_thumb.size();
    assert!(
        tsz.width > 1.0 && tsz.width <= 2.5,
        "a thin indicator: {tsz:?}"
    );
    assert!(
        tsz.height >= 15.9 && tsz.height <= 66.1,
        "the thumb in its track: {tsz:?}"
    );
    let month_row = ElementHandle::find_by_accessible_label(app.as_ref(), &first_month)
        .next()
        .expect("the current-month row (visible in the opened list)");
    month_row.mock_single_click(PointerEventButton::Left);
    // The pick closed the popup: the month left the tree (only the select
    // button keeps its label).
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &first_month).count(),
        1,
        "the list closed after the pick (button label only)"
    );
    let (year, month) = parse_month_label(&first_month);
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_restore().birthday_sel(), 1);
        assert_eq!(
            v.onboarding_restore().birthday_unix(),
            Some(birthday_oracle(year, month)),
            "the midnight of the day before that month's first day"
        );
        // The birthday bounds the scan — the cost line is no longer needed.
        assert_eq!(v.onboarding_restore().birthday_hint(), "");
    }
    assert_eq!(g().get_birthday_sel(), 1);
    // The cost line left the tree once a month is picked (it collapses to
    // zero height + `visible: false`, which the test backend skips).
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Full history cost")
            .next()
            .is_none(),
        "the cost line hides once a month is picked"
    );

    // P6-UI2f: Escape with the list OPEN closes the list only. The app's
    // Escape binding pops the route, so the popup's focus scope must accept
    // the key first — if it didn't, the screen would leave Restore.
    let reopen = ElementHandle::find_by_accessible_label(app.as_ref(), &first_month)
        .next()
        .expect("the birthday select showing the picked month");
    reopen.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &first_month).count(),
        2,
        "the list is open again (button label + first row)"
    );
    let sel_before = g().get_birthday_sel();
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant(),
        "Escape with the list open stays on Restore (no route pop)"
    );
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &first_month).count(),
        1,
        "the list closed on Escape"
    );
    assert_eq!(g().get_birthday_sel(), sel_before, "Escape commits no pick");

    // 7. (e) Fast: preselected (P6-X63b, the owner, 11-27), the mode row
    //    keeps it, and the restart config flips Electrum on with the base
    //    (gui.toml) servers riding along.
    assert_eq!(g().get_mode_sel(), 1, "Fast is preselected (P6-X63b)");
    let fast = ElementHandle::find_by_accessible_label(app.as_ref(), "Fast")
        .next()
        .expect("the Fast row");
    fast.mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_restore().mode(), Mode::Fast);
    }
    assert_eq!(g().get_mode_sel(), 1);
    // (h) The notes sit under the rows for WHICHEVER mode is selected (Fast
    //    here). P6-X123: Private misses no future, and no note says so.
    let notes_of_both = || {
        ElementHandle::find_by_accessible_label(app.as_ref(), "Fast mode tokens note")
            .next()
            .expect("the tokens note under the mode rows");
        let futures =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Private mode futures note")
                .next();
        assert!(futures.is_none(), "Private misses no future");
    };
    notes_of_both();
    let fast_cfg = AppVm::fast_restore_config(&cfg(dir2.clone(), servers.clone(), false));
    assert!(
        fast_cfg.electrum_enabled,
        "the restart turns the Electrum fast path on"
    );
    assert_eq!(
        fast_cfg.electrum_servers, servers,
        "the gui.toml servers ride along"
    );
    assert_eq!(fast_cfg.data_dir, dir2, "the restart lands on the base dir");

    // 8. (f) Cancel during the scan (P5-FX-004b, D5): Private (no restart
    //    delay), submit, cancel IMMEDIATELY. Cancel PAUSES the scan
    //    (`LiveDriver::cancel_scan` — never the shutdown flag). The vault
    //    work may finish in Core meanwhile (Cancel stops the SCAN, not the
    //    vault): when the stale result lands, the UI converges on the
    //    wallet — route Home, the "Scan paused — Resume" banner, the lock
    //    mirrors the unlock — and Resume continues the scan from its
    //    persisted batch (P5-FX-004a).
    let private = ElementHandle::find_by_accessible_label(app.as_ref(), "Private")
        .next()
        .expect("the Private row");
    private.mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_restore().mode(), Mode::Private);
    }
    // (h) the same with Private selected.
    notes_of_both();
    let name = ElementHandle::find_by_accessible_label(app.as_ref(), "Wallet name")
        .next()
        .expect("the name field");
    name.set_accessible_value("cancel-test");
    let pw = ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field");
    pw.set_accessible_value(PASSWORD);
    let cf = ElementHandle::find_by_accessible_label(app.as_ref(), "Repeat the password")
        .next()
        .expect("the confirm field");
    cf.set_accessible_value(PASSWORD);
    flush();
    let restore_btn = ElementHandle::find_by_accessible_label(app.as_ref(), "Restore wallet")
        .next()
        .expect("the Restore button");
    restore_btn.mock_single_click(PointerEventButton::Left);
    assert_eq!(g().get_step(), 1, "submit moves to the restoring step");
    {
        let v = vm.lock().expect("vm lock");
        assert!(v.onboarding_restore().restore_in_flight());
        assert!(
            !v.onboarding_restore().progress().is_empty(),
            "the restoring title is up (phase or placeholder)"
        );
    }
    assert_eq!(
        g().get_password().as_str(),
        "",
        "the typed password clears when the call is in flight"
    );

    // Cancel immediately (no pump between the two clicks): the result has
    // not landed yet, so the form comes back first — the words are wiped
    // (P5-FX-014; the password stays) and no convergence has run.
    let cancel = ElementHandle::find_by_accessible_label(app.as_ref(), "Cancel")
        .next()
        .expect("the Cancel button");
    cancel.mock_single_click(PointerEventButton::Left);
    assert_eq!(g().get_step(), 0, "the form comes back");
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.onboarding_restore().restore_in_flight());
        assert_eq!(
            v.onboarding_restore().error(),
            "Restore cancelled — your words were cleared"
        );
        assert!(!v.onboarding_restore().created());
        assert_eq!(
            v.onboarding_restore().words_snapshot().as_str(),
            "",
            "cancel wiped the words (P5-FX-014)"
        );
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant(),
        "convergence waits for the stale result"
    );

    // The Core finishes the vault work regardless: wait for its wallet
    // file, then drain — the stale Ok CONVERGES on the wallet (Fable 004,
    // the old drop-on-stale left a live wallet behind the form): route
    // Home, the paused banner, the lock mirrors Core's unlock.
    drain_stale(
        &vm,
        &dir1
            .join("regtest")
            .join("wallets")
            .join("cancel-test.sqlite"),
    );
    {
        let v = vm.lock().expect("vm lock");
        assert!(
            v.onboarding_restore().created(),
            "the UI and Core agree the wallet exists"
        );
        assert!(v.is_unlocked(), "the lock mirrors Core's unlock state");
        assert!(v.home().paused_scan(), "Home carries the paused banner");
        assert_eq!(
            v.onboarding_restore().words_snapshot().as_str(),
            "",
            "the stale result can't resurrect the wiped words"
        );
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the convergence routes Home"
    );
    let home_g = || app.global::<rl_gui::Home>();
    assert!(home_g().get_scan_paused(), "the banner is visible on Home");
    ElementHandle::find_by_accessible_label(app.as_ref(), "Scan paused")
        .next()
        .expect("the paused banner row is on screen");
    let resume_btn = ElementHandle::find_by_accessible_label(app.as_ref(), "Resume")
        .next()
        .expect("the banner's Resume button");

    // The driver reports the pause through the command thread (requirement
    // 4: queued like `call`, off the locks `restart` holds): cancel landed
    // before the report.
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    handle.scan_paused(move |b| {
        let _ = tx.send(b);
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(10))
            .expect("scan_paused answers"),
        "the scan is paused in the driver"
    );

    // Resume (D5): the banner clears and the scan continues from its
    // persisted batch.
    resume_btn.mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.home().paused_scan(), "the banner cleared");
        assert!(v.is_unlocked(), "the wallet stays unlocked");
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "Resume stays on Home"
    );
    assert!(!home_g().get_scan_paused(), "the banner row is gone");
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Resume")
            .next()
            .is_none(),
        "no banner element left in the tree"
    );
    // P6-G30: the Resume command queues on the driver's command thread
    // behind whatever the click handler is still doing, so under load a
    // single read can still report the pre-resume pause — wait on the
    // CONDITION (poll until false, bounded at 30 s) instead of asserting
    // one sample.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (tx2, rx2) = std::sync::mpsc::channel::<bool>();
        handle.scan_paused(move |b| {
            let _ = tx2.send(b);
        });
        let paused = rx2
            .recv_timeout(Duration::from_secs(10))
            .expect("scan_paused answers");
        if !paused {
            break; // the pause was lifted — the scan continues
        }
        assert!(
            Instant::now() < deadline,
            "the pause was lifted — the scan continues"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // 9. (g) The Fast success: the back stack returns to the restore
    //    screen (the convergence pushed Home over it), the phrase is
    //    re-typed (the cancel wiped it), and the Fast submit restarts the
    //    Core (Electrum on + the gui.toml servers, base dir dir2) — the
    //    restore lands and the screen stays up through the first scan
    //    (item 2: progress line + Cancel); node-less the scan never
    //    settles, so the route only moves on settle (the scripted-Sync
    //    unit tests pin that path).
    {
        let mut v = vm.lock().expect("vm lock");
        v.escape(); // the back stack pops: Home → the restore screen
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant(),
        "the back stack returns to the restore form"
    );
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            v.onboarding_restore().mode(),
            Mode::Private,
            "(f) left the mode on Private"
        );
    }
    // The success phase needs the Fast restart: switch the mode row back.
    fast.mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_restore().mode(), Mode::Fast);
    }
    // P5-FX-014 (Fable 014): the cancel above wiped the words field, so the
    // Fast submit re-types the phrase and waits for the check to pass.
    words_field.set_accessible_value(GOOD_WORDS);
    flush();
    pump_until(&vm, |v| v.onboarding_restore().words_ok());
    name.set_accessible_value("ui-restore");
    pw.set_accessible_value(PASSWORD);
    cf.set_accessible_value(PASSWORD);
    flush();
    restore_btn.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        g().get_step(),
        1,
        "the Fast submit moves to the restoring step"
    );
    // P5-FX-004b item 2: the screen stays up through the first scan — the
    // real progress line (P5-FX-020c) and the Cancel — and the route
    // reaches services when the scan settles. Node-less, the restarted
    // Core's scan never makes progress (no peers to sync with): the restore
    // itself lands (the wallet file in dir2) while the screen stays on the
    // Restoring step with the progress line and a live Cancel — the
    // contract of item 2; a settled scan (with peers) would route on
    // settle (P5-FX-002a item 5), which the scripted-Sync unit tests pin.
    pump_until(&vm, |v| {
        v.onboarding_restore().created() && !v.onboarding_restore().restore_in_flight()
    });
    {
        let v = vm.lock().expect("vm lock");
        assert!(v.onboarding_restore().created());
        assert!(!v.onboarding_restore().restore_in_flight());
        assert_eq!(
            v.route(),
            Screen::OnboardingRestore,
            "the screen stays up while the first scan runs (item 2)"
        );
        assert_eq!(
            v.onboarding_restore().step(),
            Step::Restoring,
            "the restoring step shows the progress line"
        );
        assert_eq!(
            v.onboarding_restore().progress(),
            "Starting",
            "the placeholder title before the first Sync lands"
        );
    }
    ElementHandle::find_by_accessible_label(app.as_ref(), "Cancel")
        .next()
        .expect("the Cancel is still on the restore screen while the scan runs");
    assert!(
        dir2.join("regtest")
            .join("wallets")
            .join("ui-restore.sqlite")
            .exists(),
        "the restarted Core (Electrum on) created the wallet in the fresh dir"
    );
    assert_eq!(
        g().get_password().as_str(),
        "",
        "no password left in the fields"
    );
    assert_eq!(
        g().get_words().as_str(),
        "",
        "the words field clears on success"
    );

    // P6-X118: the Fast restore's end. The servers' step is this screen's;
    // the scan above what they proved goes on at Home, by the same route.
    let feed = |height: u32, status: FastRestoreStatus| {
        let mut v = vm.lock().expect("vm lock");
        v.set_scan_context(Some(ScanContext {
            fast: Some(status),
            ..ScanContext::default()
        }));
        v.handle_flush(&UiFlush {
            sync: Some(SyncProgress {
                phase: SyncPhase::Scanning,
                height,
                target_height: 1_475_836,
                peers: 3,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
        drop(v);
        flush();
    };
    for status in [FastRestoreStatus::Asking, FastRestoreStatus::Done] {
        feed(1_100_000, status);
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingRestore.discriminant(),
            "{status:?}: the servers' step is this screen's"
        );
    }
    feed(1_455_836, FastRestoreStatus::Done);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingServices.discriminant(),
        "the scan begins above what the servers proved"
    );
    pump_until(&vm, |v| {
        v.onboarding_services().load_state() == LoadState::Loaded
    });
    let done = ElementHandle::find_by_accessible_label(app.as_ref(), "Done")
        .next()
        .expect("the Done button");
    crate::support::input::click(app.as_ref(), &done);
    pump_until(&vm, |v| v.route() == Screen::Home);
    assert!(
        !vm.lock().expect("vm lock").home().scan_notice_shown(),
        "20,000 blocks to go: no notice"
    );
    feed(1_475_836, FastRestoreStatus::Done);
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the scan's end ends no screen a second time"
    );

    pump_until(&vm, |_| true); // drain any remaining results
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir1);
    let _ = std::fs::remove_dir_all(&dir2);
}

// ── P6-X106 (P6-X123: the futures note is gone): the mode notes ─────────────

/// (h) The exact sentence under the Fast row. Electrum lists an output under
/// the hash of its whole script, and a token output's script carries the
/// asset data — so a token someone else sent (in a transaction that paid the
/// wallet no RTM) never comes back; a Private restore's filtered-block scan
/// (public-key-hash matches) finds it.
const FAST_TOKENS_NOTE: &str = "Fast can miss tokens other people sent you. Private finds those.";

/// A layout-only app on the restore screen (NO Core: the notes' presence
/// and geometry don't depend on the handle, and the process's one global
/// Core slot stays the flow test's).
fn note_app() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::OnboardingRestore,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant()
    );
    (app, vm)
}

/// (h) The Fast tokens note at one window size: present with the exact
/// sentence and fully inside the scroll viewport (unclipped). The form
/// overflows the small window, so when the note sits below the fold the
/// Flickable is wheel-scrolled to the bottom first (negative delta scrolls
/// down in 1.18; the screen scrolls since T6, so the note lives in the
/// scroll content — `steps-scroll`'s column — not beside it).
fn assert_mode_notes(app: &Rc<rl_gui::App>, window_w: f32, window_h: f32) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: window_w,
            height: window_h,
        }));
    flush();
    let scroll =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    let form = ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::form")
        .next()
        .expect("the form step");
    let mut note = None;
    for _ in 0..20 {
        note =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Fast mode tokens note").next();
        if note.is_some() {
            break;
        }
        scroll.scroll(0.0, -500.0);
        flush();
    }
    // P6-X63b: the Private card gained its time note, so a note that just
    // came into view may still be cut at the fold: the cards are the form's
    // last row, so scroll to the very bottom and look again.
    if note.is_some() {
        for _ in 0..3 {
            scroll.scroll(0.0, -500.0);
            flush();
        }
        note =
            ElementHandle::find_by_accessible_label(app.as_ref(), "Fast mode tokens note").next();
    }
    let note = note.expect("the Fast tokens note (after scrolling to the bottom)");
    assert_eq!(
        note.accessible_value().as_deref(),
        Some(FAST_TOKENS_NOTE),
        "the note carries the exact sentence"
    );
    let p = note.absolute_position();
    let s = note.size();
    // P6-UI2f: the note sits inside its CARD (each mode card
    // carries its own notes), so it is at most half the form width — non-zero,
    // never wider than the form, no horizontal clip.
    let fsz = form.size();
    assert!(
        s.width > 0.0 && s.width <= fsz.width + 1.0,
        "the note inside the Fast card: {s:?} vs form {fsz:?} at {window_w:.0}x{window_h:.0}"
    );
    assert!(
        p.x >= 0.0,
        "note left edge {p:?} clipped left of the window"
    );
    assert!(
        p.x + s.width <= window_w,
        "note right edge {:.1} clipped past the window edge ({window_w:.0}) at {window_w:.0}x{window_h:.0}",
        p.x + s.width
    );
    // P6-UI2f-R F1: each mode note sits inside its card's CONTENT box, not
    // just inside the window. The card's layout pads s3 (12 px) on each
    // side; a note bound to the layout's full width wrapped into that
    // padding, and at 1024x700 its last glyph touched the card border.
    for (label, card_id) in [
        // P6-X63b: the cards are the shared `ModeCards` component now.
        ("Private mode note", "ModeCards::private-card"),
        ("Fast mode privacy note", "ModeCards::fast-card"),
        // P6-X106: the Fast card's second note (its tokens warning).
        ("Fast mode tokens note", "ModeCards::fast-card"),
    ] {
        let n = ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("the {label} renders"));
        let card = ElementHandle::find_by_element_id(app.as_ref(), card_id)
            .next()
            .unwrap_or_else(|| panic!("{card_id} renders"));
        let (np, ns) = (n.absolute_position(), n.size());
        let (cp, cs) = (card.absolute_position(), card.size());
        let pad = 12.0; // Theme.s3, the card layout's padding
        let (inner_l, inner_r) = (cp.x + pad, cp.x + cs.width - pad);
        assert!(
            np.x >= inner_l - 0.5 && np.x + ns.width <= inner_r + 0.5,
            "the {label} spans {:.1}..{:.1}, outside its card's content box {inner_l:.1}..{inner_r:.1} at {window_w:.0}x{window_h:.0}",
            np.x,
            np.x + ns.width
        );
    }
    // Fully inside the scroll viewport: the note sits in the Flickable's
    // content (below the title) and nothing cuts it at the fold.
    let sp = scroll.absolute_position();
    let ssz = scroll.size();
    let note_top = p.y;
    let note_bottom = p.y + s.height;
    assert!(
        note_top >= sp.y - 0.5 && note_bottom <= sp.y + ssz.height + 0.5,
        "note spans {note_top:.0}..{note_bottom:.0}, outside the scroll viewport {:.0}..{:.0} at {window_w:.0}x{window_h:.0}",
        sp.y,
        sp.y + ssz.height
    );
    // P6-X106: the Fast card carries two notes, the Private card one. The
    // row's `cross-axis-alignment: stretch`
    // keeps the pair the SAME height (the taller card sets the row height and
    // both stretch to it) — assert that directly so a future asymmetric note
    // change can't quietly make one card taller than the other.
    let card = |id: &str| {
        let e = ElementHandle::find_by_element_id(app.as_ref(), id)
            .next()
            .unwrap_or_else(|| panic!("{id} renders"));
        (e.absolute_position(), e.size())
    };
    let (pp, ps) = card("ModeCards::private-card");
    let (fp, fs) = card("ModeCards::fast-card");
    assert!(
        (ps.height - fs.height).abs() <= 1.0,
        "the mode cards differ in height at {window_w:.0}x{window_h:.0}: Private {:.1}px vs Fast {:.1}px",
        ps.height,
        fs.height
    );
    let _ = (pp, fp); // positions checked per-note above; keep both probed
}

#[test]
fn mode_notes_unclipped_at_default_size() {
    let (app, _vm) = note_app();
    assert_mode_notes(&app, 1024.0, 700.0);
}

#[test]
fn mode_notes_unclipped_at_minimum_size() {
    let (app, _vm) = note_app();
    assert_mode_notes(&app, 480.0, 360.0);
}

// ── P6-UI2f: the fixed footer, the word-count chips, the mode cards ────────

/// Scroll the form's Flickable until `label` is on screen (the form column is
/// taller than the window's form viewport, so a bottom-of-form element is
/// unfindable until scrolled up — the same recipe as assert_mode_notes'
/// scroll loop; negative delta scrolls down in 1.18).
fn scroll_steps_to(app: &Rc<rl_gui::App>, label: &str) {
    let scroll =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    for _ in 0..40 {
        if ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .is_some()
        {
            return;
        }
        scroll.scroll(0.0, -500.0);
        flush();
    }
    panic!("scroll_steps_to: {label} never came on screen");
}

/// (P6-UI2f) "Restore wallet" and "Cancel" sit in a fixed footer — inside
/// the window at this size (019 item 4: the old button sat under the bottom
/// edge at 1024×700; the form scrolls above the footer).
fn footer_buttons_inside(app: &Rc<rl_gui::App>, window_w: f32, window_h: f32) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: window_w,
            height: window_h,
        }));
    flush();
    for label in ["Restore wallet", "Cancel"] {
        let b = ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("the {label} button in the footer"));
        let p = b.absolute_position();
        let s = b.size();
        assert!(
            p.x >= -0.5 && p.y >= -0.5,
            "the {label} button starts off-window: {p:?} at {window_w:.0}x{window_h:.0}"
        );
        assert!(
            p.x + s.width <= window_w + 0.5,
            "the {label} button clips right ({:.1} > {window_w:.0}) at {window_w:.0}x{window_h:.0}",
            p.x + s.width
        );
        assert!(
            p.y + s.height <= window_h + 0.5,
            "the {label} button clips below the bottom edge ({:.1} > {window_h:.0}) at {window_w:.0}x{window_h:.0}",
            p.y + s.height
        );
    }
}

#[test]
fn restore_footer_buttons_on_screen_at_default_size() {
    let (app, _vm) = note_app();
    footer_buttons_inside(&app, 1024.0, 700.0);
}

#[test]
fn restore_footer_buttons_on_screen_at_minimum_size() {
    let (app, _vm) = note_app();
    footer_buttons_inside(&app, 480.0, 360.0);
}

/// (P6-UI2f) Word count is a two-chip KitChipRow ("12 words" / "24 words")
/// instead of two switches: a pointer pick on either chip fires the same
/// `count-selected` callback as before, and the VM stays authoritative.
#[test]
fn word_count_chips_pick_12_and_24() {
    let (app, _vm) = note_app();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    flush();
    let g = || app.global::<rl_gui::OnboardingRestore>();
    assert_eq!(g().get_word_count_sel(), 12, "the default is 12 words");
    scroll_steps_to(&app, "24 words");
    let chip24 = ElementHandle::find_by_accessible_label(app.as_ref(), "24 words")
        .next()
        .expect("the 24-words chip");
    assert_eq!(
        chip24.accessible_role(),
        Some(i_slint_backend_testing::AccessibleRole::Button)
    );
    chip24.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(g().get_word_count_sel(), 24, "picking the 24-words chip");
    let chip12 = ElementHandle::find_by_accessible_label(app.as_ref(), "12 words")
        .next()
        .expect("the 12-words chip");
    chip12.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(g().get_word_count_sel(), 12, "picking back to 12 words");
}

/// (P6-UI2f) The D3 cost hint ("I don't know" = full-history scan cost) sits
/// in the birthday column under the select button and wraps inside it —
/// before the rework it was a row sibling with `width: parent.width`, which
/// placed it at the column's right edge running off the window (measured
/// 976 px from x 1008 at 1024×700): the line was never actually visible.
#[test]
fn birthday_cost_hint_wraps_inside_the_column() {
    let (app, vm) = note_app();
    // P6-X136 item 3: the cost hint is a Private-mode fact (empty while Fast is
    // selected) — select Private so the line exists, then assert it wraps inside
    // the birthday column.
    vm.lock().expect("vm lock").mode_selected(0);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    flush();
    let e = ElementHandle::find_by_accessible_label(app.as_ref(), "Full history cost")
        .next()
        .expect("the D3 cost hint under the birthday select");
    let p = e.absolute_position();
    let s = e.size();
    assert!(
        p.x >= -0.5 && p.x + s.width <= 1024.0 + 0.5,
        "the cost hint stays inside the window: pos {p:?}, size {s:?}"
    );
    // The birthday column at a 1024 px window: (1024 − 2×s4 − s2) / 2 = 492.
    assert!(
        s.width <= 492.5,
        "the hint wraps inside the birthday column (492 px), not the full row: {s:?}"
    );
}

/// (P6-UI2f) Private / Fast are two equal cards, each a radio-button with a
/// mark: a pointer pick selects it (the VM's `mode-selected`), the
/// accessible state tracks the selection, and the other card un-marks.
/// P6-X63b (the owner, 11-27): Fast is preselected.
#[test]
fn mode_cards_select_radio() {
    let (app, _vm) = note_app();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    flush();
    let g = || app.global::<rl_gui::OnboardingRestore>();
    assert_eq!(g().get_mode_sel(), 1, "the default is Fast (P6-X63b)");
    {
        let v = _vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_restore().mode(), Mode::Fast);
    }
    scroll_steps_to(&app, "Private");
    let priv_card = ElementHandle::find_by_accessible_label(app.as_ref(), "Private")
        .next()
        .expect("the Private card");
    assert_eq!(
        priv_card.accessible_role(),
        Some(i_slint_backend_testing::AccessibleRole::RadioButton)
    );
    assert_eq!(
        priv_card.accessible_checked(),
        Some(false),
        "Private starts unselected"
    );

    let fast_card = ElementHandle::find_by_accessible_label(app.as_ref(), "Fast")
        .next()
        .expect("the Fast card");
    assert_eq!(
        fast_card.accessible_checked(),
        Some(true),
        "Fast starts selected (P6-X63b)"
    );

    // P6-V20: the checklist made the form taller — bring the Fast card's
    // centre above the fixed footer before clicking it.
    let steps =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    for _ in 0..40 {
        let c = fast_card.absolute_position().y + fast_card.size().height / 2.0;
        if c < 700.0 - 120.0 {
            break;
        }
        steps.scroll(0.0, -40.0);
        flush();
    }
    fast_card.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(g().get_mode_sel(), 1, "picking the Fast card");
    let fast_now = ElementHandle::find_by_accessible_label(app.as_ref(), "Fast")
        .next()
        .expect("the Fast card (re-found)");
    assert_eq!(
        fast_now.accessible_checked(),
        Some(true),
        "the mark moves to Fast"
    );

    let priv_now = ElementHandle::find_by_accessible_label(app.as_ref(), "Private")
        .next()
        .expect("the Private card (re-found)");
    priv_now.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(g().get_mode_sel(), 0, "picking back to the Private card");
    assert_eq!(priv_now.accessible_checked(), Some(true));
    assert_eq!(
        fast_now.accessible_checked(),
        Some(false),
        "the mark leaves Fast"
    );
    // P6-X63b: and Fast again (the click changes the pick, both ways).
    fast_now.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(g().get_mode_sel(), 1, "picking Fast again");
    assert_eq!(fast_now.accessible_checked(), Some(true));
}

// ── (P6-UI2g) the restoring step's progress block ─────────────────────────────

/// Seed a mid-restore state through the real VM path — words validated,
/// submit, the vault result, one mid-scan `Sync` — then push the globals
/// once (`start()` syncs every section).
fn seed_restoring_mid_sync(vm: &Rc<Mutex<AppVm>>) {
    let mut v = vm.lock().expect("vm lock");
    let r = v.onboarding_restore_mut();
    r.words_edited(GOOD_WORDS);
    let generation = r.begin_check().expect("a full phrase is checkable");
    r.apply_check_words(generation, Ok(()));
    assert!(r.words_ok(), "the vector phrase is valid");
    r.begin_restore("seed", PASSWORD, PASSWORD, "")
        .expect("submit");
    let info = WalletInfo {
        name: "seed".to_string(),
        created_at: 0,
        words: None,
        xpub: None,
        warnings: Vec::new(),
    };
    assert_eq!(r.apply_restore(Ok(info)), RestoreOutcome::ScanRunning);
    // P6-X118: the header step, 60 s into the older headers.
    for i in 0..=30_u64 {
        r.set_time_ms(Some(i64::try_from(i).expect("small") * 2_000));
        let ended = r.sync_progress_in(
            &SyncProgress {
                phase: SyncPhase::Headers,
                height: 1_475_836,
                target_height: 1_475_836,
                peers: 6,
                eta_secs: Some(4_200),
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            },
            &ScanContext {
                extension: Some((i * 10_000, 1_000_000)),
                ..ScanContext::default()
            },
        );
        assert!(!ended);
    }
    // Push the mirrors once (the pump would do it on the next tick).
    v.start();
}

/// (P6-UI2g) The restoring step at one window size: the centred block
/// shows the phase title, the bar (track + fill at height/target), the
/// blocks line (grouped digits), the ETA + peers lines and the close
/// note — and Cancel stays inside the window.
fn assert_restoring_block(app: &Rc<rl_gui::App>, window_w: f32, window_h: f32) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: window_w,
            height: window_h,
        }));
    flush();

    // The title (the block keeps its "Restore progress" accessible label).
    let title = ElementHandle::find_by_accessible_label(app.as_ref(), "Restore progress")
        .next()
        .expect("the restoring step's title");
    assert_eq!(
        title.accessible_value().as_deref(),
        Some("Downloading older headers"),
        "the phase title (seeded in the header step)"
    );

    // The bar: the track spans the column (and the title's width) and sits
    // centred in the window; the fill is between 0 and the track.
    let bar = ElementHandle::find_by_element_id(app.as_ref(), "ScanProgress::scan-bar")
        .next()
        .expect("the progress bar");
    let bp = bar.absolute_position();
    let bs = bar.size();
    assert!(
        (bs.width - title.size().width).abs() < 1.0,
        "the bar spans the column (bar {:.1} vs title {:.1})",
        bs.width,
        title.size().width
    );
    assert!(
        (bp.x - (window_w - bs.width) / 2.0).abs() < 1.0,
        "the block is centred (bar x {:.1}, want {:.1})",
        bp.x,
        (window_w - bs.width) / 2.0
    );
    assert!(
        bp.x >= -0.5 && bp.y >= -0.5,
        "the bar starts off-window: {bp:?}"
    );
    assert!(
        bp.x + bs.width <= window_w + 0.5 && bp.y + bs.height <= window_h + 0.5,
        "the bar clips the window: {bp:?} {bs:?} at {window_w:.0}x{window_h:.0}"
    );
    let fill = ElementHandle::find_by_element_id(app.as_ref(), "ScanProgress::scan-bar-fill")
        .next()
        .expect("the bar fill");
    assert!(
        (fill.size().width - bs.width * 0.3).abs() < 1.0,
        "300,000 of 1,000,000 headers (got {:.1} of {:.1})",
        fill.size().width,
        bs.width
    );
    assert_eq!(
        fill.absolute_position(),
        bp,
        "P6-X118: from the left edge, not from the middle"
    );

    // P6-X63b: the steps list (Fast, the default), centred under the title;
    // P6-X118: up to the scan, which is Home's, and one bar.
    let steps = [
        ("Connect to the network", "done"),
        ("Download block headers", "now"),
        ("Ask the Electrum servers", "next"),
    ];
    for label in [
        "Scan blocks for this wallet",
        "Finish up",
        "Total progress",
        "Total progress bar",
    ] {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .is_none(),
            "{label:?} is not on the restore screen"
        );
    }
    let (mut col_l, mut col_r) = (f32::MAX, f32::MIN);
    for (name, state) in steps {
        let row = ElementHandle::find_by_accessible_label(app.as_ref(), name)
            .next()
            .unwrap_or_else(|| panic!("the {name:?} step row"));
        assert_eq!(row.accessible_value().as_deref(), Some(state), "{name}");
        let (rp, rs) = (row.absolute_position(), row.size());
        col_l = col_l.min(rp.x - 20.0); // the marker (s3) + the row spacing (s2)
        col_r = col_r.max(rp.x + rs.width);
        assert!(
            rp.y > title.absolute_position().y,
            "the steps sit under the title"
        );
    }
    assert!(
        ((col_l + col_r) / 2.0 - window_w / 2.0).abs() < 2.0,
        "the steps column is centred ({col_l:.1}..{col_r:.1} in {window_w:.0})"
    );

    // P6-X63b: the lines below the steps may sit under the fold at the
    // small size: the body scrolls (the restore form's Flickable) — bring
    // each into full view before measuring it.
    let scroll =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    let reveal = |label: &str| -> ElementHandle {
        for _ in 0..80 {
            if let Some(e) = ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .filter(|e| e.absolute_position().y + e.size().height <= window_h + 0.5)
            {
                return e;
            }
            scroll.scroll(0.0, -24.0);
            flush();
        }
        panic!("{label:?} never came fully into view at {window_w:.0}x{window_h:.0}");
    };

    // The blocks line, grouped digits.
    let blocks = reveal("Blocks line");
    assert_eq!(
        blocks.accessible_value().as_deref(),
        Some("Header 300,000 of 1,000,000")
    );

    // The time left (P6-X118: Home's words) and the peers line.
    let eta = reveal("ETA line");
    let text = eta.accessible_value().unwrap_or_default();
    assert!(
        text.starts_with("About 2 min left, ready "),
        "70 % at 1 % per 2 s: {text}"
    );
    let peers = reveal("Peers line");
    assert_eq!(peers.accessible_value().as_deref(), Some("6 peers"));

    // The close note (true since P6-F015).
    let note = reveal("Close window note");
    assert_eq!(
        note.accessible_value().as_deref(),
        Some(
            "Try not to close Raptor Lite while it restores. If you do, the restore picks up where it left off.",
        )
    );

    // Cancel stays inside the window.
    let cancel = reveal("Cancel");
    let cp = cancel.absolute_position();
    let cs = cancel.size();
    assert!(
        cp.x >= -0.5 && cp.y >= -0.5,
        "Cancel off-window top-left: {cp:?}"
    );
    assert!(
        cp.x + cs.width <= window_w + 0.5 && cp.y + cs.height <= window_h + 0.5,
        "Cancel clips the window: {cp:?} {cs:?} at {window_w:.0}x{window_h:.0}"
    );
}

#[test]
fn restoring_progress_block_at_default_size() {
    let (app, vm) = note_app();
    seed_restoring_mid_sync(&vm);
    assert_restoring_block(&app, 1024.0, 700.0);
}

#[test]
fn restoring_progress_block_at_minimum_size() {
    let (app, vm) = note_app();
    seed_restoring_mid_sync(&vm);
    assert_restoring_block(&app, 480.0, 360.0);
}

// ── P6-X04 (closing review 123 item 4): Back wipes the typed words ──────

/// The owner, 11-24: "Wipe typed words on onboarding Back". Leaving the
/// restore screen with Back (Escape, the same handler) empties the words
/// box and the passphrase box, as it already did for the password boxes;
/// the VM's zeroized mirrors and the word counter reset with them.
#[test]
fn back_wipes_the_typed_words_and_passphrase() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::OnboardingWelcome,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    let field = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    // Welcome -> Restore by a real click (click-rule 2: no vm.navigate).
    field("Seed word restore").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant(),
        "the click opened the restore screen"
    );
    let g = || app.global::<rl_gui::OnboardingRestore>();
    let fresh_counter = g().get_word_counter().to_string();

    // Public vector words (not a full phrase: no check fires node-less).
    field("Your 12 or 24 words").set_accessible_value("abandon abandon ability");
    flush();
    field("Passphrase (optional)").set_accessible_value("vector-passphrase");
    flush();
    assert_eq!(g().get_words().as_str(), "abandon abandon ability");
    assert_eq!(g().get_passphrase().as_str(), "vector-passphrase");
    assert_ne!(
        g().get_word_counter().to_string(),
        fresh_counter,
        "the counter follows the typed words"
    );

    // Back.
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingWelcome.discriminant(),
        "Back left the restore screen"
    );
    assert_eq!(g().get_words().as_str(), "", "the words box is wiped");
    assert_eq!(g().get_passphrase().as_str(), "", "the passphrase is wiped");
    assert!(
        !vm.lock()
            .expect("vm lock")
            .onboarding_restore()
            .passphrase_set(),
        "the VM's passphrase mirror is wiped"
    );

    // Forward again (the same click): both boxes are empty, the counter is
    // the fresh one.
    field("Seed word restore").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant(),
        "the click opened the restore screen again"
    );
    assert_eq!(
        field("Your 12 or 24 words").accessible_value().as_deref(),
        Some("")
    );
    assert_eq!(
        field("Passphrase (optional)").accessible_value().as_deref(),
        Some("")
    );
    assert_eq!(g().get_word_counter().to_string(), fresh_counter);
}

// ── P6-X121 ────────────────────────────────────────────────────────────────

/// Item 1 on the restore form. A real `Core` checks the words (`check_words`
/// needs no node), so the repeat is the only error left; the words typed
/// while the repeat's error stands all land in their own box.
#[test]
fn restore_wrong_repeat_password_stays_in_view_at_480x360() {
    init_no_event_loop();
    let dir = temp_dir("ui-x121-restore");
    let servers = vec!["127.0.0.1:50001".to_string(), "127.0.0.1:50002".to_string()];
    let (core, driver) = LiveDriver::start(
        cfg(dir, servers, false),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let _stop_guard = StopOnDrop::new(&handle);

    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingRestore,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    ui_focus::pump();
    let screen = "OnboardingRestoreScreen";
    ui_focus::wrong_repeat_case(&app, screen, "Restore wallet", PASSWORD, |scroll| {
        let el = ui_focus::wheel_to(&app, scroll, "Your 12 or 24 words", -24.0);
        type_into(&*app, &el, GOOD_WORDS);
        pump_until(&vm, |v| v.onboarding_restore().words_ok());
    });
    handle.stop();
}

/// A press without words: the words box gets the focus, and its counter line
/// (the words' error) is in view above the footer.
#[test]
fn restore_without_words_takes_the_focus_to_the_words_box() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingRestore, 480.0, 360.0);
    let box_ = |label: &str| ui_focus::control(&*app, label);
    type_into(&*app, &box_("Wallet name"), "Test wallet");
    type_into(&*app, &box_("Vault password"), PASSWORD);
    type_into(&*app, &box_("Repeat the password"), PASSWORD);
    ui_focus::pump();
    click(&*app, &box_("Restore wallet"));
    ui_focus::pump();
    ui_focus::pump();
    let words = "Your 12 or 24 words";
    assert_eq!(ui_focus::focused_box(&app).as_deref(), Some(words));
    let bx = |id: &str| {
        let id = format!("OnboardingRestoreScreen::{id}");
        let e = ElementHandle::find_by_element_id(&*app, &id).next();
        ui_focus::Bx::of(&e.expect("the element renders"))
    };
    let view = bx("steps-scroll");
    for id in ["words-field", "counter-row"] {
        assert!(view.holds(&bx(id)), "{id} {:?} in {view:?}", bx(id));
    }
}

// ── P6-X136: the new-user run findings ─────────────────────────────────────

/// A bad word list makes the WORDS BOX itself red: while the counter line
/// says it in red, the box's border carries the danger colour too.
#[test]
fn restore_bad_words_make_the_words_box_red() {
    init_no_event_loop();
    let dir = temp_dir("ui-x136-restore-red");
    let servers = vec!["127.0.0.1:50001".to_string(), "127.0.0.1:50002".to_string()];
    let (core, driver) = LiveDriver::start(
        cfg(dir, servers, false),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let _stop_guard = StopOnDrop::new(&handle);
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingRestore,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    ui_focus::pump();
    let words = ElementHandle::find_by_accessible_label(app.as_ref(), "Your 12 or 24 words")
        .next()
        .expect("the words field");
    // Twelve words none of which is in the BIP39 list: the first unknown
    // word flags the box as soon as the phrase holds the selected count.
    words.set_accessible_value("zzz zzz zzz zzz zzz zzz zzz zzz zzz zzz zzz zzz");
    // The `changed value` handler (→ `words-edited` → a debounced
    // `check_words`) runs on the next evaluation pass, so flush first.
    flush();
    pump_until(&vm, |v| !v.onboarding_restore().word_error().is_empty());
    ui_focus::pump();
    let g = app.global::<rl_gui::OnboardingRestore>();
    assert!(
        !g.get_word_error().is_empty(),
        "the counter line is an error"
    );
    let border = app.get_restore_words_border();
    let danger = app.global::<rl_gui::Theme>().get_danger();
    assert_eq!(border, danger, "the words box border is the danger colour");
    handle.stop();
}

/// The month rows visible while the birthday list is open (the mode cards'
/// two radios are not months, so the search is by the month labels).
fn month_rows(app: &Rc<rl_gui::App>) -> Vec<ElementHandle> {
    let months = app.global::<rl_gui::OnboardingRestore>().get_months();
    let mut rows = Vec::new();
    for i in 0..months.row_count() {
        let Some(m) = months.row_data(i) else {
            continue;
        };
        let name = m.to_string();
        let el = ElementHandle::find_by_accessible_label(app.as_ref(), &name).find(|e| {
            e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::RadioButton)
        });
        if let Some(row) = el {
            rows.push(row);
        }
    }
    rows
}

/// The month list is up to 9 rows high (it was 3 — a stray box) and stays
/// centred: at 1024x700 all nine rows show, and at 480x360 the list stays
/// inside the window.
#[test]
fn month_list_is_nine_rows_and_stays_inside_the_window() {
    let open = |app: &Rc<rl_gui::App>| {
        let sel =
            ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::bday-sel")
                .next()
                .expect("the birthday select");
        sel.mock_single_click(PointerEventButton::Left);
        ui_focus::pump();
    };

    // One app for both sizes: the Slint testing platform inits once per process
    // (a second `app_at` re-inits it and panics), so the same window is resized
    // between the two scenarios.
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingRestore, 1024.0, 700.0);
    ui_focus::pump();
    // 1024x700: the list shows nine rows.
    open(&app);
    let rows = month_rows(&app);
    assert_eq!(rows.len(), 9, "nine rows show at 1024x700");
    // Pick the first row ("I don't know" — the default pick) to close the
    // popup before resizing.
    rows[0].mock_single_click(PointerEventButton::Left);
    ui_focus::pump();

    // 480x360: resize the SAME app; the list stays inside the window (the form
    // overflows the small window, so wheel-scroll the birthday row into view
    // first — the select shows the chosen month, default index 0 "I don't know").
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    ui_focus::pump();
    ui_focus::wheel_to(
        &app,
        "OnboardingRestoreScreen::steps-scroll",
        "I don't know",
        -24.0,
    );
    open(&app);
    let rows = month_rows(&app);
    assert!(!rows.is_empty(), "the list opened at 480x360");
    for row in &rows {
        let p = row.absolute_position();
        let s = row.size();
        assert!(
            p.x >= 0.0 && p.y >= 0.0 && p.x + s.width <= 480.0 && p.y + s.height <= 360.0,
            "row ({}, {}) {}x{} stays inside the 480x360 window",
            p.x,
            p.y,
            s.width,
            s.height
        );
    }
}

// ── P6-X164: the form's Cancel ─────────────────────────────────────────────

fn click_footer_cancel(app: &Rc<rl_gui::App>) {
    let cancel =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingRestoreScreen::footer-cancel")
            .next()
            .expect("the footer Cancel button");
    cancel.mock_single_click(PointerEventButton::Left);
    flush();
}

/// The form's Cancel goes back to Welcome and the typed fields go with it.
/// Before P6-X164 it did nothing on the form (only the restoring step's
/// Cancel was wired), so a user who opened Restore had to restart the app.
#[test]
fn restore_form_cancel_returns_to_welcome_and_clears_the_fields() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::OnboardingWelcome,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    // Welcome -> Restore by a real click (click-rule 2: no vm.navigate).
    ElementHandle::find_by_accessible_label(app.as_ref(), "Seed word restore")
        .next()
        .expect("the Seed word restore button")
        .mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestore.discriminant()
    );
    let field = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    field("Wallet name").set_accessible_value("main");
    field("Vault password").set_accessible_value(PASSWORD);
    field("Repeat the password").set_accessible_value(PASSWORD);
    field("Your 12 or 24 words").set_accessible_value(GOOD_WORDS);
    flush();
    click_footer_cancel(&app);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingWelcome.discriminant(),
        "Cancel left the form for Welcome"
    );
    let g = app.global::<rl_gui::OnboardingRestore>();
    assert_eq!(g.get_name().as_str(), "", "the name is cleared");
    assert_eq!(g.get_password().as_str(), "", "the password is cleared");
    assert_eq!(
        g.get_confirm_password().as_str(),
        "",
        "the repeat field is cleared"
    );
    assert_eq!(g.get_words().as_str(), "", "the words are cleared");
}

/// A form opened at the root (no Welcome behind it, as a cold start into
/// Restore) still has a way out: Cancel lands on Welcome.
#[test]
fn restore_form_cancel_at_the_root_lands_on_welcome() {
    let (app, _vm) = note_app();
    flush();
    click_footer_cancel(&app);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingWelcome.discriminant(),
        "Cancel left the form for Welcome"
    );
}
