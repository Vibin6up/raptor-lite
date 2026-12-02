//! Onboarding import + services screen UI test (P5-A2-3 decisions 1–3) —
//! the full flow against a real `Core` on fresh regtest data dirs,
//! node-less (both `restore_wallet` and `settings` are vault-side
//! operations, same shape as tests/ui_onboarding_restore.rs):
//!
//!   (a) the services screen BEFORE a wallet exists  → `Core::settings`
//!       fails with `NoWallet` (Fable 046), the error line shows, and a
//!       pre-wallet "Done" does nothing (nothing to save)
//!   (b) the source mapping                       → each of the three
//!       sources builds the right `RestoreSource` (dump file / WIF / xpub)
//!   (c) a malformed WIF                           → the error reaches the
//!       form (the plain import sentence, P6-V29a)
//!   (d) a malformed xpub                          → the error reaches the
//!       form (not a parseable extended public key)
//!   (e) a valid dumpwallet file                   → the wallet is created
//!       in Core, the route goes to the SERVICES screen (decision 2), and
//!       every typed field (incl. the password) clears
//!   (f) the services screen WITH a wallet         → the auto-load lands
//!       (the retries from (a) light it up), a toggle round-trips through
//!       `Core::set_settings` and `Done` routes Home
//!
//! ONE flow test: a process handles one `Core` (the runtime slot is global)
//! and v0 holds one wallet per data dir — the malformed attempts therefore
//! run before the one successful import. The geometry tests below build
//! their own apps and touch no `Core`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, press_key, type_into};
use crate::ui_focus;
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CoreConfig, RestoreSource, SyncPhase, SyncProgress};
use rl_core::driver::LiveDriver;
use rl_core::spv::FastRestoreStatus;
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::UiFlush;
use rl_gui::vm::file_dialog::{NO_DIALOG, ScriptedDialog};
use rl_gui::vm::onboarding_import::{OnboardingImportVm, Source, Step};
use rl_gui::vm::onboarding_restore::{Mode, ScanContext};
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton};

/// The vault password for this test's wallet (a test constant, never
/// printed — closed lane: the assertion messages below never repeat it
/// either).
const PASSWORD: &str = "Gu7$hYp2!kMz";

/// Not base58check-valid → Core rejects it on the WIF path.
const BAD_WIF: &str = "definitely-not-a-wif";

/// Not base58check-valid → Core rejects it on the xpub path.
const BAD_XPUB: &str = "tpub-not-base58!!";

/// A regtest P2PKH address (from the published vectors) pasted where a WIF key
/// is expected: a valid base58check of the wrong length, so Core decodes it
/// through the WIF path and its typed error names the line.
const PASTED_ADDR: &str = "yLMQFeatLD6TbHJW7v7yvsHigPwMLvx6Gc";

// ── Published regtest test vectors (test-vectors/keys/regtest_derivation.
//    json) — the only key material this test uses (closed lane). ────────
const MNEMONIC_RT24: &str = "letter advice cage absurd amount doctor acoustic avoid letter advice \
                             cage absurd amount doctor acoustic avoid letter advice cage absurd \
                             amount doctor acoustic bless";
const HD_SEED: &str = "848bbe19cad445e46f35fd3d1a89463583ac2b60b5eb4cfcf955731775a5d9e17a81a71613fed83f1ae27b408478fdec2bbc75b5161d1937aa7cdf4ad686ef5f";
const XPRV_MASTER: &str = "tprv8ZgxMBicQKsPeXXuG5CcUJUZVh5Job2CUhj4N2ymjPfJtMEQcC1nLmWuSnz1f6NGosH9wMa2o7Uocw1Wdmhnv4VQdW5N2u7zqbJvkWjJYmP";
const XPUB_MASTER: &str = "tpubD6NzVbkrYhZ4XzZh9isCsi8g4ibExvD741KqeZ259fThiqVBEaqNXG8mctMKZ2iGSDi8c5KamcAogBkbKi9JQxLjjjbFrBJDXfVuzYhQDiu";
/// A regtest WIF line from the same vectors (WIF + timestamp + label + the
/// line's `# addr=` — the parser cross-checks the address against the key).
const WIF_LINE: &str = "cR3XHCh9BeyBZdqNKr6E8MGxfCMNxsWt77nQ7G2caCx8BEbcjZvo 2026-10-29T03:05:27Z label=OldKey # addr=yLMQFeatLD6TbHJW7v7yvsHigPwMLvx6Gc";

/// Build a minimal dumpwallet file in `dir` (the shape Core's own importer
/// fixture uses: header, HD section, counters, one WIF line, end marker).
fn dump_file(dir: &Path) -> PathBuf {
    let p = dir.join("dumpwallet.txt");
    let content = format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T16:15:19Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\
         \n\
         # mnemonic: {m}\n\
         # mnemonic passphrase: \n\
         \n\
         # HD seed: {seed}\n\
         \n\
         # extended private masterkey: {xprv}\n\
         # extended public masterkey: {xpub}\n\
         \n\
         # external chain counter: 1005\n\
         # internal chain counter: 1004\n\
         \n\
         {wifline}\n\
         \n\
         # End of dump\n",
        m = MNEMONIC_RT24,
        seed = HD_SEED,
        xprv = XPRV_MASTER,
        xpub = XPUB_MASTER,
        wifline = WIF_LINE,
    );
    std::fs::write(&p, content).expect("the dump file writes");
    p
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

fn cfg(data_dir: PathBuf) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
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
/// next evaluation (P5-A2-1).
fn flush() {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
}

