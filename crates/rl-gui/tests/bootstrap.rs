//! One bootstrap for the binary and the tests (Fable 030): boot the REAL
//! wiring `main.rs` used to build by hand on a fresh regtest temp dir with a
//! dead `connect` entry (NO node), and check what no test could reach before
//! — the app lands on today's first route, the handle answers `snapshot`,
//! [`RunningApp::tick`] drains the pump's initial snapshot into the VM, and
//! stopping the [`RunningApp`] stops the Core within the PLAN §4.5 bound
//! (5 s).
//!
//! One process handles one `Core` (the runtime slot is global), so the whole
//! bootstrap lifecycle runs in a single test (the same shape as
//! `tests/core_handle.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use i_slint_backend_testing::init_no_event_loop;
use rl_core::Chain;
use rl_core::api::SyncPhase;
use rl_gui::bootstrap::bootstrap;
use rl_gui::config::GuiConfig;
use rl_gui::vm::router::Screen;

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

/// The full bootstrap lifecycle, node-less (Fable 030).
#[test]
fn bootstrap_boots_the_real_wiring_and_stops_within_the_bound() {
    init_no_event_loop();

    // A fresh regtest data dir + gui config with a dead connect entry.
    let dir = temp_dir("bootstrap");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.network = Chain::Regtest;
    cfg.connect = vec![("127.0.0.1".to_string(), dead_port())];

    // The whole wiring in one call — driver, handle, app + VMs, send/asset
    // flows, preview door, pump, initial snapshot, tick, close handler.
    let running = bootstrap(&cfg).expect("bootstrap runs the real wiring");

    // 1. Today's first route: a fresh data dir has no wallet, so the app
    //    starts on onboarding (P5-FX-001 changes the first route — this
    //    assertion tracks it).
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingCreate);
    }

    // 2. The handle answers `snapshot` through the door (the ledger-read
    //    path). Unlike `handle_lifecycle_no_node` (which never spawns the
    //    driver's threads), this bootstrap starts them, so a fresh dir has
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

    // 3. `tick()` runs the same body as the 200 ms timer: it drains the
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
    // The VM saw it too (the home card reads the first snapshot; without a
    // wallet the route stays on onboarding).
    {
        let vm = running.app_vm.lock().expect("vm lock");
        assert_eq!(vm.route(), Screen::OnboardingCreate);
    }

    // 4. Stopping the RunningApp stops the Core within the PLAN §4.5 bound.
    let probe = running.handle.clone();
    let started = Instant::now();
    running.stop();
    let elapsed = started.elapsed();
    assert!(
        probe.stop_flag().is_none(),
        "the driver is still running after stop"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "stopping the app took {elapsed:?} (bound: 5 s)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
