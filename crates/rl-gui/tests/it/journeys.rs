//! Journey tests (Fable 030 part 2, P5-FX-030b): drive the app ONLY
//! through accessible elements and keys, on an app built by
//! `rl_gui::bootstrap` on a temp regtest dir with a dead `connect` entry
//! (nothing dials it — node-less unless a step needs one). Before Fable
//! 030 no test ran what `main.rs` builds, so a screen could pass every
//! direct-call test and still have no way in — or no data — in the real
//! app. These journeys run the production wiring end to end: the welcome
//! choices, the whole create flow, the relaunch lock, the rail
//! navigation, the send request build and the settings persist all go
//! through the callbacks `bootstrap` binds.
//!
//! The journeys (the first test runs 1–5 over two bootstraps on one dir;
//! the second test runs 6 on a fresh dir):
//! 1. first run → welcome → Create → words → verify → services → Home;
//! 2. relaunch → Lock → unlock → Home, and Escape stays on Home;
//! 3. Home → every main screen through the rail, and back: Activity,
//!    Assets, Futures, Address book, Settings → Network / Security / About;
//! 4. Send with Custom fee 50 and a label → the recorded request (a fake
//!    `ReviewDoor` the bootstrap takes at construction — the same slot the
//!    production `CoreDoor` occupies) carries both, and the failed draft's
//!    error rides the result channel as the toast;
//! 5. Settings: the Dark theme and a currency change take effect;
//! 6. Restore → Cancel → the paused banner (node-less: the vault work is
//!    local and the scan stalls on the dead peer, so Cancel pauses it
//!    exactly as with a live node).
//!
//! If a finding came back: 001 (the first route ignores the wallet state)
//! fails journeys 1 and 2 at their first assert — a fresh dir would stop
//! landing on the welcome screen, a wallet dir would stop opening on the
//! lock screen; 002 (the welcome choices) fails journey 1 at the
//! "Create a new wallet" click (the flow never starts); 009 (the custom
//! fee / label dropped from the request) fails journey 4's request
//! asserts; 012 (Home seed rows + the fiat line) is the one finding these
//! node-less journeys cannot catch — with no coins and no peers there is
//! no history row to seed and no price to fetch, so it stays pinned by
//! the live bootstrap test `bootstrap_live_home_rows_and_price_off`;
//! 029 (the unselected currency chips disabled) fails journey 5 at the
//! CAD click (the selection never lands — the chip swallows nothing).
//!
//! One process handles one `Core` (the runtime slot is global), so each
//! test bootstraps its apps in sequence and the two tests serialize on
//! `CORE_LOCK`. The Slint testing backend is PER-THREAD — every test
//! inits its own platform at the top (a shared init starves later threads
//! into the real-time backend).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{
    AssetSendRequest, Balances, CoreError, Draft, DraftId, SecretString, SendAmount, SendRequest,
};
use rl_core::{Address, Chain, Params, Txid};
use rl_gui::bootstrap::{RunningApp, bootstrap, bootstrap_with_send_door};
use rl_gui::config::{GuiConfig, Theme};
use rl_gui::events::UiFlush;
use rl_gui::vm::onboarding_create::Step;
use rl_gui::vm::onboarding_services::LoadState;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::ReviewDoor;
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password for both wallets (a test constant, never printed —
/// closed lane: the assertion messages below never repeat it either).
const PASSWORD: &str = "Gu7$hYp2!kMz";

/// A valid regtest address (the same fixture tests/ui_send_form.rs uses).
const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

/// The BIP39 test-vector phrase (12 words) the restore journey types —
/// the only word oracle is `Core::check_words` (local, node-less).
const GOOD_WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// The spendable balance the send journey feeds the form through the
/// production flush handoff (1 RTM — the amount it then spends).
const SPENDABLE_SATS: u64 = 100_000_000;

/// Serializes the two tests (one process handles one `Core` — the global
/// runtime slot; the same shape as tests/bootstrap.rs).
static CORE_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Shared helpers

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!(
        "rl-gui-journeys-{tag}-{}-{nanos}",
        std::process::id()
    ));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