#[test]
fn import_flow_no_wallet_sources_dump_settings_roundtrip() {
    init_no_event_loop();

    // 1. A real Core on a fresh regtest dir, node-less (fake endpoint:
    //    regtest has no embedded seeds — nothing dials it).
    let dir = temp_dir("ui-import1");
    let dumpdir = temp_dir("ui-import-dump");
    let dump = dump_file(&dumpdir);
    let (core, driver) = LiveDriver::start(
        cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);

    // 2. The app + VM start ON the services screen (decision 2: the screen
    //    comes after create/restore/import — and can be reached before a
    //    wallet exists, which is exactly Fable 046's case). Auto-lock
    //    effectively off for the test.
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // The import form is ~768 logical px tall; in the default test window
    // (480x693) the "Import wallet" button sits below the Flickable's fold,
    // where the testing backend reports it as clipped. Give the window room
    // for the whole form so every element in the flow stays reachable
    // without scrolling (the 480x360 shot verifies the scrolled layout).
    // P6-X63b: the Private / Fast cards made the form taller (900 → 1100).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 1100.0,
        }));
    for _ in 0..10 {
        flush();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingServices,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingServices.discriminant()
    );
    let gs = || app.global::<rl_gui::OnboardingServices>();
    let gi = || app.global::<rl_gui::OnboardingImport>();

    // 3. (a) No wallet yet: the auto-load fires from every pump and fails
    //    with `NoWallet` (Fable 046) — the error line points back at the
    //    onboarding flows and the retry continues.
    pump_until(&vm, |v| {
        v.onboarding_services().load_state() == LoadState::Error
    });
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            v.onboarding_services().error(),
            "no wallet yet — create, restore or import one first"
        );
    }
    assert_eq!(gs().get_load_state(), 2, "the error state shows");
    // A pre-wallet "Done" has nothing to save: the error line stays and
    // the route does not move.
    let done = ElementHandle::find_by_accessible_label(app.as_ref(), "Done")
        .next()
        .expect("the Done button");
    done.mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.onboarding_services().saved());
        assert!(!v.onboarding_services().save_in_flight());
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingServices.discriminant(),
        "a pre-wallet Done does not route Home"
    );

    // 4. (b) The source mapping: each of the three picks builds the right
    //    `RestoreSource` (fresh VM per kind — a submit moves to Importing).
    {
        let mut ivm = OnboardingImportVm::new();
        ivm.source_selected(0);
        let req = ivm
            .begin_import("n", PASSWORD, PASSWORD, "/tmp/dump.txt", "", "", "")
            .expect("the dump form is ready");
        assert!(
            matches!(&req.source, RestoreSource::DumpFile(p) if p == Path::new("/tmp/dump.txt")),
            "dump file → RestoreSource::DumpFile"
        );
        let mut ivm = OnboardingImportVm::new();
        ivm.source_selected(1);
        let req = ivm
            .begin_import("n", PASSWORD, PASSWORD, "", "k-some-wif", "", "")
            .expect("the WIF form is ready");
        assert!(
            matches!(&req.source, RestoreSource::Wif(w) if w == "k-some-wif"),
            "WIF → RestoreSource::Wif"
        );
        let mut ivm = OnboardingImportVm::new();
        ivm.source_selected(2);
        let req = ivm
            .begin_import("n", PASSWORD, PASSWORD, "", "", "tpub-some-xpub", "")
            .expect("the xpub form is ready");
        assert!(
            matches!(&req.source, RestoreSource::Xpub(x) if x == "tpub-some-xpub"),
            "xpub → RestoreSource::Xpub"
        );
    }

    // 5. On to the import screen — P6-X165's UI path: the welcome screen's
    //    "Import a Key or Wallet" button opens the chooser, whose row opens
    //    the form (the route the wallet-less install offers).
    {
        let mut v = vm.lock().expect("vm lock");
        v.navigate(Screen::OnboardingWelcome);
    }
    press_btn(&app, "Import a Key or Wallet");
    choose_row(&app, 0);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant()
    );
    assert_eq!(gi().get_step(), 0, "the form shows first");

    // P6-X63b (the owner, 11-27): the import screen carries the restore
    // screen's Private / Fast cards (the shared component), Fast
    // preselected; a click moves the mark and reaches the VM.
    let mode_card = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .find(|e| {
                e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::RadioButton)
            })
            .unwrap_or_else(|| panic!("the {label} card"))
    };
    let note_text = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
            .accessible_value()
            .map(|s| s.to_string())
    };
    assert_eq!(gi().get_mode_sel(), 1, "Fast is preselected");
    assert_eq!(mode_card("Fast").accessible_checked(), Some(true));
    assert_eq!(mode_card("Private").accessible_checked(), Some(false));
    assert_eq!(
        note_text("Fast mode privacy note").as_deref(),
        Some(
            "Asks Electrum servers, which see your IP address and the addresses you ask about (a VPN hides your IP)."
        )
    );
    assert_eq!(
        note_text("Private mode note").as_deref(),
        Some("Raptoreum peers only. A key or wallet with a long history can take an hour or more.")
    );
    mode_card("Private").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(gi().get_mode_sel(), 0, "the Private click");
    assert_eq!(mode_card("Private").accessible_checked(), Some(true));
    assert_eq!(mode_card("Fast").accessible_checked(), Some(false));
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_import().mode(), Mode::Private);
    }
    mode_card("Fast").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(gi().get_mode_sel(), 1, "the Fast click");
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_import().mode(), Mode::Fast);
    }

    // P6-X165: the source rows left the form — a source change now goes
    // through the chooser (Cancel pops back, the row reopens the form on
    // that source). Navigation recreates the screen's instance, so every
    // step looks its fields up fresh.
    let pick_row = |source: i32| {
        press_btn(&app, "Cancel");
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingImportChoose.discriminant(),
            "Cancel came back to the chooser"
        );
        choose_row(&app, source);
    };
    let field = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    let fill_import_form = || {
        field("Wallet name").set_accessible_value("import-test");
        field("Vault password").set_accessible_value(PASSWORD);
        field("Repeat the password").set_accessible_value(PASSWORD);
    };

    // 6. (c) A malformed WIF is caught BEFORE anything is cleared (P6-X135):
    //    Core's own parser judges it where import-requested is wired — the
    //    form stays on the form step, the password and the key stay as typed,
    //    and the field gets the same sentence a failed import shows.
    pick_row(1);
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_import().source_sel().discriminant(), 1);
    }
    field("WIF private key").set_accessible_value(BAD_WIF);
    fill_import_form();
    flush();
    field("Import wallet").mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            v.onboarding_import().step(),
            Step::Form,
            "the wrong key is caught before anything is cleared"
        );
        assert!(
            !v.onboarding_import().import_in_flight(),
            "nothing was sent"
        );
        assert!(!v.onboarding_import().created());
        assert_eq!(
            v.onboarding_import().source_error(),
            "That private key can't be read. Paste it again, complete and without changes",
            "the malformed WIF gets the private-key sentence in its field (P6-X127)"
        );
        assert_eq!(
            v.onboarding_import().error(),
            "",
            "the bar line stays quiet"
        );
        assert_eq!(
            gi().get_password().as_str(),
            PASSWORD,
            "the typed password stays as typed (nothing is cleared)"
        );
        assert_eq!(
            gi().get_wif().as_str(),
            BAD_WIF,
            "the key stays as typed (nothing is cleared)"
        );
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant(),
        "a wrong key does not route on"
    );

    // (c') An ADDRESS pasted as the WIF key: judged by the same parser at
    //    the pre-check — the private-key sentence lands in the field, never
    //    the raw address (P6-X127 / P6-X135).
    pick_row(1);
    field("WIF private key").set_accessible_value(PASTED_ADDR);
    // The re-entry through the chooser wiped the form's secrets (P6-X165),
    // so the password pair goes in again (as in (c)).
    fill_import_form();
    flush();
    field("Import wallet").mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.onboarding_import().created());
        assert_eq!(
            v.onboarding_import().source_error(),
            "That private key can't be read. Paste it again, complete and without changes",
            "an address pasted as the key shows the private-key sentence (P6-X127)"
        );
        assert_eq!(v.onboarding_import().error(), "");
    }

    // 7. (d) A malformed xpub: the same pre-check shape — the extended-key
    //    sentence lands in the field before anything is cleared.
    pick_row(2);
    field("Account xpub (watch-only)").set_accessible_value(BAD_XPUB);
    field("Vault password").set_accessible_value(PASSWORD);
    field("Repeat the password").set_accessible_value(PASSWORD);
    flush();
    field("Import wallet").mock_single_click(PointerEventButton::Left);
    {
        let v = vm.lock().expect("vm lock");
        assert!(!v.onboarding_import().created());
        assert_eq!(
            v.onboarding_import().source_error(),
            "That extended key can't be read. Paste it again, complete and without changes",
            "the malformed xpub gets the extended-key sentence in its field (P6-X127)"
        );
        assert_eq!(v.onboarding_import().error(), "");
        assert_eq!(
            gi().get_password().as_str(),
            PASSWORD,
            "the typed password stays as typed (nothing is cleared)"
        );
    }

    // 8. (e) The valid dumpwallet file: the wallet is created in Core and
    //    the route goes to the SERVICES screen (decision 2). P6-X63b: picked
    //    Private through its card — P2P only, the wallet is created in place
    //    (no restart: it lands in this Core's data dir).
    mode_card("Private").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(gi().get_mode_sel(), 0);
    pick_row(0);
    // P6-X165: the typed field is gone — the file comes from the Open
    // dialog, whose answer writes the global the VM reads (the P6-X145
    // path).
    let dialog = fake_dialog(&vm);
    dialog.answer(Some(dump.clone()));
    press_btn(&app, "Choose dump file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());
    field("Vault password").set_accessible_value(PASSWORD);
    field("Repeat the password").set_accessible_value(PASSWORD);
    flush();
    field("Import wallet").mock_single_click(PointerEventButton::Left);
    assert_eq!(
        gi().get_step(),
        1,
        "the dump submit moves to the importing step"
    );
    pump_until(&vm, |v| v.onboarding_import().created());
    {
        let v = vm.lock().expect("vm lock");
        assert!(v.onboarding_import().created());
        assert!(!v.onboarding_import().import_in_flight());
        // P5-FX-004b parity with the restore flow: the import screen stays
        // up through the first scan (progress line + Cancel), and the route
        // reaches services when the scan settles. Node-less the scan never
        // settles, so the import itself lands (wallet file in dir) while the
        // screen stays on the Importing step.
        assert_eq!(
            v.route(),
            Screen::OnboardingImport,
            "the screen stays up while the first scan runs (P5-FX-004b parity)"
        );
        assert_eq!(
            v.onboarding_import().step(),
            Step::Importing,
            "the importing step shows the progress line"
        );
        assert!(
            !v.onboarding_import().progress().is_empty(),
            "the progress placeholder before the first Sync lands"
        );
        assert_eq!(
            gi().get_progress().as_str(),
            v.onboarding_import().progress(),
            "the import result wrote the screen"
        );
    }
    // P6-X60: the stuck screen ("Importing… starting" for the whole
    // import). Core's `Sync` lines reach the VM through the pump's flush,
    // and the shown screen must follow them: before, `handle_flush`
    // updated the VM but nothing wrote the screen's global between two
    // results, so the first scan never showed a number.
    let feed = |sync: SyncProgress| {
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            sync: Some(sync),
            ..Default::default()
        });
        flush();
    };
    let quiet = SyncProgress {
        phase: SyncPhase::Headers,
        height: 0,
        target_height: 0,
        peers: 2,
        eta_secs: None,
        last_error: None,
        next_retry_secs: None,
        uncovered_below: None,
    };
    feed(quiet.clone());
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            gi().get_progress().as_str(),
            v.onboarding_import().progress(),
            "the screen follows the headers line"
        );
    }
    let shown = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
            .accessible_value()
            .map(|s| s.to_string())
    };
    assert_eq!(
        shown("Import progress").as_deref(),
        Some("Downloading headers")
    );
    // P6-X63b: the steps list (Private: no Electrum step). P6-X118: the scan
    // and what follows are Home's, and there is one bar.
    let gone = |label: &str| {
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .next()
                .is_none(),
            "{label:?} is not on the import screen"
        );
    };
    assert_eq!(shown("Connect to the network").as_deref(), Some("done"));
    assert_eq!(shown("Download block headers").as_deref(), Some("now"));
    for label in [
        "Ask the Electrum servers",
        "Scan blocks for this wallet",
        "Finish up",
        "Total progress",
        "Total progress bar",
        "Fallback note",
        "Import progress bar",
        "ETA line",
    ] {
        gone(label);
    }
    feed(SyncProgress {
        height: 1_400_000,
        target_height: 1_475_836,
        peers: 3,
        ..quiet.clone()
    });
    assert_eq!(
        shown("Blocks line").as_deref(),
        Some("Block 1,400,000 of 1,475,836")
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Import progress bar")
            .next()
            .is_some(),
        "the bar shows once the target is known"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "ETA line")
            .next()
            .is_none(),
        "no line until there is an estimate"
    );
    assert_eq!(shown("Peers line").as_deref(), Some("3 peers"));
    assert_eq!(
        shown("Close window note").as_deref(),
        Some(
            "Try not to close Raptor Lite while it imports. If you do, the import picks up where it left off."
        )
    );
    // Core's scan lines from before the scan runs end nothing.
    let scan = |height| SyncProgress {
        phase: SyncPhase::Scanning,
        height,
        target_height: 1_475_836,
        peers: 3,
        eta_secs: Some(3_000),
        ..quiet.clone()
    };
    for height in [0, 1_000_000] {
        feed(scan(height));
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingImport.discriminant(),
            "a scan line at {height}"
        );
        assert_eq!(shown("Download block headers").as_deref(), Some("now"));
        gone("ETA line");
    }
    ElementHandle::find_by_accessible_label(app.as_ref(), "Cancel")
        .next()
        .expect("Cancel is there until the scan begins");
    assert!(
        dir.join("regtest")
            .join("wallets")
            .join("import-test.sqlite")
            .exists(),
        "Core created the wallet file"
    );
    assert_eq!(
        gi().get_password().as_str(),
        "",
        "no password left in the fields"
    );
    assert_eq!(
        gi().get_confirm_password().as_str(),
        "",
        "the confirm field clears too"
    );
    assert_eq!(
        gi().get_dump_path().as_str(),
        "",
        "the dump path clears on success"
    );
    assert_eq!(
        gi().get_wif().as_str(),
        "",
        "the WIF field clears on success (it is a private key)"
    );
    assert_eq!(
        gi().get_xpub().as_str(),
        "",
        "the xpub field clears on success"
    );

    // P6-X118: the block scan begins: the screen is over, by the route a
    // finished import takes. The wallet is there, so what belongs to it has
    // happened, once.
    assert!(!vm.lock().expect("vm lock").is_unlocked());
    feed(scan(1_004_000));
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.route(), Screen::OnboardingServices);
        assert_eq!(v.onboarding_import().step(), Step::Done);
        assert!(v.is_unlocked(), "the wallet's lock state is Core's");
    }
    // The scan goes on behind the services screen.
    feed(scan(1_008_000));

    // 9. (f) The services screen with a wallet: the retrying auto-load
    //    lands now (the wallet exists), and a toggle round-trips through
    //    `Core::set_settings` — Done routes Home once the save lands.
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingServices.discriminant(),
        "the import goes on to the services screen"
    );
    let notice = |vm: &Rc<Mutex<AppVm>>| {
        flush();
        vm.lock().expect("vm lock").home().scan_notice_shown()
    };
    assert!(!notice(&vm), "the notice waits for Home");
    pump_until(&vm, |v| {
        v.onboarding_services().load_state() == LoadState::Loaded
    });
    {
        let v = vm.lock().expect("vm lock");
        assert!(v.onboarding_services().error().is_empty());
        assert!(v.onboarding_services().fiat_price(), "the default lands");
    }
    assert_eq!(gs().get_load_state(), 1, "the loaded state shows");
    // The row's title Text carries the same "Show RTM prices" accessible
    // label as the toggle's TouchArea, so a label match lands on the inert
    // Text first — address the toggle by its element id.
    ElementHandle::find_by_element_id(app.as_ref(), "OnboardingServicesScreen::price-toggle")
        .next()
        .expect("the price toggle")
        .mock_single_click(PointerEventButton::Left);
    flush();
    pump_until(&vm, |v| !v.onboarding_services().fiat_price());
    assert!(!gs().get_fiat_price(), "the toggle state reflects the flip");
    let done2 = ElementHandle::find_by_accessible_label(app.as_ref(), "Done")
        .next()
        .expect("the Done button");
    done2.mock_single_click(PointerEventButton::Left);
    pump_until(&vm, |v| v.onboarding_services().saved());
    assert_eq!(
        app.get_route_mirror(),
        Screen::Home.discriminant(),
        "the save lands and Done routes Home"
    );

    // P6-X118: more than 20,000 blocks to go: the notice, once, over Home.
    let labelled = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .is_some()
    };
    flush();
    assert!(notice(&vm));
    assert!(labelled("Scanning the blockchain"));
    assert!(labelled(
        "The headers are in. Your coins appear while the wallet scans the blocks. You can look around and change settings meanwhile. Sending, minting and consolidating stay off until the scan is done."
    ));
    assert!(app.get_scan_notice_ok_focused(), "OK takes the keyboard");
    crate::support::input::press_key(app.as_ref(), slint::platform::Key::Return);
    flush();
    assert!(!notice(&vm) && !labelled("Scanning the blockchain"));
    // The scan goes on and ends: no second end of the import.
    for height in [1_012_000, 1_475_836] {
        feed(scan(height));
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.route(), Screen::Home, "{height}");
        assert!(!v.home().scan_notice_shown());
        assert_eq!(v.onboarding_import().step(), Step::Done);
    }

    // The round-trip: read the persisted settings back through Core — the
    // flip survived the save (a direct call with its own result channel;
    // the auto-load stopped once the route left the services screen).
    let (rtx, rrx) =
        std::sync::mpsc::channel::<Result<rl_core::api::Settings, rl_core::api::CoreError>>();
    {
        let h = handle.clone();
        h.call(
            move |core, rt| rt.block_on(core.settings()),
            move |res| {
                // The call callback carries a nested result (transport,
                // then API) — flatten like the VM does.
                let inner = match res {
                    Ok(inner) => inner,
                    Err(e) => Err(e),
                };
                let _ = rtx.send(inner);
            },
        );
    }
    let persisted = rrx
        .recv_timeout(Duration::from_secs(30))
        .expect("the settings read returns")
        .expect("settings load succeeds");
    assert!(
        !persisted.services.fiat_price,
        "the save round-tripped through settings"
    );
    assert!(
        persisted.services.update_check,
        "the untouched toggle keeps its default"
    );

    pump_until(&vm, |_| true); // drain any remaining results
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dumpdir);
}

// ── P5-V-F5 (F7): the hidden source fields take no space ───────────────────
//
// The three source fields were hidden with `visible:` only; Slint 1.18.1
// keeps a hidden element's layout slot, so two phantom KitField rows (~96 px
// each) sat between the picked field and "Import wallet", pushing the button
// below the fold at 1024×700. They now collapse to 0 height when unpicked,
// so the gap between the picked field (and, for xpub, the watch-only caveat
// line) and the button is one layout spacing (s3 = 12 px) — and the default
// (dump) form fits the button above the fold.

/// The app on the import form at 1024×700 with `source` picked through the
/// chooser's row click (P6-X165: the rows left the form — the chooser page
/// is the form's entrance; source 0 needs no row, the form opens on it).
/// Node-less: the VM has no `Core` handle.
fn import_form_at(source: i32) -> Rc<rl_gui::App> {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        if source == 0 {
            Screen::OnboardingImport
        } else {
            Screen::OnboardingImportChoose
        },
    )));
    {
        vm.lock().expect("vm lock").start();
    }
    vm::wire(&app, &vm);
    for _ in 0..10 {
        flush();
    }
    if source != 0 {
        // The row's `clicked` fires `source-selected(n)`; the wiring runs
        // `import_selected`, exactly the UI path.
        choose_row(&app, source);
    }
    app
}

