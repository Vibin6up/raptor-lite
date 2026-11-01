//! P3-B4-9 acceptance: `spv_startup` runs the PLAN §5.2 sequence against
//! the process slot without deadlocking and without stalling
//! `Core::snapshot`.
//!
//! Regression shape (pre-fix): `spv_startup` held the process-wide slot
//! mutex through `startup`, while the production `RuntimeWatch::watch`
//! re-enters `with_runtime` for every `watch()` call — the non-reentrant
//! lock deadlocked on the first use and would have blocked the CLI's
//! snapshot poll (`Core::snapshot`) for the whole startup. This test
//! drives `spv_startup` on its own thread (the CLI shape — `LiveNet`
//! blocks a runtime of its own, so it must stay out of the CLI's tokio
//! context) against a fake side and asserts:
//!
//! - it completes within the deadline (a deadlock trips it),
//! - `Core::snapshot` keeps returning while the sequence runs,
//! - the runtime is put back in the slot: a second call is an immediate
//!   no-op `Ok`, and the snapshot reports steady state.
//!
//! No wallet is needed: an empty watch set skips the scan/mempool phases,
//! but `RuntimeWatch::watch` is still called once — exactly the
//! re-entry that deadlocked before the fix.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_core::spv::{ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide};
use rl_core::{
    Chain,
    api::{Core, CoreConfig, SyncPhase},
    set_spv_side, spv_startup,
};
use rl_primitives::hash::Hash256;
use rl_spv::bloom::policy::WatchSet;

/// A trivial side: fixed tip 42, SML to tip − 8, spork-free, one chainlock
/// at height 40, live. `headers` sleeps 1.5 s so the snapshot poll below
/// is guaranteed to tick while the sequence runs.
#[derive(Clone, Default)]
struct FakeSide {
    headers_calls: Arc<Mutex<u32>>,
}

impl SpvSide for FakeSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        *self.headers_calls.lock().unwrap() += 1;
        std::thread::sleep(Duration::from_millis(1500));
        Ok(HeaderPhase {
            tip: 42,
            hash: Hash256::of(&[7u8; 32]),
            pow_verified_through: 42,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip - 8)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(40),
            live: true,
        })
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: 42,
            events: Vec::<SpvEvent>::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase {
            events: Vec::<SpvEvent>::new(),
        })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// Fresh temp data dir for this process (never reused across runs).
fn data_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-core-spv-startup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn spv_startup_reaches_steady_without_deadlocking_or_stalling_snapshots() {
    let dir = data_dir();
    let core: Arc<Core> = Arc::new(
        Core::start(CoreConfig {
            data_dir: dir,
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        })
        .expect("core starts on a fresh data dir"),
    );
    let side = FakeSide::default();
    set_spv_side(Arc::new(side.clone())).expect("spv side wires");

    // Snapshot poll (the CLI loop shape) on its own thread: it must keep
    // returning while the sequence runs (pre-fix the slot lock was held
    // through `startup`, so a poll would sit behind the startup's own
    // re-entry deadlock).
    let poll_stop = Arc::new(AtomicBool::new(false));
    let poll_count = Arc::new(AtomicU32::new(0));
    let (poll_core, poll_count_t, poll_stop_t) =
        (Arc::clone(&core), poll_count.clone(), poll_stop.clone());
    let poller = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !poll_stop_t.load(Ordering::SeqCst) && Instant::now() < deadline {
            poll_core.snapshot();
            poll_count_t.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    // The startup driver on its own thread; the main thread waits on the
    // channel with a deadline so a deadlock fails the test instead of
    // hanging the suite.
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let driver = std::thread::spawn(move || {
        let res = spv_startup();
        let _ = tx.send(res.map_err(|e| e.to_string()));
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            panic!("spv_startup failed: {e}");
        }
        Err(_) => {
            panic!("spv_startup did not finish in 30 s — slot-lock deadlock regression?");
        }
    }
    driver.join().expect("the startup driver thread ends");
    assert_eq!(
        *side.headers_calls.lock().unwrap(),
        1,
        "the headers phase ran exactly once"
    );

    // The runtime is back in the slot: a second call is an immediate
    // no-op (already started), and the snapshot reports steady state.
    let fast = Instant::now();
    spv_startup().expect("second spv_startup is a no-op Ok");
    assert!(
        fast.elapsed() < Duration::from_millis(500),
        "the second call must not rerun the sequence"
    );

    poll_stop.store(true, Ordering::SeqCst);
    poller.join().expect("the poller thread ends");
    assert!(
        poll_count.load(Ordering::SeqCst) > 1,
        "the snapshot poll must tick while startup runs"
    );
    let snap = core.snapshot();
    assert_eq!(
        snap.sync.phase,
        SyncPhase::SteadyState,
        "steady state after startup: {snap:?}"
    );
    assert_eq!(snap.sync.height, 42);
    // Startup must publish the tip itself (P3-B4-9): the side reports
    // phases, not `SpvEvent::Tip`, so without this emission the snapshot's
    // tip fields would sit at their zero defaults for the whole run.
    assert_eq!(snap.tip_height, 42);
    assert_eq!(snap.tip_hash, Hash256::of(&[7u8; 32]));
    assert!(
        !snap.tip_chainlocked,
        "chainlock is at 40, the tip is at 42"
    );

    // Last handle in: consume it for the async shutdown.
    let core = match Arc::try_unwrap(core) {
        Ok(c) => c,
        Err(_) => panic!("the poller still holds a handle after join"),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.shutdown());
}