/// A port nothing listens on: bind to 0 (the OS picks a free port), take
/// the number, drop the listener. The driver's startup threads dial it
/// and keep failing — the dead-`connect` pattern of tests/bootstrap.rs.
fn dead_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a throwaway port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// A regtest gui config rooted at `dir` (fresh dir → the welcome screen
/// is today's first route, P5-FX-001).
fn regtest_cfg(dir: PathBuf) -> GuiConfig {
    let mut cfg = GuiConfig::defaults(dir);
    cfg.network = Chain::Regtest;
    cfg.connect = vec![("127.0.0.1".to_string(), dead_port())];
    cfg
}

/// One Escape keypress through the window (the testing backend has no
/// real keyboard — `window().dispatch_event(KeyPressed)`).
fn escape(app: &rl_gui::App) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
}

/// One evaluation pass so queued `changed` handlers run (`set_accessible_
/// value` updates the bound value synchronously; the handler runs next)
/// AND one frame so derived bindings (a button's `saved ? … : …` text)
/// re-evaluate — the testing backend renders nothing on its own.
fn flush() {
    mock_elapsed_time(Duration::from_millis(10));
    slint::platform::update_timers_and_animations();
}

/// The element labelled `label` (the kit components label their gesture
/// items; the first match is the rendered one).
fn find(app: &rl_gui::App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("no element labelled {label:?} renders"))
}

/// The element labelled `label` with role `role` (the role disambiguates a
/// rail row from a same-labelled screen title).
fn by_label(app: &rl_gui::App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled {label:?} renders"))
}

/// Give the window room (above the rail's 720 px breakpoint, the whole
/// form above the fold — the testing backend skips clipped elements).
fn set_window(app: &rl_gui::App, w: f32, h: f32) {
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
}