/// P6-X165: the chooser's row for `source` (its title is the accessible
/// label), scrolled into view first where it sits below the fold.
fn choose_row(app: &Rc<rl_gui::App>, source: i32) {
    let row = match source {
        1 => "WIF",
        2 => "xpub",
        3 => "Core wallet file",
        0 => "Dump file",
        _ => unreachable!(),
    };
    ui_focus::wheel_to(
        app.as_ref(),
        "OnboardingImportChooseScreen::choose-flick",
        row,
        -24.0,
    )
    .mock_single_click(PointerEventButton::Left);
    for _ in 0..10 {
        flush();
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant(),
        "the {row} row opens the form"
    );
}

/// P6-X135: the bar at the bottom of the import form (Cancel + Import
/// wallet) never scrolls — at 1024×700 both buttons are inside the window
/// BEFORE and AFTER the form is scrolled. The source field itself may scroll
/// out of view (that is normal); the bar does not move.
fn assert_compact(app: &Rc<rl_gui::App>, source: i32) {
    let steps =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    let _ = source; // the bar is source-independent; keep the signature
    // the three callers share.
    let bar_buttons_in_window = || {
        for label in ["Cancel", "Import wallet"] {
            let btn = ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .find(|e| e.accessible_role() != Some(AccessibleRole::Text))
                .unwrap_or_else(|| panic!("the {label} button of the import bar"));
            let b = ui_focus::Bx::of(&btn);
            assert!(
                b.y >= 0.0 && b.y + b.h <= 700.0,
                "the {label} button (y {y:.1}, h {h:.1}) is outside the 700 px window before scrolling",
                y = b.y,
                h = b.h
            );
        }
    };
    // Before any scroll: both buttons are inside the window.
    bar_buttons_in_window();
    // Scroll the form down hard (as far as it goes) and re-check: the bar
    // never moved, the fields scrolled above it.
    for _ in 0..40 {
        steps.scroll(0.0, -24.0);
        flush();
    }
    bar_buttons_in_window();
}

#[test]
fn import_form_compact_dump_source() {
    assert_compact(&import_form_at(0), 0);
}

#[test]
fn import_form_compact_wif_source() {
    assert_compact(&import_form_at(1), 1);
}

#[test]
fn import_form_compact_xpub_source() {
    assert_compact(&import_form_at(2), 2);
}

/// P5-FX-014 (Fable 014): the WIF field is a password input by default
/// (`password` on the field, masked) and the "Show WIF" toggle reveals it —
/// and hides it again. Node-less: only the reveal flag and the field's
/// mask state matter.
#[test]
fn wif_field_masked_by_default_and_the_toggle_reveals_it() {
    let app = import_form_at(1); // the WIF source: the WIF field shows
    // P6-X135: the fixed bar owns the window bottom, so at 700 px the WIF
    // field sits below the fold; grow the window until the whole form is
    // visible (the P5-A2-3 pattern) before addressing the field's toggle.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..8 {
        flush();
    }

    // Masked by default: the reveal flag is false → `password: true`.
    assert!(
        !app.global::<rl_gui::OnboardingImport>().get_wif_revealed(),
        "the WIF field is masked by default"
    );

    // The "Show WIF" toggle reveals it (the UI path: a click on the label).
    ElementHandle::find_by_accessible_label(app.as_ref(), "Toggle WIF visibility")
        .next()
        .expect("the WIF reveal toggle")
        .mock_single_click(PointerEventButton::Left);
    for _ in 0..10 {
        flush();
    }
    assert!(
        app.global::<rl_gui::OnboardingImport>().get_wif_revealed(),
        "the toggle reveals the WIF"
    );

    // …and hides it again (the label now reads "Hide WIF").
    ElementHandle::find_by_accessible_label(app.as_ref(), "Toggle WIF visibility")
        .next()
        .expect("the WIF reveal toggle (revealed)")
        .mock_single_click(PointerEventButton::Left);
    for _ in 0..10 {
        flush();
    }
    assert!(
        !app.global::<rl_gui::OnboardingImport>().get_wif_revealed(),
        "the toggle hides the WIF again"
    );
}

// ── P5-FX-021: the import's restore warnings on the services screen ────────

/// The app on OnboardingServices at 1024×700, node-less (no `Core` handle):
/// the services screen renders its warnings block independent of the
/// (unreached) settings auto-load, so the block can be asserted without a node.
fn services_screen_at() -> Rc<rl_gui::App> {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingServices,
    )));
    {
        vm.lock().expect("vm lock").start();
    }
    vm::wire(&app, &vm);
    for _ in 0..10 {
        flush();
    }
    app
}

/// A dump import that held P2SH / multisig funds returns Core's warnings; the
/// services screen shows EACH line (P5-FX-021) — a user whose dump left part
/// of the wallet behind must be told, one line per warning.
#[test]
fn import_result_with_two_warnings_shows_both_lines() {
    let app = services_screen_at();
    // The VM sets the array and its emptiness flag together (mod.rs syncs both
    // from the same warnings); the test mirrors that.
    let svc = app.global::<rl_gui::OnboardingServices>();
    svc.set_import_warnings(slint::ModelRc::from([
        slint::SharedString::from("account 1 missing from the dump"),
        slint::SharedString::from("2 P2SH scripts not restored (v0 has no P2SH)"),
    ]));
    svc.set_has_import_warnings(true);
    for _ in 0..10 {
        flush();
    }
    // P6-X105: the four service cards make the list a little taller than the
    // 1024×700 design viewport, so the import-warnings card (the last block,
    // just above Done) sits partly below the fold. Give the window enough height
    // to show every warning line (the design-size scroll itself is the fit test's
    // job), then check each warning gets its own line.
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 840.0,
        }));
    for _ in 0..10 {
        flush();
    }
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Import warnings heading")
            .next()
            .is_some(),
        "the warnings heading shows"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "import warning 1: account 1 missing from the dump"
        )
        .next()
        .is_some(),
        "the first warning line shows"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "import warning 2: 2 P2SH scripts not restored (v0 has no P2SH)"
        )
        .next()
        .is_some(),
        "the second warning line shows"
    );
}

/// A clean import (no warnings) takes no space: the block is absent.
#[test]
fn clean_import_shows_no_warning_block() {
    let app = services_screen_at();
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Import warnings heading")
            .next()
            .is_none(),
        "no warnings heading on a clean import"
    );
}

/// P6-X151: the Outbound services screen's `Done` button is on screen at every
/// size, below the cards' scroll viewport, with and without an import's lines
/// (the owner's test: below the default window's edge, behind a scroll).
#[test]
fn outbound_services_done_button_is_on_screen_at_every_size() {
    fn sizes(lines: usize) {
        init_no_event_loop();
        let app = Rc::new(rl_gui::App::new().expect("app builds"));
        app.show().expect("app shows");
        let vm = Rc::new(Mutex::new(AppVm::new(
            app.clone(),
            None,
            Duration::ZERO,
            Screen::OnboardingServices,
        )));
        vm::wire(&app, &vm);
        {
            let mut v = vm.lock().expect("vm lock");
            let i = v.onboarding_import_mut();
            i.source_selected(1);
            i.begin_import("imp", PASSWORD, PASSWORD, "", "Kabc", "", "")
                .expect("submit");
            let _ = i.apply_import(Ok(rl_core::api::WalletInfo {
                name: "imp".to_owned(),
                created_at: 0,
                words: None,
                xpub: None,
                warnings: vec!["a line of the import".to_owned(); lines],
            }));
            v.start();
        }
        for (w, h) in [(1024.0, 700.0), (809.0, 700.0), (480.0, 360.0)] {
            app.window()
                .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                    width: w,
                    height: h,
                }));
            for _ in 0..10 {
                flush();
            }
            assert_eq!(
                app.global::<rl_gui::OnboardingServices>()
                    .get_has_import_warnings(),
                lines > 0
            );
            let find = |id: &str| {
                let id = format!("OnboardingServicesScreen::{id}");
                let el = ElementHandle::find_by_element_id(app.as_ref(), &id)
                    .next()
                    .unwrap_or_else(|| panic!("{id}"));
                (el.absolute_position(), el.size())
            };
            let ((view, vs), (done, ds)) = (find("steps-scroll"), find("done-btn"));
            assert!(
                done.y >= view.y + vs.height && done.y + ds.height <= h && done.x + ds.width <= w,
                "{w}x{h}, {lines} lines: Done below the cards ({view:?} {vs:?}, {done:?} {ds:?})"
            );
            assert!(vs.height >= 100.0, "{w}x{h}: room for the cards ({vs:?})");
        }
    }
    for lines in [0, 6] {
        std::thread::spawn(move || sizes(lines))
            .join()
            .expect("the sizes hold");
    }
}

// ── P6-X04 (closing review 123 item 4): Back wipes the pasted key ───────

/// The owner, 11-24: "Wipe typed words on onboarding Back". Leaving the
/// import form with Back (Escape, the same handler) empties the WIF box
/// and masks it again, as it already did for the password boxes.
/// P6-X165: the form is entered through the chooser's WIF row, and Back
/// comes back to the chooser.
#[test]
fn back_wipes_the_pasted_private_key() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    // P6-X135: the fixed bar owns the window bottom, so at the default
    // 700 px the WIF field sits below the fold; the test uses a tall
    // window where the whole form is visible (P5-A2-3 pattern).
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingWelcome,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    // P6-X165: Welcome's "Import a Key or Wallet" button opens the chooser;
    // the WIF row (below) opens the form on its source.
    press_btn(&app, "Import a Key or Wallet");
    for _ in 0..10 {
        flush();
    }
    let find = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    find("WIF").mock_single_click(PointerEventButton::Left);
    for _ in 0..10 {
        flush();
    }
    // Not a key: a public junk string stands in for the pasted WIF.
    find("WIF private key").set_accessible_value(BAD_WIF);
    flush();
    find("Toggle WIF visibility").mock_single_click(PointerEventButton::Left);
    for _ in 0..10 {
        flush();
    }
    let g = || app.global::<rl_gui::OnboardingImport>();
    assert_eq!(g().get_wif().as_str(), BAD_WIF);
    assert!(g().get_wif_revealed());

    // Back.
    app.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
    flush();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "Back left the import form (to the chooser)"
    );
    assert_eq!(g().get_wif().as_str(), "", "the WIF box is wiped");
    assert!(!g().get_wif_revealed(), "the WIF box is masked again");
}

// ── P6-X118: the screen ends when the block scan begins ────────────────────

/// The import screen (no Core) with an import whose wallet exists, in `mode`
/// (0 Private, 1 Fast), and nothing synced yet.
fn importing(mode: i32) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingImport,
    )));
    vm::wire(&app, &vm);
    {
        let mut v = vm.lock().expect("vm lock");
        let i = v.onboarding_import_mut();
        i.mode_selected(mode);
        i.source_selected(1);
        i.begin_import("imp", PASSWORD, PASSWORD, "", "Kabc", "", "")
            .expect("submit");
        let _ = i.apply_import(Ok(rl_core::api::WalletInfo {
            name: "imp".to_owned(),
            created_at: 0,
            words: None,
            xpub: None,
            warnings: Vec::new(),
        }));
        v.start();
    }
    flush();
    (app, vm)
}

fn line(phase: SyncPhase, height: u32, target_height: u32) -> SyncProgress {
    SyncProgress {
        phase,
        height,
        target_height,
        peers: 3,
        eta_secs: None,
        last_error: None,
        next_retry_secs: None,
        uncovered_below: None,
    }
}

fn feed(vm: &Rc<Mutex<AppVm>>, sync: SyncProgress, ctx: ScanContext) {
    let mut v = vm.lock().expect("vm lock");
    v.set_scan_context(Some(ctx));
    v.handle_flush(&UiFlush {
        sync: Some(sync),
        ..Default::default()
    });
    drop(v);
    flush();
}

fn value_of(app: &Rc<rl_gui::App>, label: &str) -> Option<String> {
    ElementHandle::find_by_accessible_label(app.as_ref(), label)
        .next()
        .and_then(|e| e.accessible_value())
        .map(|s| s.to_string())
}

fn fast(status: FastRestoreStatus) -> ScanContext {
    ScanContext {
        fast: Some(status),
        ..ScanContext::default()
    }
}

