//! One bootstrap for the binary and the tests (Fable 030 + P5-FX-001): boot
//! the REAL wiring `main.rs` used to build by hand on a fresh regtest temp
//! dir with a dead `connect` entry (NO node), and check what no test could
//! reach before — the app lands on today's first route, the handle answers
//! `snapshot`, [`RunningApp::tick`] drains the pump's initial snapshot into
//! the VM, and stopping the [`RunningApp`] stops the Core within the PLAN
//! §4.5 bound (5 s).
//!
//! P5-FX-001 (Fable 001) extends the same lifecycle: a wallet created on the
//! data dir through the real door means the NEXT bootstrap opens on the lock
//! screen (its only stack entry) — a wrong password stays on the lock screen
//! with the field cleared, a right one lands on Home, and Escape on Home
//! stays on Home (Home is the new root, nothing pops back to the lock).
//!
//! P5-FX-003 (Fable 003) adds the restart steps: a restart THROUGH THE
//! RUNNING APP'S HANDLE re-runs the handle's pump wiring against the NEW
//! Core — one `tick()` drains the hook's snapshot flush into the VM (the VM
//! has the new Core's snapshot) — and the network screen's "Reconnecting…"
//! (set by a network save) also clears on that snapshot flush.
//!
//! One process handles one `Core` (the runtime slot is global), so the whole
//! bootstrap lifecycle runs in a single test (the same shape as
//! `tests/core_handle.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CreateWallet, SecretString, SyncPhase};
use rl_gui::bootstrap::{RunningApp, bootstrap};
use rl_gui::config::GuiConfig;
use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password for this test's wallet (a test constant, never printed).
const WORD: &str = "bootstrap-lock-vault";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!(
        "rl-gui-bootstrap-{tag}-{}-{nanos}",
        std::process::id()
    ));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

/// A port nothing listens on: bind to 0 (the OS picks a free port), take the
/// number, drop the listener. The driver's startup threads dial it and keep
/// failing — the dead-`connect` pattern of `tests/core_handle.rs`
/// (`handle_lifecycle_no_node`), chosen dynamically so it can never collide
/// with a live regtest harness port.
fn dead_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a throwaway port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// One Escape keypress through the window (pattern: the testing backend has
/// no real keyboard — `window().dispatch_event(KeyPressed)`).
fn escape(app: &rl_gui::App) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
}