/// Drive the 200 ms tick by hand until `pred` holds (or the deadline):
/// each tick drains the pump's flushes into the VM and runs one auto-lock
/// tick (results drain + idle check) — exactly the body of the repeating
/// timer the node-less backend never fires.
fn pump_deadline(
    running: &RunningApp,
    label: &str,
    timeout: Duration,
    pred: impl Fn(&rl_gui::vm::AppVm) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        running.tick();
        let done = {
            let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
            pred(&v)
        };
        if done {
            // A final frame: the tick that settled `pred` wrote the VM's
            // globals inside `sync_all`, but derived screen bindings
            // (texts, visibility) render on a frame.
            flush();
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_deadline: {label} (within {timeout:?})");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn pump(running: &RunningApp, pred: impl Fn(&rl_gui::vm::AppVm) -> bool) {
    pump_deadline(running, "the expected state", Duration::from_secs(30), pred);
}

/// Dismiss every queued toast with Escapes: Escape takes the current
/// toast first (before it pops the route), so a toast on screen would
/// swallow the next navigation Escape.
fn drain_toasts(running: &RunningApp) {
    for _ in 0..8 {
        if !running.app.get_toast_visible() {
            return;
        }
        escape(running.app.as_ref());
        flush();
        running.tick();
    }
}

/// Stop the app and wait for the driver to be gone (the 5 s close bound
/// is the bootstrap's to enforce; the test owns that the driver stops).
fn stop_app(running: RunningApp) {
    let probe = running.handle.clone();
    running.stop();
    let deadline = Instant::now() + Duration::from_secs(30);
    while probe.stop_flag().is_some() {
        if Instant::now() >= deadline {
            panic!("the driver is still running 30 s after stop");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// Journeys 1–5: one dir, two bootstraps (first run, then relaunch)

#[test]
fn journey_first_run_unlock_nav_send_settings() {
    let _lock = CORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    init_no_event_loop();

    let dir = temp_dir("journeys");
    let cfg = regtest_cfg(dir.clone());

    // ── Journey 1: FIRST RUN (app #1, a FRESH dir): welcome → Create →
    //    words → verify → services → Home.
    let running = bootstrap(&cfg).expect("bootstrap runs the real wiring");
    set_window(running.app.as_ref(), 1024.0, 900.0);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            v.route(),
            Screen::OnboardingWelcome,
            "a fresh dir opens on the welcome screen (finding 001/002 shape)"
        );
    }

    // The choice is a forward push the production wiring binds — click the
    // button, no navigate call.
    find(running.app.as_ref(), "Create a new wallet").mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::OnboardingCreate);

    // Step 0: name + vault password (twice), through the fields.
    find(running.app.as_ref(), "Wallet name").set_accessible_value("journeys");
    find(running.app.as_ref(), "Vault password").set_accessible_value(PASSWORD);
    find(running.app.as_ref(), "Repeat the password").set_accessible_value(PASSWORD);
    flush();
    find(running.app.as_ref(), "Create wallet").mock_single_click(PointerEventButton::Left);

    // The create is a vault operation (local — no node needed); the result
    // lands on the words step (shown ONCE).
    pump(&running, |v| v.onboarding_create().created());
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(v.route(), Screen::OnboardingCreate);
        assert_eq!(
            v.onboarding_create().step(),
            Step::Words,
            "the words step shows after create"
        );
        assert!(!v.onboarding_create().words().is_empty(), "the words show");
    }

    // The words step → "I wrote them down" → the verify step.
    find(running.app.as_ref(), "I wrote them down").mock_single_click(PointerEventButton::Left);
    flush();
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            v.onboarding_create().step(),
            Step::Verify,
            "the verify step shows after the words"
        );
    }

    // Type the three asked words (the screen asks by position; the VM
    // holds the created mnemonic — read it, never print it) and Verify.
    let (words, labels, positions) = {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        (
            v.onboarding_create().words(),
            v.onboarding_create().verify_labels().to_vec(),
            v.onboarding_create().verify_positions(),
        )
    };
    for (label, pos) in labels.iter().zip(positions.iter()) {
        find(running.app.as_ref(), label).set_accessible_value(&words[*pos]);
    }
    flush();
    find(running.app.as_ref(), "Verify").mock_single_click(PointerEventButton::Left);

    // A correct verify lands on the services screen (the flow ends there,
    // P5-FX-002a item 5).
    pump(&running, |v| v.route() == Screen::OnboardingServices);

    // The services screen loads the wallet's settings (local call).
    // "Done" fires the save — and the save RESULT routes Home (the
    // bootstrapped wiring auto-completes onboarding when `apply_save`
    // lands: no second click).
    pump(&running, |v| {
        v.onboarding_services().load_state() == LoadState::Loaded
    });
    find(running.app.as_ref(), "Done").mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::Home);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert!(v.onboarding_services().saved(), "the settings save landed");
        assert!(v.is_unlocked(), "the created wallet counts as unlocked");
    }
    stop_app(running);

    // ── Journey 2: RELAUNCH (app #2, the SAME dir): a wallet exists → the
    //    lock screen is the only stack entry (finding 001's shape); the
    //    right password lands on Home, and Escape on Home STAYS (Home is
    //    the new root — nothing pops back to the lock).
    //
    // App #2's send door is journey 4's recording fake: the bootstrap takes
    // it at construction (Slint callbacks are single-handler — a second
    // `wire_send` would REPLACE the bootstrapped handler, not tee it,
    // P5-FX-JRN-R). It stands in for the production `CoreDoor`; the
    // node-less wallet holds no coins, so the draft it receives fails the
    // way the real door would.
    let fake_door = Arc::new(FakeDoor::default());
    let door: Arc<dyn ReviewDoor> = fake_door.clone();
    let running =
        bootstrap_with_send_door(&cfg, Some(door)).expect("second bootstrap runs the real wiring");
    set_window(running.app.as_ref(), 1024.0, 900.0);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(v.route(), Screen::Lock, "a wallet opens on the lock screen");
        assert!(!v.is_unlocked(), "the restarted Core starts locked");
    }

    find(running.app.as_ref(), "Password").set_accessible_value(PASSWORD);
    find(running.app.as_ref(), "Unlock").mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::Home);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(v.route(), Screen::Home);
        assert!(v.is_unlocked());
    }
    // A toast (the unlock result) would take the first Escape — dismiss
    // any, then Escape stays on Home.
    drain_toasts(&running);
    escape(running.app.as_ref());
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            v.route(),
            Screen::Home,
            "Escape on the new root stays on Home"
        );
    }

    // ── Journey 3: Home → every main screen through the rail, and back.
    //    The window is 1024 px wide (above the 720 px breakpoint), so the
    //    rail is in-flow; each pick resets the stack to [Home, X].
    for (label, screen) in [
        ("Activity", Screen::Activity),
        ("Assets", Screen::Assets),
        ("Futures", Screen::Futures),
        ("Address book", Screen::AddressBook),
    ] {
        by_label(running.app.as_ref(), label, AccessibleRole::ListItem)
            .mock_single_click(PointerEventButton::Left);
        pump(&running, |v| v.route() == screen);
        escape(running.app.as_ref());
        pump(&running, |v| v.route() == Screen::Home);
    }
    // Settings root → its three pages, back to the root between each.
    by_label(running.app.as_ref(), "Settings", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::Settings);
    for (label, screen) in [
        ("Network and peers", Screen::SettingsNetwork),
        ("Security", Screen::SettingsSecurity),
        ("About", Screen::About),
    ] {
        by_label(running.app.as_ref(), label, AccessibleRole::ListItem)
            .mock_single_click(PointerEventButton::Left);
        pump(&running, |v| v.route() == screen);
        escape(running.app.as_ref());
        pump(&running, |v| v.route() == Screen::Settings);
    }
    escape(running.app.as_ref());
    pump(&running, |v| v.route() == Screen::Home);

    // ── Journey 4: Send with Custom fee 50 and a label → the recorded
    //    request carries both — through the door the bootstrap itself took
    //    (the fake stands in for the production `CoreDoor`; a second
    //    `wire_send` would replace the bootstrapped handler, not tee it,
    //    P5-FX-JRN-R). The failed draft's error rides the result channel
    //    as the toast.
    //
    // The spendable balance arrives through the production handoff: the
    // `UiFlush` a balance event would carry, applied by `handle_flush` —
    // the same call the 200 ms drain runs.
    {
        let bal = Balances {
            confirmed_sats: SPENDABLE_SATS,
            unconfirmed_sats: 0,
            future_locked_sats: 0,
            maturing_sats: 0,
        };
        let flush = UiFlush {
            balances: Some(bal),
            ..Default::default()
        };
        let mut v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        v.handle_flush(&flush);
    }

    // Home's Send button (no navigate): the form opens on route 9.
    find(running.app.as_ref(), "Send").mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::Send);
    // P6-V41b (finding 069 item 1): the flush reached the send VM while Home
    // was shown; the pass that shows the form writes it.
    assert_eq!(
        running
            .app
            .global::<rl_gui::SendForm>()
            .get_spendable_text()
            .as_str(),
        "1",
        "the flush fed the form's Available (finding 012 item 3's shape)"
    );

    // Fill the form through the UI: address + 1 RTM, Custom fee 50, a
    // label (the per-edit reports reach the VMs).
    find(running.app.as_ref(), "Address").set_accessible_value(REGTEST_ADDR);
    find(running.app.as_ref(), "Amount (RTM)").set_accessible_value("1");
    flush();
    find(running.app.as_ref(), "Custom").mock_single_click(PointerEventButton::Left);
    find(running.app.as_ref(), "Custom fee (sat/vB)").set_accessible_value("50");
    find(running.app.as_ref(), "Label").set_accessible_value("journey-label");
    flush();
    assert!(
        find(running.app.as_ref(), "Next")
            .accessible_enabled()
            .unwrap_or(false),
        "a complete form enables Next"
    );

    find(running.app.as_ref(), "Next").mock_single_click(PointerEventButton::Left);
    let reqs = fake_door.requests();
    assert_eq!(reqs.len(), 1, "the door got the draft request");
    assert_eq!(
        reqs[0].to,
        Address::parse(REGTEST_ADDR, &Params::REGTEST).expect("addr")
    );
    assert_eq!(
        reqs[0].amount,
        SendAmount::Sats(SPENDABLE_SATS),
        "the 1 RTM amount"
    );
    assert_eq!(
        reqs[0].fee_rate_sats_per_vb,
        Some(50),
        "the custom fee reached the request (finding 009's shape)"
    );
    assert_eq!(
        reqs[0].label.as_deref(),
        Some("journey-label"),
        "the label reached the request (finding 009's shape)"
    );
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            v.route(),
            Screen::Send,
            "the failed draft never opens the sheet — the form stays open"
        );
    }
    // The same press failed the draft through the bootstrapped door: the
    // empty wallet's error rides the result channel as the queued toast
    // (P5-FX-010) — asserted now (an earlier run waited without checking).
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !running.app.get_toast_visible() {
        running.tick();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        running.app.get_toast_visible(),
        "the failed draft's error toast shows"
    );
    assert_eq!(
        running.app.get_toast_message().as_str(),
        "Not enough funds: the send needs 1 RTM but only 0 RTM is spendable",
        "the empty-wallet error message"
    );
    // Dismiss the toast (it would swallow the next Escape), then the route
    // pops Send → Home.
    drain_toasts(&running);
    escape(running.app.as_ref());
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(v.route(), Screen::Home, "the route pops back to Home");
    }

    // ── Journey 5: Settings — the Dark theme and a currency change take
    //    effect.
    by_label(running.app.as_ref(), "Settings", AccessibleRole::ListItem)
        .mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::Settings);

    // The currency: a click on the CAD chip (finding 029's shape — the
    // chip must be enabled to take the click), then the persist lands
    // through Core::set_settings (a local call — no node needed).
    by_label(running.app.as_ref(), "CAD", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    pump(&running, |_| {
        let g = running.app.global::<rl_gui::Settings>();
        g.get_currency_choice() == 4 && g.get_currency_error().as_str().is_empty()
    });
    {
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, rt| rt.block_on(core.settings()),
            move |res| {
                let _ = tx.send(res);
            },
        );
        // `CoreHandle::call` hands `on_done` `Result<T, CoreError>` where
        // `T` is `core.settings()`'s own `Result` — three unwraps deep.
        let Ok(Ok(Ok(s))) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("the wallet's settings did not arrive");
        };
        assert_eq!(
            s.services.fiat_currency, "cad",
            "the currency change took effect in the wallet's settings"
        );
    }

    // The theme: clicking Dark applies at once (the `Theme` global flips)
    // and round trips through gui.toml.
    by_label(running.app.as_ref(), "Dark", AccessibleRole::Button)
        .mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        running.app.global::<rl_gui::Settings>().get_theme_choice(),
        1,
        "dark selected"
    );
    assert!(
        running.app.global::<rl_gui::Theme>().get_dark(),
        "dark applies at once"
    );
    let reloaded = GuiConfig::load(&dir).expect("gui.toml reload");
    assert_eq!(
        reloaded.theme,
        Theme::Dark,
        "the theme round trips through gui.toml"
    );

    stop_app(running);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Journey 6: restore → cancel → the paused banner (fresh dir, node-less)