/// Fast with no server: the plain line shows on the screen, the older headers
/// still come in there, and the scan's begin goes to Home. The line goes on as
/// one note (Core's warning, early or late, is not shown on top of it).
#[test]
fn x118_a_fast_import_that_fell_back_goes_on_to_home() {
    use rl_core::api::CoreWarning;
    use rl_gui::vm::scan_steps::FALLBACK_LINE;
    const TIP: u32 = 1_475_836;
    let (app, vm) = importing(1);
    let start = line(SyncPhase::Scanning, 1_100_000, TIP);
    let gone = fast(FastRestoreStatus::Unreachable);
    feed(
        &vm,
        line(SyncPhase::Headers, TIP, TIP),
        ScanContext::default(),
    );
    feed(&vm, start.clone(), ScanContext::default());
    feed(&vm, start.clone(), fast(FastRestoreStatus::Asking));
    assert_eq!(
        value_of(&app, "Ask the Electrum servers").as_deref(),
        Some("now")
    );
    feed(&vm, start.clone(), gone.clone());
    assert_eq!(
        value_of(&app, "Fallback note").as_deref(),
        Some(FALLBACK_LINE)
    );
    assert_eq!(value_of(&app, "Ask the Electrum servers"), None);
    let mut owed = start.clone();
    owed.uncovered_below = Some(1_300_000);
    feed(&vm, owed.clone(), gone.clone());
    let mut extending = gone.clone();
    extending.extension = Some((50_000, 200_000));
    feed(&vm, owed, extending);
    assert_eq!(
        value_of(&app, "Import progress").as_deref(),
        Some("Downloading older headers")
    );
    assert_eq!(
        value_of(&app, "Download block headers").as_deref(),
        Some("now")
    );
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        Screen::OnboardingImport
    );
    feed(&vm, start, gone.clone());
    let warning = || {
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            warnings: vec![CoreWarning::ElectrumDisagreement(format!(
                "{}: timed out",
                rl_core::spv::ELECTRUM_UNREACHABLE
            ))],
            ..Default::default()
        });
        flush();
    };
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.route(), Screen::OnboardingServices);
        assert!(v.onboarding_import().fell_back_unreachable());
    }
    assert!(app.get_toast_visible());
    assert_eq!(app.get_toast_message(), FALLBACK_LINE, "the line goes on");
    warning();
    vm.lock().expect("vm lock").on_toast_dismissed();
    flush();
    assert!(
        !app.get_toast_visible(),
        "Core's own warning is not said again: {}",
        app.get_toast_message()
    );
}

/// P6-X151 (the owner's test, 12-01: a wallet with 125,753 payments): servers
/// that refuse, are too slow or break off are told on the screen until it ends
/// (a toast was gone after four seconds), then as one note and in Home's scan
/// notice. Servers that disagree stay an error; a Private import says nothing.
#[test]
fn x151_why_a_fast_import_goes_on_without_the_servers_stays_on_screen() {
    use rl_core::api::CoreWarning;
    use rl_core::spv::{
        ELECTRUM_EXCHANGE_FAILED, ELECTRUM_TOO_SLOW, ELECTRUM_UNREACHABLE, HISTORY_TOO_LARGE,
    };
    use rl_gui::vm::fallback_line;
    fn warn(start: &str) -> CoreWarning {
        CoreWarning::ElectrumDisagreement(format!("{start}: it did"))
    }
    fn one(start: &'static str, mode: i32) -> String {
        const TIP: u32 = 1_475_836;
        let want = if mode == 1 {
            fallback_line(&warn(start)).expect(start)
        } else {
            ""
        };
        let (app, vm) = importing(mode);
        let start_line = line(SyncPhase::Scanning, 1, TIP);
        let status = if start == ELECTRUM_UNREACHABLE {
            FastRestoreStatus::Unreachable
        } else {
            FastRestoreStatus::Failed
        };
        feed(&vm, start_line.clone(), fast(FastRestoreStatus::Asking));
        vm.lock().expect("vm lock").handle_flush(&UiFlush {
            warnings: vec![warn(start)],
            ..Default::default()
        });
        flush();
        let mut extending = fast(status);
        extending.extension = Some((50_000, 200_000));
        feed(&vm, start_line, extending);
        assert_eq!(
            value_of(&app, "Fallback note").unwrap_or_default(),
            want,
            "{start}"
        );
        assert!(!app.get_toast_visible(), "it stands on the screen");
        let mut scans = fast(status);
        scans.pass = Some(0);
        feed(&vm, line(SyncPhase::Scanning, 400, TIP), scans.clone());
        {
            let mut v = vm.lock().expect("vm lock");
            assert_eq!(v.route(), Screen::OnboardingServices, "{start}");
            assert_eq!(v.home().scan_notice_lead(), want);
            v.finish_services();
            assert_eq!(v.route(), Screen::Home);
        }
        if mode == 1 {
            assert_eq!(app.get_toast_message(), want, "the line goes on");
        }
        feed(&vm, line(SyncPhase::Scanning, 800, TIP), scans);
        assert!(vm.lock().expect("vm lock").home().scan_notice_shown());
        assert_eq!(app.global::<rl_gui::Home>().get_scan_notice_lead(), want);
        assert_eq!(
            !want.is_empty(),
            ElementHandle::find_by_accessible_label(app.as_ref(), want)
                .any(|e| e.accessible_role() == Some(AccessibleRole::Text) && !want.is_empty()),
            "the notice reads it: {want}"
        );
        want.to_owned()
    }
    // One window per thread (the test backend's rule).
    let on_a_thread = |start: &'static str, mode: i32| {
        std::thread::spawn(move || one(start, mode))
            .join()
            .expect("the case holds")
    };
    let mut lines: Vec<String> = [
        HISTORY_TOO_LARGE,
        ELECTRUM_TOO_SLOW,
        ELECTRUM_EXCHANGE_FAILED,
        ELECTRUM_UNREACHABLE,
    ]
    .into_iter()
    .map(|start| on_a_thread(start, 1))
    .collect();
    lines.sort();
    lines.dedup();
    assert_eq!(lines.len(), 4, "each has its own line: {lines:?}");
    assert_eq!(on_a_thread(HISTORY_TOO_LARGE, 0), "", "Private asks nobody");
    assert_eq!(fallback_line(&warn("the servers disagree")), None);
}

/// Fast with servers: the Electrum step is this screen's, the scan above what
/// they proved is Home's; a short rest needs no notice there.
#[test]
fn x118_a_fast_import_goes_on_after_the_servers() {
    const TIP: u32 = 1_475_836;
    let (app, vm) = importing(1);
    let start = line(SyncPhase::Scanning, 1_100_000, TIP);
    feed(&vm, start.clone(), ScanContext::default());
    let mut asking = fast(FastRestoreStatus::Asking);
    asking.payments = Some((1_200, 3_815));
    feed(&vm, start.clone(), asking);
    assert_eq!(
        value_of(&app, "Blocks line").as_deref(),
        Some("Checking payment 1,200 of 3,815")
    );
    let done = fast(FastRestoreStatus::Done);
    feed(&vm, start, done.clone());
    assert_eq!(
        vm.lock().expect("vm lock").route(),
        Screen::OnboardingImport,
        "the payments are being stored"
    );
    feed(&vm, line(SyncPhase::Scanning, TIP - 700, TIP), done.clone());
    let mut v = vm.lock().expect("vm lock");
    assert_eq!(v.route(), Screen::OnboardingServices);
    v.finish_services();
    assert_eq!(v.route(), Screen::Home);
    assert!(!v.home().scan_notice_shown());
    drop(v);
    feed(&vm, line(SyncPhase::Scanning, TIP - 100, TIP), done);
    assert!(!vm.lock().expect("vm lock").home().scan_notice_shown());
}

/// Cancel before the switch, as before: the wallet is kept, Home says the
/// scan is paused, and no notice about a running scan.
#[test]
fn x118_cancel_before_the_switch_keeps_the_wallet_paused() {
    let (app, vm) = importing(0);
    feed(
        &vm,
        line(SyncPhase::Headers, 1_400_000, 1_475_836),
        ScanContext::default(),
    );
    let cancel = ElementHandle::find_by_accessible_label(app.as_ref(), "Cancel")
        .find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button))
        .expect("Cancel");
    crate::support::input::click(app.as_ref(), &cancel);
    flush();
    let paused = || {
        let v = vm.lock().expect("vm lock");
        (
            v.route(),
            v.home().paused_scan(),
            v.home().scan_notice_shown(),
        )
    };
    assert_eq!(paused(), (Screen::Home, true, false));
    // A line of the scan that was cancelled moves nothing.
    feed(
        &vm,
        line(SyncPhase::Scanning, 1_104_000, 1_475_836),
        ScanContext::default(),
    );
    assert_eq!(paused(), (Screen::Home, true, false));
}

/// P6-X110's `the_fill_starts_at_the_left_edge`, for this screen's bar: it
/// grew from the middle (no `x`).
#[test]
fn x118_the_fill_starts_at_the_left_edge() {
    let (app, vm) = importing(0);
    for (w, h) in [(1024.0_f32, 700.0_f32), (480.0, 700.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        for done in [1_u64, 25, 50, 75, 100] {
            let ctx = ScanContext {
                extension: Some((done, 100)),
                ..ScanContext::default()
            };
            feed(&vm, line(SyncPhase::Headers, 1_475_836, 1_475_836), ctx);
            let by_id = |id: &str| {
                ElementHandle::find_by_element_id(app.as_ref(), id)
                    .next()
                    .unwrap_or_else(|| panic!("no {id}"))
            };
            let (bar, fill) = (
                by_id("ScanProgress::scan-bar"),
                by_id("ScanProgress::scan-bar-fill"),
            );
            assert_eq!(
                fill.absolute_position(),
                bar.absolute_position(),
                "{done} % at {w}"
            );
            // The bar never goes back, so only the first size runs up from 0.
            if w > 1000.0 {
                let want = bar.size().width * done as f32 / 100.0;
                assert!((fill.size().width - want).abs() <= 1.0, "{done} % at {w}");
            }
        }
    }
}

// ── P6-X121 ────────────────────────────────────────────────────────────────

/// P6-X121, retargeted by P6-X165: the wrong-repeat stays in view — the
/// dump path's only way in now is the Open dialog's answer (the field is
/// gone; the answer writes the global the VM reads).
#[test]
fn import_wrong_repeat_password_stays_in_view_at_480x360() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingImport, 480.0, 360.0);
    let screen = "OnboardingImportScreen";
    ui_focus::wrong_repeat_case(&app, screen, "Import wallet", PASSWORD, |scroll| {
        // The form passes with a picked file: the dialog's write into the
        // global (the field is gone).
        app.global::<rl_gui::OnboardingImport>()
            .set_dump_path(slint::SharedString::from("/tmp/x121-dump.txt"));
        let _ = scroll;
        ui_focus::pump();
    });
}

/// P6-X121, retargeted by P6-X165: a press with an empty source: the error
/// is the row's red line; it goes as soon as a file is picked (the field is
/// gone — the pick's only way is the dialog, whose answer writes the global
/// the VM reads), and the next press is not refused for it again.
#[test]
fn import_empty_source_shows_the_error_and_a_pick_clears_it() {
    let (app, vm) = ui_focus::app_at(Screen::OnboardingImport, 480.0, 360.0);
    let box_ = |label: &str| ui_focus::control(&*app, label);
    type_into(&*app, &box_("Wallet name"), "Test wallet");
    type_into(&*app, &box_("Vault password"), PASSWORD);
    type_into(&*app, &box_("Repeat the password"), PASSWORD);
    ui_focus::pump();
    // The Import button sits in the fixed footer (P6-X135) — always in view.
    click(&*app, &ui_focus::control(&*app, "Import wallet"));
    ui_focus::pump();
    ui_focus::pump();
    let err = "Enter the path to your dumpwallet file";
    assert_eq!(
        vm.lock().expect("vm").onboarding_import().source_error(),
        err,
        "the refusal is the row's red line"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "dumpwallet file path")
            .next()
            .is_none(),
        "P6-X165: the typed path field is gone"
    );
    // The pick in the dialog's way (its answer writes the same global).
    app.global::<rl_gui::OnboardingImport>()
        .set_dump_path(slint::SharedString::from("/tmp/x121-dump.txt"));
    ui_focus::pump();
    press_key(&*app, slint::platform::Key::Return);
    ui_focus::pump();
    // No Core here: the call itself fails, but the form let it through.
    assert_eq!(
        vm.lock().expect("vm").onboarding_import().source_error(),
        "",
        "the error went with the pick"
    );
    assert!(
        app.global::<rl_gui::OnboardingImport>()
            .get_password()
            .is_empty(),
        "the form was accepted (its password boxes empty then)"
    );
}

// ── P6-X135 ────────────────────────────────────────────────────────────────

