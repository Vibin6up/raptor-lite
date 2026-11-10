//! `CoreHandle` threading (P5-A1-1 decision 2 + test list) and the event
//! pump (decision 3) — NO node: a fresh regtest data dir starts the `Core`
//! locally (no peers), and the pump tests use a fake broadcast source.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{CoreConfig, CoreError, Event, SyncPhase};
use rl_core::driver::LiveDriver;
use rl_core::{BlockHash, Chain};
use rl_gui::core_handle::CoreHandle;
use rl_gui::events::{self, UiFlush};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!(
        "rl-gui-handle-{tag}-{}-{nanos}",
        std::process::id()
    ));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

fn regtest_cfg(data_dir: PathBuf) -> CoreConfig {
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

/// One process handles one `Core` (the runtime slot is global), so the whole
/// handle lifecycle runs in a single test: snapshot through the door, a
/// panicking call, a `receive_address` precondition violation, then `stop`.
#[test]
fn handle_lifecycle_no_node() {
    let dir = temp_dir("lifecycle");
    // A fake endpoint: regtest has no embedded seeds, so `LiveDriver::start`
    // needs a non-empty connect list. Nothing dials it — this test never
    // spawns the driver's startup/pump threads.
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // 1. `snapshot` goes through the door (the ledger-read path): the fresh
    //    data dir is in the initial idle state.
    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let Ok(Ok(snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("snapshot result did not arrive");
    };
    assert_eq!(snap.sync.phase, SyncPhase::Idle);
    assert_eq!(snap.sync.height, 0);

    // 2. A panicking call arrives as an ERROR VALUE: `CoreError::Other` with
    //    the panic message, not a dead thread.
    let (tx, rx) = mpsc::channel();
    handle.call(
        |_core, _rt| {
            panic!("boom-test-42");
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    let res: Result<u32, CoreError> = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("panic-call result arrives");
    let Err(CoreError::Other(msg)) = res else {
        panic!("expected CoreError::Other, got {res:?}");
    };
    assert!(msg.contains("boom-test-42"), "message: {msg}");

    // 3. `receive_address` without an open wallet: the frozen API panics with
    //    the typed message; the handle's catch_unwind converts it.
    let (tx, rx) = mpsc::channel();
    handle.receive_address(None, move |res| {
        let _ = tx.send(res);
    });
    let res = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("receive_address result arrives");
    let Err(CoreError::Other(msg)) = res else {
        panic!("expected CoreError::Other, got {res:?}");
    };
    assert!(msg.contains("precondition violated"), "message: {msg}");

    // 4. `stop` joins the command thread and shuts the (node-less) Core down.
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fake event source drives the pump: 1,000 events → ≤ 10 flushes/s with
/// the latest values kept (Tips coalesce), and every Warning arrives in
/// order. The burst is sent up-front: the coalescer must fold it into a
/// handful of flushes (NOT one per event), which is exactly the throttle.
#[test]
fn pump_throttles_and_keeps_latest() {
    let (tx, rx) = tokio::sync::broadcast::channel(4096); // no `Lagged` in this test
    let flushed = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let lags = Arc::new(AtomicUsize::new(0));

    let f1 = Arc::clone(&flushed);
    let c1 = Arc::clone(&count);
    let l1 = Arc::clone(&lags);
    let pump = events::spawn_pump(
        rx,
        move || {
            l1.fetch_add(1, Ordering::SeqCst);
        },
        move |flush: UiFlush| {
            c1.fetch_add(1, Ordering::SeqCst);
            f1.lock().unwrap_or_else(|p| p.into_inner()).push(flush);
        },
    )
    .expect("pump spawns");

    // The workload: 1,000 events — Tips coalesce (latest kept), 50 Warnings
    // queue (never collapsed).
    for i in 0..1000u32 {
        if i % 20 == 0 {
            tx.send(Event::Warning(rl_core::api::CoreWarning::Message(format!(
                "w-{i}"
            ))))
            .expect("a receiver is subscribed");
        }
        tx.send(Event::Tip {
            height: i,
            hash: BlockHash::ZERO,
            chainlocked: i % 7 == 0,
        })
        .expect("a receiver is subscribed");
    }

    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1300) {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(tx); // the sender side closing ends the pump after the final drain
    pump.join().expect("pump joins");

    let guard = flushed.lock().unwrap_or_else(|p| p.into_inner());
    let n = count.load(Ordering::SeqCst);
    // The throttle: 1,000 events must NOT produce 1,000 flushes. Over the
    // ~1.3 s window the ≤ 10/s cadence bounds the count (with slack for the
    // first immediate flush and the closing drain).
    assert!(
        n <= 17,
        "{n} flushes for 1,000 events in ~1.3 s breaks the 10/s bound"
    );
    assert!(n >= 1, "expected at least one flush, saw {n}");
    assert!(
        n < 100,
        "the coalescer collapsed far too little ({n} flushes)"
    );
    // No `Lagged` with a 4096-deep channel.
    assert_eq!(lags.load(Ordering::SeqCst), 0);

    // Latest kept: the last delivered Tip is the last one sent.
    let last_tip = guard
        .iter()
        .rev()
        .find_map(|f| f.tip)
        .expect("some flush carried a tip");
    assert_eq!(last_tip.height, 999);
    assert!(!last_tip.chainlocked);

    // Every Warning arrived, in order (never collapsed) — 50 of them.
    let mut seen: Vec<String> = Vec::new();
    for f in guard.iter() {
        for w in &f.warnings {
            if let rl_core::api::CoreWarning::Message(m) = w {
                seen.push(m.clone());
            }
        }
    }
    let want: Vec<String> = (0..1000u32).step_by(20).map(|i| format!("w-{i}")).collect();
    assert_eq!(seen, want, "warnings must arrive in order, uncollapsed");
}

/// A lagging receiver (a tiny channel) fires the `on_lag` hook — the
/// re-read point (decision 3) — and the pump keeps delivering what comes.
#[test]
fn pump_lagged_fires_the_reread_hook() {
    let (tx, rx) = tokio::sync::broadcast::channel(4); // force `Lagged`
    let lags = Arc::new(AtomicUsize::new(0));
    let count = Arc::new(AtomicUsize::new(0));
    let lags_pump = Arc::clone(&lags);
    let count_pump = Arc::clone(&count);
    let pump = events::spawn_pump(
        rx,
        move || {
            lags_pump.fetch_add(1, Ordering::SeqCst);
        },
        move |_flush: UiFlush| {
            count_pump.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect("pump spawns");

    for i in 0..50u32 {
        // The pump cannot drain this fast into a 4-deep channel.
        let _ = tx.send(Event::BalanceChanged(rl_core::api::Balances {
            confirmed_sats: u64::from(i),
            unconfirmed_sats: 0,
            future_locked_sats: 0,
        }));
    }
    std::thread::sleep(Duration::from_millis(300));
    drop(tx);
    pump.join().expect("pump joins");

    assert!(
        lags.load(Ordering::SeqCst) >= 1,
        "expected at least one Lagged re-read"
    );
    assert!(count.load(Ordering::SeqCst) >= 1, "pump still delivers");
}