/// Drive the 200 ms tick by hand until `pred` holds (or the deadline): each
/// tick drains the pump's flushes into the VM and one Core result (including
/// the unlock outcome), exactly the body of the repeating timer.
fn pump_until(running: &RunningApp, pred: impl Fn(&rl_gui::vm::AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        running.tick();
        let done = {
            let v = running.app_vm.lock().expect("vm lock");
            pred(&v)
        };
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until: the expected state was not reached within 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The full bootstrap lifecycle, node-less (Fable 030 + P5-FX-001): fresh
/// dir → onboarding; create on the dir through the real door and stop → the
/// next bootstrap opens on the lock screen; wrong password stays locked with
/// the field cleared; a right one lands on Home, and Escape on Home stays.
#[test]
fn bootstrap_lifecycle_and_lock_first_route() {
    init_no_event_loop();

    // A fresh regtest data dir + gui config with a dead connect entry.
    let dir = temp_dir("bootstrap");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.network = Chain::Regtest;
    cfg.connect = vec![("127.0.0.1".to_string(), dead_port())];

    // ── 1. Today's first route on a FRESH dir: no wallet, so the app starts
    //    on onboarding (P5-FX-001: the route is the wallet's state read from
    //    the runtime slot).
    let running = bootstrap(&cfg).expect("bootstrap runs the real wiring");
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingCreate);
    }

    // ── 2. The handle answers `snapshot` through the door (the ledger-read
    //    path). The driver's startup threads are running, so a fresh dir has
    //    already moved toward `Headers` by the time the snapshot is read —
    //    the phase is one of the two pre-scan states, and with a dead peer
    //    nothing was ever persisted (height stays 0).
    {
        let (tx, rx) = mpsc::channel();
        running.handle.snapshot(move |res| {
            let _ = tx.send(res);
        });
        let Ok(Ok(snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("snapshot result did not arrive");
        };
        assert!(
            matches!(snap.sync.phase, SyncPhase::Idle | SyncPhase::Headers),
            "phase {:?} with a fresh dir and a dead peer",
            snap.sync.phase
        );
        assert_eq!(snap.sync.height, 0);
    }

    // ── 3. `tick()` runs the same body as the 200 ms timer: it drains the
    //    pump's flushes into the VM and the `latest` slot. The initial
    //    snapshot posts through the pump channel, so a bounded tick loop has
    //    to deliver it (under this backend the repeating timer never fires —
    //    the test drives the clock itself).
    let deadline = Instant::now() + Duration::from_secs(30);
    while running.latest.lock().expect("latest lock").is_none() && Instant::now() < deadline {
        running.tick();
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        running.latest.lock().expect("latest lock").is_some(),
        "the initial snapshot never reached the latest slot"
    );
    // The VM saw it too (without a wallet the route stays on onboarding).
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingCreate);
    }

    // ── 4. Create a wallet on the data dir THROUGH THE REAL DOOR (the Core
    //    API the GUI uses): the next launch must see it.
    {
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, rt| {
                rt.block_on(core.create_wallet(CreateWallet {
                    name: "bootstrap".to_owned(),
                    password: SecretString::new(WORD.to_owned()),
                    passphrase: None,
                }))
            },
            move |res| {
                let _ = tx.send(res);
            },
        );
        let res = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("create result arrives");
        assert!(res.is_ok(), "create_wallet through the door: {res:?}");
    }

    // Stop the first app within the PLAN §4.5 bound.
    {
        let probe = running.handle.clone();
        let started = Instant::now();
        running.stop();
        assert!(
            probe.stop_flag().is_none(),
            "the driver is still running after stop"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stopping the app took {:?} (bound: 5 s)",
            started.elapsed()
        );
    }

    // ── 5. The NEXT bootstrap on the SAME dir: a wallet exists → the lock
    //    screen is the only stack entry (Fable 001 — before, this launch
    //    showed "Create a wallet" and Create answered "a wallet already
    //    exists").
    let running = bootstrap(&cfg).expect("second bootstrap runs the real wiring");
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(
            vm.route(),
            Screen::Lock,
            "a wallet opens on the lock screen"
        );
        assert!(!vm.is_unlocked(), "the restarted Core starts locked");
    }

    // The lock field and the Unlock button, by their accessible labels.
    let pw = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Password")
        .next()
        .expect("the password field");
    let unlock = ElementHandle::find_by_accessible_label(running.app.as_ref(), "Unlock")
        .next()
        .expect("the Unlock button");

    // ── 6. WRONG password: type it, press the unlock element → still on the
    //    lock screen, the error line shows and the field is cleared (focus
    //    stays in the field; under the testing backend the nested focus call
    //    drops window focus — the field's value is what we assert here).
    pw.set_accessible_value("definitely-wrong");
    unlock.mock_single_click(PointerEventButton::Left);
    pump_until(&running, |v| {
        !v.unlock_in_flight() && v.route() == Screen::Lock
    });
    assert_eq!(
        running.app.global::<rl_gui::Lock>().get_error().as_str(),
        "Wrong password"
    );
    assert_eq!(
        running.app.global::<rl_gui::Lock>().get_password().as_str(),
        "",
        "a wrong password clears the field"
    );
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::Lock);
        assert!(!vm.is_unlocked());
    }

    // ── 7. RIGHT password: the unlock element again → Home.
    pw.set_accessible_value(WORD);
    unlock.mock_single_click(PointerEventButton::Left);
    pump_until(&running, |v| v.route() == Screen::Home);
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::Home);
        assert!(vm.is_unlocked());
    }

    // ── 8. Escape on Home STAYS on Home: the unlock made Home the NEW ROOT
    //    (P5-FX-001), so there is no lock screen to pop back to. (A toast on
    //    screen would take the first Escape — dismiss it first, then check
    //    the route.)
    if running.app.get_toast_visible() {
        escape(&running.app);
    }
    escape(&running.app);
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(
            vm.route(),
            Screen::Home,
            "Escape on the new root stays on Home"
        );
    }

    // ── 8b. Fable 003 (P5-FX-003): restart THROUGH THE RUNNING APP'S HANDLE
    //    (the Fast-restore / network-save shape). The handle re-runs its pump
    //    wiring against the NEW Core — one `tick()` drains the hook's
    //    snapshot flush into the VM (the bus does not replay; with a dead
    //    peer nothing emits events, so only that flush can refill the slot).
    {
        let (tx, rx) = mpsc::channel();
        running.handle.restart(cfg.to_core_config(), move |res| {
            let _ = tx.send(res);
        });
        let res = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("restart result arrives");
        assert!(res.is_ok(), "restart through the handle: {res:?}");
        // The restarted Core is a fresh generation: it starts locked
        // (Fable 001), unlike the unlocked one that just went down.
        let (tx, rx) = mpsc::channel();
        running.handle.call(
            |core, _rt| core.wallet_status(),
            move |res| {
                let _ = tx.send(res);
            },
        );
        let Ok(Ok(status)) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("wallet status did not arrive");
        };
        assert!(
            status.exists && !status.unlocked,
            "the restarted Core is fresh and locked"
        );
        // Reset the handoff slot: whatever refills it next can only be the
        // NEW Core's snapshot flush (the old pump exited with its bus).
        *running.latest.lock().expect("latest lock") = None;
        let latest = Arc::clone(&running.latest);
        pump_until(&running, |_| latest.lock().expect("latest lock").is_some());
        let flush = running
            .latest
            .lock()
            .expect("latest lock")
            .clone()
            .expect("the snapshot flush refilled the slot");
        assert!(
            flush.sync.is_some() && flush.peers.is_some() && flush.balances.is_some(),
            "the flush carries the new Core's full state"
        );
        {
            let vm = running.app_vm.lock().expect("vm lock");
            assert!(
                vm.home().sync().is_some(),
                "the VM has the new Core's snapshot"
            );
        }
    }

    // ── 8c. Fable 003 (item 2): the network screen's "Reconnecting…" — set
    //    by a network save — ALSO clears on that snapshot flush: the flush
    //    carries `sync`, so the Fable 043 predicate fires without a `Sync`
    //    event following (node-less: none ever will).
    {
        {
            let mut v = running.app_vm.lock().expect("vm lock");
            v.on_save_network();
        }
        {
            let v = running.app_vm.lock().expect("vm lock");
            assert!(
                v.settings().restarting(),
                "Reconnecting… is up while the restart runs"
            );
        }
        pump_until(&running, |v| !v.settings().restarting());
        {
            let v = running.app_vm.lock().expect("vm lock");
            assert!(
                !v.settings().restarting(),
                "the snapshot flush cleared Reconnecting…"
            );
        }
    }

    // ── 9. Stopping the (unlocked) app stops the Core within the bound.
    let probe = running.handle.clone();
    let started = Instant::now();
    running.stop();
    assert!(
        probe.stop_flag().is_none(),
        "the driver is still running after stop"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stopping the app took {:?} (bound: 5 s)",
        started.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