/// P6-X135 item 1, retargeted by P6-X165: the form's Cancel is its Escape —
/// every secret field clears and the form comes back to the CHOOSER (the
/// route is [Welcome, chooser, form]); reopening the form from the chooser
/// shows the fields EMPTY (a wrong entry is not a reason to be stuck).
#[test]
fn import_cancel_returns_to_the_chooser_and_the_reopen_is_empty() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingWelcome, 1024.0, 700.0);

    // Open the form from Welcome: the button opens the chooser, its WIF row
    // the form (route: [Welcome, ImportChoose, Import]).
    press_btn(&app, "Import a Key or Wallet");
    choose_row(&app, 1);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant(),
        "the chooser's WIF row opens the import form"
    );

    // Type the secrets in: the key field sits below the 700 px fold (the bar
    // owns the bottom), so the key is set through the global the field binds
    // to; the passwords go through their (visible) fields, the real UI path.
    app.global::<rl_gui::OnboardingImport>()
        .set_wif(slint::SharedString::from(BAD_WIF));
    ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field")
        .set_accessible_value(PASSWORD);
    ElementHandle::find_by_accessible_label(app.as_ref(), "Repeat the password")
        .next()
        .expect("the repeat field")
        .set_accessible_value(PASSWORD);
    flush();
    {
        let g = app.global::<rl_gui::OnboardingImport>();
        assert_eq!(
            g.get_password().as_str(),
            PASSWORD,
            "the password is in the form"
        );
        assert_eq!(g.get_wif().as_str(), BAD_WIF, "the key is in the form");
    }

    // Cancel (the footer's button): the form's Escape — back to the chooser.
    ui_focus::control(&*app, "Cancel").mock_single_click(PointerEventButton::Left);
    ui_focus::pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "Cancel comes back to the chooser (this form's Escape)"
    );

    // Reopen through the chooser's row: every secret field is empty (the
    // left route wiped them).
    choose_row(&app, 1);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant(),
        "the form reopens"
    );
    let g = app.global::<rl_gui::OnboardingImport>();
    assert!(
        g.get_password().is_empty(),
        "the password field is empty on the reopen"
    );
    assert!(
        g.get_confirm_password().is_empty(),
        "the repeat field is empty on the reopen"
    );
    assert!(
        g.get_wif().is_empty(),
        "the key field is empty on the reopen"
    );
}

/// P6-X135 item 2 (UI side), retargeted by P6-X165: a wrong key with Import
/// pressed — the key field's error is INSIDE the visible part of the 1024×700
/// window (the bar never scrolls it away), and the password field still has
/// its text (nothing was cleared). The form is entered through the chooser's
/// WIF row (the source cards left the form).
#[test]
fn import_a_wrong_key_keeps_its_error_in_view_and_the_password_kept() {
    let (app, vm) = import_form_with_vm(1, 1024.0, 700.0);

    // The key field is below the 700 px fold (the bar owns the bottom), so
    // the key is set through the global the field binds to; the passwords
    // go through their (visible) fields — the real UI path.
    app.global::<rl_gui::OnboardingImport>()
        .set_wif(slint::SharedString::from(BAD_WIF));
    ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field")
        .set_accessible_value(PASSWORD);
    ElementHandle::find_by_accessible_label(app.as_ref(), "Repeat the password")
        .next()
        .expect("the repeat field")
        .set_accessible_value(PASSWORD);
    flush();

    ui_focus::control(&*app, "Import wallet").mock_single_click(PointerEventButton::Left);
    ui_focus::pump();
    ui_focus::pump();

    // The pre-check caught it before anything was cleared: the sentence is
    // in the field (not the bar), nothing went to Core.
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(
            v.onboarding_import().step(),
            Step::Form,
            "the form stays on its form step"
        );
        assert!(
            !v.onboarding_import().import_in_flight(),
            "nothing was sent"
        );
        assert_eq!(
            v.onboarding_import().source_error(),
            "That private key can't be read. Paste it again, complete and without changes"
        );
        assert_eq!(
            v.onboarding_import().error(),
            "",
            "the bar line stays quiet"
        );
    }

    // The field's own error is announced WITH the field, and the whole field
    // (box + its reserved error line) sits inside the window.
    let wif = ui_focus::control(&*app, "WIF private key");
    assert_eq!(
        wif.accessible_description().as_deref(),
        Some("That private key can't be read. Paste it again, complete and without changes"),
        "the key field says the sentence in view"
    );
    let field =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::wif-field")
            .next()
            .expect("the WIF field (whole row, incl. its error line)");
    let b = ui_focus::Bx::of(&field);
    assert!(
        b.y >= 0.0 && b.y + b.h <= 700.0,
        "the key field and its error line (y {y:.1}, h {h:.1}) are outside the 700 px window",
        y = b.y,
        h = b.h
    );

    // The password stayed as typed (the pre-check reads the key BEFORE the
    // password is even read out).
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_password()
            .as_str(),
        PASSWORD,
        "the password field still has its text"
    );
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>().get_wif().as_str(),
        BAD_WIF,
        "the key stayed as typed"
    );
}

/// P6-X135 item 1 (compact): at 480×360 the fixed bar's two buttons stay
/// inside the window — before and after the form is scrolled (the bar
/// never moves; the fields scroll above it).
#[test]
fn import_bar_fits_at_480x360() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingImport, 480.0, 360.0);

    let bar_buttons_in_window = |app: &rl_gui::App| {
        for label in ["Cancel", "Import wallet"] {
            let btn = ui_focus::control(app, label);
            let b = ui_focus::Bx::of(&btn);
            assert!(
                b.y >= 0.0 && b.y + b.h <= 360.0,
                "the {label} button (y {y:.1}, h {h:.1}) is outside the 360 px window",
                y = b.y,
                h = b.h
            );
        }
    };
    bar_buttons_in_window(app.as_ref());

    // Scroll the form down hard (as far as it goes): the fields move, the
    // bar does not.
    let scroll =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    for _ in 0..40 {
        scroll.scroll(0.0, -24.0);
        flush();
    }
    bar_buttons_in_window(app.as_ref());
}

// ── P6-X145: "Choose dump file…" ───────────────────────────────────────────
//
// The dump source's path field has, under it, a secondary button that opens
// the system's Open dialog (the restore form's `choose-requested` model): a
// chosen file fills the field (which stays editable), clears its error and
// moves the focus to the form's next field; a cancel changes nothing; a
// dialog that could not open says what the backup form says, on the field's
// line; the button shows only while the dump source is picked. A
// `ScriptedDialog` answers the asks (the backup form's fake); these tests
// click and type only (the elements by label; no globals set), and the file
// is never read (its path goes to Core as today — nothing here touches disk
// content or the network).

/// The form on OnboardingImport with `source` picked through the chooser's
/// row click, at `width`×`height`, returning both handles: the dialog's
/// tests need the VM to install their `ScriptedDialog`. Node-less: the VM
/// has no `Core` handle. (P6-X165: every type is entered through the
/// chooser — the route is [ImportChoose, Import], so the form's Cancel
/// pops back to the chooser.)
fn import_form_with_vm(
    source: i32,
    width: f32,
    height: f32,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingImportChoose,
    )));
    {
        vm.lock().expect("vm lock").start();
    }
    vm::wire(&app, &vm);
    for _ in 0..10 {
        flush();
    }
    // At the minimum size the lower rows sit below the fold — the chooser
    // scroll brings the row into view first (a no-op where it already
    // renders).
    choose_row(&app, source);
    (app, vm)
}

/// The scripted Open dialog, installed in the form's VM (the backup form's
/// `fake_dialog`); the test queues its answers on the returned clone.
fn fake_dialog(vm: &Rc<Mutex<AppVm>>) -> ScriptedDialog {
    let d = ScriptedDialog::new();
    vm.lock()
        .expect("vm lock")
        .set_file_dialog(Box::new(d.clone()));
    d
}

/// Press the control labelled `label` (a stop role — the field's Text is
/// role `none`, so the real button/row wins) and flush a few passes.
fn press_btn(app: &Rc<rl_gui::App>, label: &str) {
    let el = ui_focus::control(app.as_ref(), label);
    el.mock_single_click(PointerEventButton::Left);
    for _ in 0..4 {
        flush();
    }
}

/// The dump file's read-only line (the Text under the Choose button —
/// P6-X165 took the path field away: the line shows the picked file's
/// name, "No file chosen" before a pick, and the full path as its
/// accessible description).
fn dump_line(app: &rl_gui::App) -> ElementHandle {
    ElementHandle::find_by_element_id(app, "OnboardingImportScreen::dump-file-t")
        .next()
        .expect("the dump file's read-only line")
}

/// What the line currently announces (its accessible label — the FULL
/// path after a pick; "No file chosen" before one. The on-screen text is
/// the name; the path is the screen-reader description).
fn dump_line_says(app: &rl_gui::App) -> String {
    dump_line(app)
        .accessible_label()
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// P6-X145, retargeted by P6-X165: a chosen file fills the read-only line
/// (the field is gone — the line shows the name, the path as its
/// description), clears the field's old error (now the row's red line), and
/// moves the focus to the form's next field (the first mode card). There is
/// no editable path field any more.
#[test]
fn choose_dump_fills_the_read_only_line_and_clears_the_error() {
    let (app, vm) = import_form_with_vm(0, 1024.0, 900.0);
    let dialog = fake_dialog(&vm);

    // No editable path field any more (P6-X165): the file comes only from
    // the Open dialog.
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "dumpwallet file path")
            .next()
            .is_none(),
        "the typed path field is gone"
    );
    assert_eq!(
        dump_line_says(&app),
        "No file chosen",
        "before a pick the line says so"
    );

    // The Import button is only enabled when the name and the password
    // pass (P6-V20) — fill those first so the submit can be refused by
    // the (empty) dump path alone.
    for (label, value) in [
        ("Wallet name", "import-test"),
        ("Vault password", PASSWORD),
        ("Repeat the password", PASSWORD),
    ] {
        let el = ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .expect("the field");
        el.set_accessible_value(value);
    }
    flush();

    // An old error on the row: a refused submit with the dump path still
    // empty (the sentence the form judged it with, now on the red line
    // where the field used to be).
    press_btn(&app, "Import wallet");
    assert_eq!(
        dump_line_says(&app),
        "No file chosen",
        "the line itself is untouched by the refusal"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Enter the path to your dumpwallet file"
        )
        .next()
        .is_some(),
        "the refused submit's sentence shows on the row's red line"
    );

    // The dialog hands over a file: the line shows the name, the path is
    // its description, the error clears.
    let dump = temp_dir("x145-choose").join("dump.txt");
    dialog.answer(Some(dump.clone()));
    press_btn(&app, "Choose dump file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());
    flush();
    flush();
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dump_path()
            .as_str(),
        dump.to_string_lossy(),
        "the chosen file reaches the global"
    );
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dump_file_name()
            .as_str(),
        "dump.txt",
        "the line shows the picked file's name"
    );
    assert_eq!(
        dump_line_says(&app),
        dump.to_string_lossy(),
        "the full path is the line's accessible description"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "Enter the path to your dumpwallet file"
        )
        .next()
        .is_none(),
        "the old error is gone"
    );

    // The focus moved to the form's next field: the ring marks the first
    // mode card (the Private one).
    let ring = ui_focus::one_ring(app.as_ref(), "the choice's focus");
    let card = ui_focus::control(app.as_ref(), "Private");
    assert!(
        ring.marks(&ui_focus::Bx::of(&card)),
        "the focus is on the form's next field (the first mode card)"
    );
}

/// P6-X145, retargeted by P6-X165: a cancel changes nothing — the line
/// keeps its pick (the field is gone; there is nothing to keep typed text
/// in).
#[test]
fn choose_dump_cancel_keeps_the_picked_file() {
    let (app, vm) = import_form_with_vm(0, 1024.0, 900.0);
    let dialog = fake_dialog(&vm);

    // A pick first, so the cancel has something to keep.
    let dump = temp_dir("x145-cancel").join("dump.txt");
    dialog.answer(Some(dump.clone()));
    press_btn(&app, "Choose dump file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dump_path()
            .as_str(),
        dump.to_string_lossy(),
        "the pick landed"
    );

    dialog.answer(None); // Cancel
    press_btn(&app, "Choose dump file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());

    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dump_path()
            .as_str(),
        dump.to_string_lossy(),
        "the cancel kept the pick"
    );
    assert_eq!(
        dump_line_says(&app),
        dump.to_string_lossy(),
        "the line keeps the picked file"
    );
    assert!(
        vm.lock()
            .expect("vm lock")
            .onboarding_import()
            .source_error()
            .is_empty(),
        "the cancel gained no error"
    );
}

/// P6-X145: a dialog that could not open (no desktop portal, no zenity)
/// says what the backup form says, on the row's red line — instead of a
/// silent cancel.
#[test]
fn choose_dump_says_when_no_file_dialog_can_open() {
    let (app, vm) = import_form_with_vm(0, 1024.0, 900.0);
    let dialog = fake_dialog(&vm);
    dialog.set_available(false);

    press_btn(&app, "Choose dump file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());

    assert_eq!(
        vm.lock()
            .expect("vm lock")
            .onboarding_import()
            .source_error(),
        NO_DIALOG,
        "the VM carries the sentence"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), NO_DIALOG)
            .next()
            .is_some(),
        "the sentence sits on the row's red line"
    );
}