#[test]
fn journey_restore_cancel_keeps_the_wallet_and_pauses_the_scan() {
    let _lock = CORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    init_no_event_loop();

    let dir = temp_dir("journeys-restore");
    let cfg = regtest_cfg(dir.clone());

    let running = bootstrap(&cfg).expect("bootstrap runs the real wiring");
    set_window(running.app.as_ref(), 1024.0, 900.0);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            v.route(),
            Screen::OnboardingWelcome,
            "a fresh dir opens on the welcome screen"
        );
    }

    // Restore through the welcome's button (P6-X165's "Seed word restore").
    find(running.app.as_ref(), "Seed word restore").mock_single_click(PointerEventButton::Left);
    pump(&running, |v| v.route() == Screen::OnboardingRestore);

    // The words (the BIP39 vector), checked as typed through Core — a
    // local validation, no node needed.
    find(running.app.as_ref(), "Your 12 or 24 words").set_accessible_value(GOOD_WORDS);
    flush();
    pump(&running, |v| v.onboarding_restore().words_ok());

    // Name + vault password (twice), Private mode, submit.
    find(running.app.as_ref(), "Wallet name").set_accessible_value("restore-journey");
    find(running.app.as_ref(), "Vault password").set_accessible_value(PASSWORD);
    find(running.app.as_ref(), "Repeat the password").set_accessible_value(PASSWORD);
    flush();
    find(running.app.as_ref(), "Private").mock_single_click(PointerEventButton::Left);
    flush();
    find(running.app.as_ref(), "Restore wallet").mock_single_click(PointerEventButton::Left);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            v.onboarding_restore().restore_in_flight(),
            "the restore submitted"
        );
    }

    // Cancel IMMEDIATELY (no pump between the two clicks, the
    // tests/ui_onboarding_restore.rs shape): the scan pauses
    // (`LiveDriver::cancel_scan` — never the shutdown flag), the vault
    // work finishes in Core regardless.
    find(running.app.as_ref(), "Cancel").mock_single_click(PointerEventButton::Left);
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!v.onboarding_restore().restore_in_flight());
        assert_eq!(
            v.onboarding_restore().error(),
            "Restore cancelled — your words were cleared"
        );
        assert!(
            !v.onboarding_restore().created(),
            "convergence waits for the stale result"
        );
    }

    // The Core finishes the vault work (local — no node needed: the scan
    // stalls on the dead peer, exactly like a live env before it syncs).
    // When the stale result lands, the app converges on the wallet: route
    // Home with the paused banner, the lock mirroring Core's unlock.
    let wallet_file = dir
        .join("regtest")
        .join("wallets")
        .join("restore-journey.sqlite");
    pump_deadline(
        &running,
        "convergence on the paused wallet",
        Duration::from_secs(60),
        |v| v.onboarding_restore().created() && v.route() == Screen::Home,
    );
    {
        let v = running.app_vm.lock().unwrap_or_else(|p| p.into_inner());
        assert!(v.is_unlocked(), "the lock mirrors Core's unlock state");
        assert!(v.home().paused_scan(), "Home carries the paused banner");
    }
    assert!(wallet_file.exists(), "the vault work completed in Core");
    ElementHandle::find_by_accessible_label(running.app.as_ref(), "Scan paused")
        .next()
        .expect("the paused banner renders on Home");

    stop_app(running);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// The fake `ReviewDoor` (the journey 4 recording door — the