/// P6-X145: the button is part of the dump source only — WIF and xpub have
/// a key field, not a path, so no dialog and no button under them.
#[test]
fn choose_dump_button_is_absent_for_wif_and_xpub() {
    // And present while the dump source is picked (the row's own rule).
    let (app, _vm) = import_form_with_vm(0, 1024.0, 900.0);
    assert!(
        ui_focus::control(app.as_ref(), "Choose dump file…").is_valid(),
        "the dump source shows the button"
    );
    // ONE app (the testing platform is per test thread — a second app in the
    // same test would re-init it): Cancel pops back to the chooser, whose
    // rows open the form on their source — exactly the UI path.
    for row in ["WIF", "xpub"] {
        press_btn(&app, "Cancel");
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingImportChoose.discriminant(),
            "Cancel came back to the chooser"
        );
        ElementHandle::find_by_accessible_label(app.as_ref(), row)
            .next()
            .expect("the chooser's row")
            .mock_single_click(PointerEventButton::Left);
        flush();
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), "Choose dump file…")
                .next()
                .is_none(),
            "no button for the {row} source"
        );
    }
}

/// P6-X145, retargeted by P6-X165: the keyboard order under the file row is
/// the button, then the form's next field (the first mode card) — one Tab
/// each (the path field is gone; the button is the row's stop). The form's
/// forward focus is the Wallet name field, and a pointer press on a
/// KitButton does not take the keyboard focus (the kit's pinned behaviour,
/// `ui_focus::ring_kit_button`), so the walk starts from there: the two
/// password fields ride between the name and the file row (the wallet-file
/// source moves its password under the file row instead, P6-X148 — that
/// walk is `wallet_file_tab_order_button_password_next_field`).
#[test]
fn choose_dump_tab_order_button_next_field() {
    let (app, _vm) = import_form_with_vm(0, 1024.0, 900.0);

    // From the Wallet name field (the form's forward focus): the Vault
    // password, the repeat field, then one Tab lands on the file row's only
    // stop, the Choose button; one more on the form's next field.
    for _ in 0..3 {
        press_key(app.as_ref(), Key::Tab);
        ui_focus::pump();
    }
    let ring = ui_focus::one_ring(app.as_ref(), "the button");
    let btn = ui_focus::control(app.as_ref(), "Choose dump file…");
    assert!(
        ring.marks(&ui_focus::Bx::of(&btn)),
        "the Tab press lands on the button"
    );
    press_key(app.as_ref(), Key::Tab);
    ui_focus::pump();
    let ring = ui_focus::one_ring(app.as_ref(), "the next field");
    let card = ui_focus::control(app.as_ref(), "Private");
    assert!(
        ring.marks(&ui_focus::Bx::of(&card)),
        "one more Tab press lands on the form's next field"
    );
}

/// P6-X145: at 480 wide (the smallest supported window) the button stays
/// inside the window — left-aligned under the field, clipped by nothing.
#[test]
fn choose_dump_button_is_inside_the_window_at_480() {
    let (app, _vm) = import_form_with_vm(0, 480.0, 1200.0);
    let btn = ui_focus::control(app.as_ref(), "Choose dump file…");
    let b = ui_focus::Bx::of(&btn);
    assert!(
        b.x >= 0.0 && b.x + b.w <= 480.0,
        "the button (x {x:.1}, w {w:.1}) sticks out of the 480 px window",
        x = b.x,
        w = b.w
    );
    assert!(
        b.y >= 0.0 && b.y + b.h <= 1200.0,
        "the button (y {y:.1}, h {h:.1}) is outside the window",
        y = b.y,
        h = b.h
    );
}

// ── P7-W3: the Core wallet file (the fourth source) ────────────────────────

/// P7-W3, retargeted by P6-X165: the welcome screen's "Import a Key or
/// Wallet" button opens the chooser, whose "Core wallet file" row opens the
/// import form on THAT source (the third row selected), exactly as the
/// other rows open their pages.
#[test]
fn welcome_wallet_file_button_opens_the_form_on_that_source() {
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
        Duration::ZERO,
        Screen::OnboardingWelcome,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    for _ in 0..10 {
        flush();
    }
    press_btn(&app, "Import a Key or Wallet");
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "the button opens the chooser"
    );
    press_btn(&app, "Core wallet file");
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant(),
        "the row opens the import form"
    );
    assert_eq!(
        vm.lock().expect("vm lock").onboarding_import().source_sel(),
        Source::WalletDat,
        "the form opens on the wallet file's source"
    );
    // A fresh form: nothing typed from another source.
    let g = app.global::<rl_gui::OnboardingImport>();
    assert_eq!(g.get_dump_path().as_str(), "", "the file line is empty");
    assert_eq!(
        g.get_dat_password().as_str(),
        "",
        "the password box is empty"
    );
}

/// P7-W3, retargeted by P6-X165: with the wallet file picked the read-only
/// file line ("No file chosen", then the picked file after the dialog's
/// answer), the close-Core line, the "Choose wallet file…" button and the
/// file's own password field (masked, with its toggle) are there — and the
/// month row is not (the file brings its own dates). There is no editable
/// "wallet.dat file path" field any more.
#[test]
fn import_form_source3_shows_the_wallet_file_fields_and_not_the_month_row() {
    let (app, vm) = import_form_with_vm(3, 1024.0, 900.0);
    // The password field is below the 1024×900 fold with the file row in;
    // scroll it into view (the file row, the line and the button ride above it).
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Raptoreum Core password",
        -24.0,
    );
    let find = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "wallet.dat file path")
            .next()
            .is_none(),
        "P6-X165: the typed path field is gone"
    );
    assert_eq!(dump_line_says(&app), "No file chosen", "before a pick");
    find("Choose wallet file…"); // the button follows the source
    find("Raptoreum Core password"); // the file's own password
    find("Show password"); // its Show / Hide
    // The dialog's answer fills the line (the P6-X145 path): name on
    // screen, full path as the accessible description.
    let dialog = fake_dialog(&vm);
    let dat = temp_dir("x165-wallet-line").join("wallet.dat");
    dialog.answer(Some(dat.clone()));
    press_btn(&app, "Choose wallet file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dump_path()
            .as_str(),
        dat.to_string_lossy(),
        "the pick reaches the global"
    );
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dump_file_name()
            .as_str(),
        "wallet.dat",
        "the line shows the picked file's name"
    );
    assert_eq!(
        dump_line_says(&app),
        dat.to_string_lossy(),
        "the full path is the line's accessible description"
    );
    assert!(
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::dat-warn-t")
            .next()
            .is_some(),
        "the close-Core line shows for this source"
    );
    assert_month_row(&app, false); // the file brings its dates
    assert_eq!(
        vm.lock().expect("vm lock").onboarding_import().source_sel(),
        Source::WalletDat
    );
}

/// P7-W3: the close-Core line is for the wallet file ONLY — the dump's
/// form (and the key sources') have no such line.
#[test]
fn import_form_source0_has_no_wallet_file_warning_line() {
    let (app, _vm) = import_form_with_vm(0, 1024.0, 900.0);
    assert!(
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::dat-warn-t")
            .next()
            .is_none(),
        "the close-Core line is only for the wallet file"
    );
}

/// P7-W3, retargeted by P6-X165: the file's password wipes when the source
/// changes (the WIF's way, now through the chooser): the box clears and the
/// row leaves the form.
#[test]
fn switching_the_source_clears_the_wallet_file_password_and_hides_the_row() {
    let (app, _vm) = import_form_with_vm(3, 1024.0, 900.0);
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Raptoreum Core password",
        -24.0,
    );
    let find = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    find("Raptoreum Core password").set_accessible_value("C0re#pass");
    flush();
    assert_eq!(
        app.global::<rl_gui::OnboardingImport>()
            .get_dat_password()
            .as_str(),
        "C0re#pass",
        "the typed password reaches the global"
    );
    // Cancel pops back to the chooser; the WIF row reopens the form there.
    press_btn(&app, "Cancel");
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "Cancel came back to the chooser"
    );
    choose_row(&app, 1);
    let g = app.global::<rl_gui::OnboardingImport>();
    assert_eq!(
        g.get_dat_password().as_str(),
        "",
        "the box is wiped on the source change"
    );
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "Raptoreum Core password")
            .next()
            .is_none(),
        "the row is gone"
    );
}

/// P7-W3, retargeted by P6-X165: leaving the form wipes the password (the
/// WIF's way) and coming back through the chooser row shows it empty.
#[test]
fn leaving_the_form_and_coming_back_shows_the_password_empty() {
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
        Duration::ZERO,
        Screen::OnboardingWelcome,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    // The UI path: Welcome's button opens the chooser, the row the form.
    press_btn(&app, "Import a Key or Wallet");
    choose_row(&app, 3);
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Raptoreum Core password",
        -24.0,
    );
    let find = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    find("Raptoreum Core password").set_accessible_value("C0re#pass");
    flush();
    let g = || app.global::<rl_gui::OnboardingImport>();
    assert_eq!(g().get_dat_password().as_str(), "C0re#pass");

    // Leave (Escape = the form's Back). The window Escape and the Back
    // control both fire `AppVm::escape`; the test drives that handler
    // directly — after a programmatic Flickable scroll the testing backend
    // keeps the scroll grab, so a dispatched key never reaches the
    // window's KeyBinding (a backend quirk; the handler is the shared path).
    vm.lock().expect("vm lock").escape();
    for _ in 0..10 {
        flush();
    }
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "leaving the form comes back to the chooser"
    );
    assert_eq!(
        g().get_dat_password().as_str(),
        "",
        "the box is wiped on the leave"
    );

    // Come back through the chooser's row: the box is empty.
    choose_row(&app, 3);
    assert_eq!(g().get_dat_password().as_str(), "", "the box shows empty");
}

/// P6-X148: the wallet-file form with `core_pw` typed as the Core password.
fn dat_form(core_pw: &str) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    let (app, vm) = import_form_with_vm(3, 1024.0, 900.0);
    app.global::<rl_gui::OnboardingImport>()
        .set_name("imp".into());
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Raptoreum Core password",
        -24.0,
    )
    .set_accessible_value(core_pw);
    for _ in 0..10 {
        flush();
    }
    (app, vm)
}

fn shown(app: &rl_gui::App, label: &str) -> usize {
    ElementHandle::find_by_accessible_label(app, label)
        .filter(|e| e.size().height > 0.0)
        .count()
}

const KEEP: &str = "Use this password for Raptor Lite too";
const TOO_WEAK: &str = "This password is too weak for Raptor Lite. Choose a new one below.";

/// P6-X148: an unlocked file has no Core password: no switch, the new
/// password is asked for once, below; the group for the other sources takes
/// no room.
#[test]
fn x148_without_a_core_password_only_the_new_one_is_asked_for() {
    let (app, _vm) = dat_form("");
    assert_eq!(shown(&app, KEEP), 0);
    assert_eq!(shown(&app, TOO_WEAK), 0);
    assert!(!app.global::<rl_gui::OnboardingImport>().get_dat_keep());
    let new_pw = ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::new-pw")
        .next()
        .expect("the new password's field");
    let core_pw = ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::dat-pw-field")
        .next()
        .expect("the Core password's field");
    assert!(
        new_pw.absolute_position().y > core_pw.absolute_position().y,
        "asked for under the Core password"
    );
    for group in ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::vault-pw") {
        assert!(group.size().height < 1.0, "{}", group.size().height);
    }
    assert_eq!(shown(&app, "Vault password"), 1, "asked for once");
}

/// P6-X148: a strong Core password is kept by default: no second password
/// to type, the button works, and the request carries it for both.
#[test]
fn x148_a_strong_core_password_is_kept_and_reaches_the_request() {
    let (app, vm) = dat_form(PASSWORD);
    let g = app.global::<rl_gui::OnboardingImport>();
    assert!(g.get_dat_keep_ok() && g.get_dat_keep());
    assert_eq!(shown(&app, KEEP), 1);
    assert_eq!(shown(&app, TOO_WEAK), 0);
    assert!(
        ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::new-pw")
            .next()
            .is_none(),
        "no new password while the old one is kept"
    );
    g.set_dump_path("/tmp/wallet.dat".into());
    let import = ui_focus::control(&*app, "Import wallet");
    assert_eq!(import.accessible_enabled(), Some(true), "it can be pressed");
    import.mock_single_click(PointerEventButton::Left);
    for _ in 0..4 {
        flush();
    }
    let v = vm.lock().expect("vm lock");
    assert_eq!(v.onboarding_import().password_error(), "");
    assert_eq!(v.onboarding_import().confirm_error(), "");
    assert_eq!(v.onboarding_import().source_error(), "");
    drop(v);
    assert_eq!(g.get_dat_password().as_str(), "", "wiped on the submit");
    assert!(!g.get_dat_keep(), "and nothing is kept for the next form");
}

/// P6-X148: switched off, the new password is asked for and the button
/// waits for it; switched on again it is not.
#[test]
fn x148_the_switch_asks_for_a_new_password() {
    let (app, _vm) = dat_form(PASSWORD);
    let g = app.global::<rl_gui::OnboardingImport>();
    let button = || ui_focus::control(&*app, "Import wallet").accessible_enabled();
    let switch = || ui_focus::wheel_to(&app, "OnboardingImportScreen::steps-scroll", KEEP, -24.0);
    assert_eq!(button(), Some(true));
    click(&*app, &switch());
    for _ in 0..10 {
        flush();
    }
    assert!(!g.get_dat_keep(), "off");
    assert!(
        ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::new-cf")
            .next()
            .is_some()
    );
    assert_eq!(button(), Some(false), "a new password is needed now");
    g.set_password("Another-long-pass-77".into());
    for _ in 0..10 {
        flush();
    }
    assert_eq!(button(), Some(true), "the new one meets the rule");
    click(&*app, &switch());
    for _ in 0..10 {
        flush();
    }
    assert!(g.get_dat_keep(), "on again");
    assert!(
        ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::new-pw")
            .next()
            .is_none()
    );
}

/// P6-X148: a weak Core password can't be kept: the switch is off and
/// disabled, the line says so once the field is left, and the new password's
/// fields are there.
#[test]
fn x148_a_weak_core_password_needs_a_new_one() {
    let (app, _vm) = dat_form("C0re#pass");
    let g = app.global::<rl_gui::OnboardingImport>();
    assert!(!g.get_dat_keep_ok() && !g.get_dat_keep());
    assert_eq!(shown(&app, TOO_WEAK), 0, "not while it is being typed");
    let field = ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Raptoreum Core password",
        -24.0,
    );
    click(&*app, &field);
    press_key(&*app, Key::Tab);
    for _ in 0..10 {
        flush();
    }
    assert_eq!(shown(&app, TOO_WEAK), 1);
    assert!(
        ElementHandle::find_by_element_id(&*app, "OnboardingImportScreen::new-pw")
            .next()
            .is_some()
    );
    assert_eq!(
        ui_focus::control(&*app, "Import wallet").accessible_enabled(),
        Some(false)
    );
}

/// P7-W3, retargeted by P6-X165: a wrong password lands red at the password
/// field, with the focus on it — the file path stays (driven through the VM:
/// no node needed; the path is set the dialog's way).
#[test]
fn wrong_password_lands_red_at_the_field_with_focus_and_the_file_kept() {
    let (app, vm) = import_form_with_vm(3, 1024.0, 900.0);
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Raptoreum Core password",
        -24.0,
    );
    let find = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    // The path's only way in now: the Open dialog's answer (its write into
    // the global, the P6-X145 path — no editable field any more).
    let dialog = fake_dialog(&vm);
    dialog.answer(Some(std::path::PathBuf::from("/tmp/wallet.dat")));
    press_btn(&app, "Choose wallet file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());
    find("Raptoreum Core password").set_accessible_value("bad");
    flush();
    {
        let mut v = vm.lock().expect("vm lock");
        v.onboarding_import_mut()
            .begin_import("imp", PASSWORD, PASSWORD, "/tmp/wallet.dat", "", "", "bad")
            .expect("ready");
        // Core's refusal arrives over the app's result channel, exactly as
        // in the running app (the arm marks the section dirty; the pump
        // syncs it).
        v.results_sender()
            .send(vm::VmResult::Import(Err(rl_core::api::CoreError::Other(
                "wallet.dat: wrong password for the master key".to_string(),
            ))))
            .expect("result channel");
        assert!(v.pump_results(), "the error result is applied");
    }
    for _ in 0..10 {
        flush();
    }
    let g = app.global::<rl_gui::OnboardingImport>();
    assert!(
        !g.get_dat_password_error().as_str().is_empty(),
        "red at the password field (the core's sentence)"
    );
    assert_eq!(g.get_dat_pw_focus_seq(), 1, "the focus sequence bumps");
    assert_eq!(
        g.get_dump_path().as_str(),
        "/tmp/wallet.dat",
        "the file path stays"
    );
    assert_eq!(
        ui_focus::focused_box(&app).as_deref(),
        Some("Raptoreum Core password"),
        "the focus is on the password field"
    );
}

/// P7-W3, retargeted by P6-X165: a damaged / not-a-wallet-file refusal
/// lands red at the file row's red line with the core's sentence — the
/// password field stays clean (no node needed: the refusal is driven
/// through the VM).
#[test]
fn damaged_file_lands_red_at_the_file_row() {
    let (app, vm) = import_form_with_vm(3, 1024.0, 900.0);
    // The path in the dialog's way (the field is gone).
    let dialog = fake_dialog(&vm);
    dialog.answer(Some(std::path::PathBuf::from("/tmp/wallet.dat")));
    press_btn(&app, "Choose wallet file…");
    pump_until(&vm, |v| !v.onboarding_import().choose_busy());
    {
        let mut v = vm.lock().expect("vm lock");
        v.onboarding_import_mut()
            .begin_import("imp", PASSWORD, PASSWORD, "/tmp/wallet.dat", "", "", "")
            .expect("ready");
        // Core's refusal arrives over the app's result channel (the arm
        // marks the section dirty; the pump syncs it).
        v.results_sender()
            .send(vm::VmResult::Import(Err(rl_core::api::CoreError::Other(
                "wallet.dat: the file could not be read (it is not a wallet file)".to_string(),
            ))))
            .expect("result channel");
        assert!(v.pump_results(), "the error result is applied");
    }
    for _ in 0..10 {
        flush();
    }
    let g = app.global::<rl_gui::OnboardingImport>();
    assert!(
        !g.get_source_error().as_str().is_empty(),
        "red at the file row (the core's sentence)"
    );
    assert_eq!(g.get_source_focus_seq(), 1, "the focus sequence bumps");
    assert_eq!(
        g.get_dat_password_error().as_str(),
        "",
        "the password field stays clean"
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            app.as_ref(),
            "wallet.dat: the file could not be read (it is not a wallet file)"
        )
        .next()
        .is_some(),
        "the red line stands in the row where the field used to be"
    );
}

/// P7-W3, retargeted by P6-X165: the keyboard order under the shared file
/// row is the "Choose wallet file…" button, then the file's password, then
/// the new password below it (P6-X148) — one Tab each; the eyes are no
/// stops (the path field is gone; the button is the row's stop). The form's
/// forward focus is the Wallet name field, and a pointer press on a
/// KitButton does not take the keyboard focus (the kit's pinned behaviour,
/// `ui_focus::ring_kit_button`), so the walk starts with the Tab that lands
/// on the button.
#[test]
fn wallet_file_tab_order_button_password_next_field() {
    let (app, _vm) = import_form_with_vm(3, 1024.0, 900.0);
    // Scroll so one viewport holds the whole walk: the button rides above
    // the password, the new password below it.
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Vault password",
        -24.0,
    );

    // From the Wallet name field (the form's forward focus): one Tab lands
    // on the file row's only stop, the Choose button; one more on the file's
    // password; one more on the new password.
    press_key(app.as_ref(), Key::Tab);
    ui_focus::pump();
    let ring = ui_focus::one_ring(app.as_ref(), "the button");
    let btn = ui_focus::control(app.as_ref(), "Choose wallet file…");
    assert!(
        ring.marks(&ui_focus::Bx::of(&btn)),
        "one Tab press lands on the button"
    );
    press_key(app.as_ref(), Key::Tab);
    ui_focus::pump();
    let ring = ui_focus::one_ring(app.as_ref(), "the password");
    // The field itself (the `dat-pw-field` id is the row's layout; the input
    // renders under its accessible label).
    let pw = ui_focus::control(app.as_ref(), "Raptoreum Core password");
    assert!(
        ring.marks(&ui_focus::Bx::of(&pw)),
        "one Tab press lands on the password field"
    );
    press_key(app.as_ref(), Key::Tab);
    ui_focus::pump();
    let ring = ui_focus::one_ring(app.as_ref(), "the next field");
    let next = ui_focus::control(app.as_ref(), "Vault password");
    assert!(
        ring.marks(&ui_focus::Bx::of(&next)),
        "one more Tab press lands on the new password"
    );
}

/// P7-W3: at 480×360 (the smallest supported window) every control of the
/// wallet file form is reachable by scrolling, and the bar's buttons are
/// inside the window before and after.
#[test]
fn import_form_source3_at_480x360_every_control_is_reachable() {
    let (app, _vm) = import_form_with_vm(3, 480.0, 360.0);
    let steps =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::steps-scroll")
            .next()
            .expect("the steps Flickable");
    let bar_inside = || {
        for label in ["Cancel", "Import wallet"] {
            let btn = ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .find(|e| e.accessible_role() != Some(AccessibleRole::Text))
                .unwrap_or_else(|| panic!("the {label} button of the import bar"));
            let b = ui_focus::Bx::of(&btn);
            assert!(
                b.y >= 0.0 && b.y + b.h <= 360.0,
                "the {label} button (y {y:.1}, h {h:.1}) is outside the 360 px window",
                y = b.y,
                h = b.h
            );
            assert!(
                b.x >= 0.0 && b.x + b.w <= 480.0,
                "the {label} button (x {x:.1}, w {w:.1}) sticks out of the 480 px window",
                x = b.x,
                w = b.w
            );
        }
    };
    bar_inside();
    let want = [
        "Wallet name",
        "Vault password",
        "Repeat the password",
        "Choose wallet file…",
        "No file chosen",
        "Raptoreum Core password",
        "Show password",
        "Private",
        "Fast",
    ];
    // P6-X165: the source cards left the form (each type has its own page),
    // so the sweep covers this page's own controls. The form opened at its
    // top (the chooser's row brought it in) — back to the top first anyway;
    // the sweep below is one downward pass.
    for _ in 0..80 {
        steps.scroll(0.0, 24.0);
        for _ in 0..10 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        }
        if ElementHandle::find_by_accessible_label(app.as_ref(), "Wallet name")
            .next()
            .is_some()
        {
            break;
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for _ in 0..48 {
        for label in &want {
            if !seen.contains(label)
                && ElementHandle::find_by_accessible_label(app.as_ref(), label)
                    .next()
                    .is_some()
            {
                seen.push(*label);
            }
        }
        steps.scroll(0.0, -24.0);
        // Past the wheel's 180 ms glide (the `wheel_to` settle).
        for _ in 0..10 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        }
    }
    for label in &want {
        assert!(
            seen.contains(label),
            "{label:?} is not reachable by scrolling at 480×360"
        );
    }
    bar_inside();
}

// ── P7-S3: the month picker on the import form ───────────────────────────────

/// P7-S3: the restore form's month picker row ("When was it created?") is
/// there while WIF / xpub is picked and NOT for a dump file (its dates come
/// from the file). Same field, texts and list as the restore form. (Three
/// tests: the testing platform is one per process, one app each.)
fn assert_month_row(app: &Rc<rl_gui::App>, present: bool) {
    let found = ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::bday-sel")
        .next()
        .is_some();
    assert_eq!(found, present, "the picker row");
}

#[test]
fn import_month_row_present_for_wif_source() {
    let (app, _vm) = import_form_with_vm(1, 1024.0, 900.0);
    assert_month_row(&app, true);
}

#[test]
fn import_month_row_present_for_xpub_source() {
    let (app, _vm) = import_form_with_vm(2, 1024.0, 900.0);
    // P7-W3: the fourth source row makes the form taller than the 1024×900
    // fold (the base's three rows left the picker ~72 px inside it), so the
    // picker is reached by scrolling — the form's Flickable, as at 480×360.
    // ("Private" is the mode card below it: its label is the dynamic month.)
    ui_focus::wheel_to(
        &app,
        "OnboardingImportScreen::steps-scroll",
        "Private",
        -24.0,
    );
    assert_month_row(&app, true);
}

#[test]
fn import_month_row_absent_for_dump_source() {
    let (app, _vm) = import_form_with_vm(0, 1024.0, 900.0);
    assert_month_row(&app, false);
}