// tests/ui_send_form.rs pattern): records the draft requests and completes
// them the way the real `CoreDoor` would for the node-less empty wallet —
// `InsufficientFunds`, so the error rides the result channel as the toast
// (the other calls are no-ops: the confirm path is a closed lane and never
// runs here — the journey ends at Next).

#[derive(Default)]
struct FakeDoor {
    draft_reqs: Mutex<Vec<SendRequest>>,
}

impl FakeDoor {
    fn requests(&self) -> Vec<SendRequest> {
        self.draft_reqs.lock().unwrap().clone()
    }
}

impl ReviewDoor for FakeDoor {
    fn draft_send(
        &self,
        req: SendRequest,
        on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
        let required_sats = match req.amount {
            SendAmount::Sats(sats) => sats,
            SendAmount::FeeIncluded(sats) => sats, // the total (fee rides in it)
            // The form's spendable line is the only available number
            // node-less; journey 4 sends a fixed amount.
            SendAmount::Max => SPENDABLE_SATS,
        };
        self.draft_reqs.lock().unwrap().push(req);
        // The wallet on disk holds no coins (nothing can be funded
        // node-less): the draft fails exactly as the real door would.
        on_done(Err(CoreError::InsufficientFunds {
            required_sats,
            available_sats: 0,
        }));
    }

    fn draft_asset_send(
        &self,
        _req: AssetSendRequest,
        _on_done: Box<dyn FnOnce(Result<Draft, CoreError>) + Send + 'static>,
    ) {
    }

    fn confirm(
        &self,
        _id: DraftId,
        _password: SecretString,
        _on_done: Box<dyn FnOnce(Result<Txid, CoreError>) + Send + 'static>,
    ) {
    }
}