/// P7-S3: the picker's keyboard contract — the row sits between the source
/// field and the mode cards in the tab order (one Tab each way); Enter
/// opens the month list; Esc closes it (MonthPicker's scope accepts the key
/// first, so the app's Escape route-pop never fires — the form is still
/// there afterwards).
#[test]
fn import_month_picker_tab_order_enter_opens_esc_closes() {
    let (app, vm) = import_form_with_vm(1, 1024.0, 1200.0);
    let bday = ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::bday-sel")
        .next()
        .expect("the birthday select (WIF picked)");

    // The row's label is the restore form's ("I don't know" default).
    assert!(
        ElementHandle::find_by_accessible_label(app.as_ref(), "I don't know")
            .next()
            .is_some(),
        "the select reads the restore form's default"
    );

    // Focus the row by walking the tab order from the form's initial focus
    // (the name field) — a click does not focus a button. The row is
    // reached within a few presses (the fields between it and the name).
    let on_picker = |app: &Rc<rl_gui::App>| {
        ui_focus::one_ring(app.as_ref(), "the picker row").marks(&ui_focus::Bx::of(&bday))
    };
    let mut presses = 0;
    while !on_picker(&app) && presses < 12 {
        press_key(app.as_ref(), Key::Tab);
        ui_focus::pump();
        presses += 1;
    }
    assert!(
        on_picker(&app),
        "the tab order reaches the picker row ({presses} presses)"
    );

    // Its position: one Tab to the first mode card, one Backtab back.
    press_key(app.as_ref(), Key::Tab);
    ui_focus::pump();
    let card = ui_focus::control(app.as_ref(), "Private");
    let ring = ui_focus::one_ring(app.as_ref(), "the mode card");
    assert!(
        ring.marks(&ui_focus::Bx::of(&card)),
        "one Tab press lands on the form's next field (the mode cards)"
    );
    press_key(app.as_ref(), Key::Backtab);
    ui_focus::pump();
    let ring = ui_focus::one_ring(app.as_ref(), "back on the picker row");
    assert!(
        ring.marks(&ui_focus::Bx::of(&bday)),
        "one Backtab press lands back on the picker row"
    );

    // Enter opens the list (the button's own Return handling).
    press_key(app.as_ref(), Key::Return);
    ui_focus::pump();
    // The first month row is the current month (newest first) — the VM's
    // label (the ListView only instantiates its visible rows).
    let labels = vm
        .lock()
        .expect("vm lock")
        .onboarding_import()
        .month_labels();
    let first_month = labels
        .get(1)
        .cloned()
        .expect("a month past the \"I don't know\" row");
    let row = ElementHandle::find_by_accessible_label(app.as_ref(), &first_month)
        .next()
        .expect("the current-month row in the opened list");
    assert_eq!(
        row.accessible_role(),
        Some(AccessibleRole::RadioButton),
        "the month row is a list entry, not the button's text"
    );
    // Esc closes it: every list row leaves the tree (the button keeps
    // reading "I don't know" — no month was picked).
    press_key(app.as_ref(), Key::Escape);
    ui_focus::pump();
    assert_eq!(
        ElementHandle::find_by_accessible_label(app.as_ref(), &first_month).count(),
        0,
        "the list closed after Esc (no rows left)"
    );
    assert!(
        ElementHandle::find_by_element_id(
            app.as_ref(),
            "OnboardingImportScreen::bday-scroll-thumb",
        )
        .next()
        .is_none(),
        "the popup's scrollbar is gone too (closed)"
    );
    // The app's Escape route-pop did not fire: still on the import form
    // (the route says so; P6-X165's type titles replaced the old
    // "Import a wallet" heading this test used to probe).
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImport.discriminant(),
        "Esc closed the list, not the form"
    );
}

/// P7-S3: at 480 wide (the smallest supported window) the picker row — and
/// the opened list — stay inside the window.
#[test]
fn import_month_picker_is_inside_the_window_at_480() {
    let (app, _vm) = import_form_with_vm(1, 480.0, 1200.0);
    let bday = ElementHandle::find_by_element_id(app.as_ref(), "OnboardingImportScreen::bday-sel")
        .next()
        .expect("the birthday select (WIF picked)");
    let b = ui_focus::Bx::of(&bday);
    assert!(
        b.x >= 0.0 && b.x + b.w <= 480.0,
        "the picker row (x {x:.1}, w {w:.1}) sticks out of the 480 px window",
        x = b.x,
        w = b.w
    );
    assert!(
        b.y >= 0.0 && b.y + b.h <= 1200.0,
        "the picker row (y {y:.1}, h {h:.1}) is outside the window",
        y = b.y,
        h = b.h
    );
    // Open the list: centred in the window, the form's width.
    click(app.as_ref(), &bday);
    ui_focus::pump();
    let thumb = ElementHandle::find_by_element_id(
        app.as_ref(),
        "OnboardingImportScreen::bday-scroll-thumb",
    )
    .next()
    .expect("the month list's scrollbar thumb (popup open)");
    let t = ui_focus::Bx::of(&thumb);
    assert!(
        t.x >= 0.0 && t.x + t.w <= 480.0,
        "the opened list (thumb x {x:.1}, w {w:.1}) sticks out of the 480 px window",
        x = t.x,
        w = t.w
    );
    assert!(
        t.y >= 0.0 && t.y + t.h <= 1200.0,
        "the opened list (thumb y {y:.1}, h {h:.1}) is outside the window",
        y = t.y,
        h = t.h
    );
}

// ── P6-X165: the chooser's order, the type pages' titles, both sizes ───────

/// P6-X165: the chooser's rows are in the owner's order; each opens its page
/// on the right source with the right title; the form's Escape returns to
/// the chooser, the backup screen's Back to the chooser, and the chooser's
/// Escape to Welcome.
#[test]
fn the_chooser_rows_are_in_order_and_each_opens_its_page_with_its_title() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingWelcome, 1024.0, 900.0);
    // The chooser is entered from Welcome — its Escape pops back there, so
    // the route under the test is [Welcome, ImportChoose].
    ui_focus::control(app.as_ref(), "Import a Key or Wallet")
        .mock_single_click(PointerEventButton::Left);
    ui_focus::pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "the button opens the chooser"
    );
    // The rows in visual order (the list items' labels, traversal order).
    let rows: Vec<String> = app
        .as_ref()
        .root_element()
        .query_descendants()
        .match_predicate(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
        .find_all()
        .iter()
        .map(|e| e.accessible_label().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        rows,
        [
            "WIF",
            "Core wallet file",
            "Dump file",
            "xpub",
            "Raptor Lite backup file"
        ],
        "the chooser's rows are in the owner's order"
    );
    for (label, source, title) in [
        ("WIF", 1, "Private Key (WIF) Import"),
        ("Core wallet file", 3, "Core Wallet File Restore"),
        ("Dump file", 0, "Dump File Import"),
        ("xpub", 2, "Watch-Only xpub Import"),
    ] {
        choose_row(&app, source);
        assert_eq!(
            app.global::<rl_gui::OnboardingImport>().get_source_sel(),
            source,
            "{label}: the right source is picked"
        );
        assert!(
            ElementHandle::find_by_accessible_label(app.as_ref(), title)
                .next()
                .is_some(),
            "{label}: the page's title names the type"
        );
        press_key(app.as_ref(), Key::Escape);
        ui_focus::pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingImportChoose.discriminant(),
            "{label}: Escape returns to the chooser"
        );
    }
    // The backup row: today's backup screen (unchanged), its Back to the
    // chooser, the chooser's Escape to Welcome.
    let backup = ui_focus::wheel_to(
        app.as_ref(),
        "OnboardingImportChooseScreen::choose-flick",
        "Raptor Lite backup file",
        -24.0,
    );
    backup.mock_single_click(PointerEventButton::Left);
    ui_focus::pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingRestoreBackup.discriminant(),
        "the backup row opens its screen"
    );
    press_key(app.as_ref(), Key::Escape);
    ui_focus::pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingImportChoose.discriminant(),
        "the backup screen's Back returns to the chooser"
    );
    press_key(app.as_ref(), Key::Escape);
    ui_focus::pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingWelcome.discriminant(),
        "the chooser's Escape returns to Welcome"
    );
}

/// `label` must sit fully inside the window (the footer_buttons_inside
/// pattern, ui_onboarding_restore.rs).
fn inside(app: &rl_gui::App, label: &str, w: f32, h: f32) {
    let b = ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("the {label} control"));
    let p = b.absolute_position();
    let s = b.size();
    assert!(
        p.x >= -0.5 && p.y >= -0.5,
        "the {label} control starts off-window: {p:?} at {w:.0}x{h:.0}"
    );
    assert!(
        p.x + s.width <= w + 0.5,
        "the {label} control clips right ({:.1} > {w:.0}) at {w:.0}x{h:.0}",
        p.x + s.width
    );
    assert!(
        p.y + s.height <= h + 0.5,
        "the {label} control clips below the bottom edge ({:.1} > {h:.0}) at {w:.0}x{h:.0}",
        p.y + s.height
    );
}

/// P6-X169 (the owner, 12-02): the chooser's rows sit centred under the
/// title, like the Welcome page's buttons: each row is centred in the page,
/// capped at 528 px (the content width when narrower), and its title is
/// centred in the row.
fn chooser_rows_centred(w: f32, h: f32) {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingImportChoose, w, h);
    let flick = ElementHandle::find_by_element_id(
        app.as_ref(),
        "OnboardingImportChooseScreen::choose-flick",
    )
    .next()
    .expect("the chooser's Flickable");
    let mid = flick.absolute_position().x + flick.size().width / 2.0;
    let want = (flick.size().width - 2.0 * 24.0).min(528.0);
    for label in [
        "WIF",
        "Core wallet file",
        "Dump file",
        "xpub",
        "Raptor Lite backup file",
    ] {
        // Scrolled fully into view first (480x360: the last rows start
        // below the fold; the searches skip what is clipped away).
        let mut found = None;
        for _ in 0..120 {
            if let Some(row) = ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .find(|e| e.accessible_role() != Some(AccessibleRole::Text))
                && row.absolute_position().y + row.size().height <= h + 0.5
            {
                found = Some(row);
                break;
            }
            flick.scroll(0.0, -20.0);
            for _ in 0..10 {
                ui_focus::pump();
            }
        }
        let row = found.unwrap_or_else(|| panic!("the {label} row"));
        let (p, sz) = (row.absolute_position(), row.size());
        assert!(
            (sz.width - want).abs() < 0.5,
            "{w}x{h} {label}: row width {:.1}, want {want:.1}",
            sz.width
        );
        let row_mid = p.x + sz.width / 2.0;
        assert!(
            (row_mid - mid).abs() < 1.0,
            "{w}x{h} {label}: the row is centred ({row_mid:.1} vs {mid:.1})"
        );
        let title = ElementHandle::find_by_element_id(app.as_ref(), "KitListRow::title-t")
            .find(|t| {
                let (tp, ts) = (t.absolute_position(), t.size());
                tp.x >= p.x - 0.5
                    && tp.y >= p.y - 0.5
                    && tp.x + ts.width <= p.x + sz.width + 0.5
                    && tp.y + ts.height <= p.y + sz.height + 0.5
            })
            .expect("the row's title");
        let t_mid = title.absolute_position().x + title.size().width / 2.0;
        assert!(
            (t_mid - row_mid).abs() < 1.0,
            "{w}x{h} {label}: the title is centred in the row ({t_mid:.1} vs {row_mid:.1})"
        );
    }
}

#[test]
fn x169_chooser_rows_centred_at_the_design_size() {
    chooser_rows_centred(1024.0, 700.0);
}

#[test]
fn x169_chooser_rows_centred_at_the_smallest_size() {
    chooser_rows_centred(480.0, 360.0);
}

/// P6-X165: at both window sizes the chooser's rows scroll fully into view
/// and each type page's footer buttons (Cancel + Import wallet, the fixed
/// footer since P6-X135) sit inside the window. ONE app (the testing
/// platform is per test thread — a second app would re-init it): the rows
/// are clicked in turn, the form's footer checked, Escape back to the
/// chooser.
fn chooser_and_form_footers_inside(w: f32, h: f32) {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingImportChoose, w, h);
    let flick = ElementHandle::find_by_element_id(
        app.as_ref(),
        "OnboardingImportChooseScreen::choose-flick",
    )
    .next()
    .expect("the chooser's Flickable");
    for label in [
        "WIF",
        "Core wallet file",
        "Dump file",
        "xpub",
        "Raptor Lite backup file",
    ] {
        for _ in 0..120 {
            if let Some(row) = ElementHandle::find_by_accessible_label(app.as_ref(), label)
                .find(|e| e.accessible_role() != Some(AccessibleRole::Text))
            {
                let p = row.absolute_position();
                let s = row.size();
                if p.y + s.height <= h + 0.5 {
                    break;
                }
            }
            flick.scroll(0.0, -20.0);
            for _ in 0..10 {
                ui_focus::pump();
            }
        }
        inside(&app, label, w, h);
    }
    for source in [0i32, 1, 2, 3] {
        // The row click opens the form on its source (it scrolls the row
        // into view first at the minimum size); its footer buttons sit
        // inside, and Escape returns to the chooser for the next row.
        choose_row(&app, source);
        inside(&app, "Cancel", w, h);
        inside(&app, "Import wallet", w, h);
        press_key(app.as_ref(), Key::Escape);
        ui_focus::pump();
        assert_eq!(
            app.get_route_mirror(),
            Screen::OnboardingImportChoose.discriminant(),
            "Escape back to the chooser"
        );
    }
}

#[test]
fn chooser_and_form_footers_inside_at_design_size() {
    chooser_and_form_footers_inside(1024.0, 700.0);
}

#[test]
fn chooser_and_form_footers_inside_at_minimum_size() {
    chooser_and_form_footers_inside(480.0, 360.0);
}
