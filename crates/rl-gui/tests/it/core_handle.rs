//! `CoreHandle` threading (P5-A1-1 decision 2 + test list) and the event
//! pump (decision 3) — NO node: a fresh regtest data dir starts the `Core`
//! locally (no peers), and the pump tests use a fake broadcast source.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// Serializes every test here that starts a `Core`: the runtime slot is
/// process-global (one `Core` per process), so two `LiveDriver::start`s in
/// parallel threads of this binary would race it ("core is already
/// started"). The fake-source pump tests never touch the slot and need no
/// guard.
static CORE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

fn core_lock() -> std::sync::MutexGuard<'static, ()> {
    CORE_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// One process handles one `Core` (the runtime slot is global), so the whole
/// handle lifecycle runs in a single test: snapshot through the door, a
/// panicking call, a `receive_address` precondition violation, then `stop`.
#[test]
fn handle_lifecycle_no_node() {
    let _guard = core_lock();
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

/// The process's OS thread count (`/proc/self/task`; the gate runs on
/// Linux — the same precedent as `rl-p2p`'s alloc-bounds test).
#[allow(clippy::expect_used, clippy::unwrap_used)] // test helper panics on failure (clippy.toml intent)
fn thread_count() -> usize {
    let mut n = 0;
    for entry in std::fs::read_dir("/proc/self/task").expect("read /proc/self/task") {
        entry.expect("task dir entry");
        n += 1;
    }
    n
}

/// The bound for waiting on the runtime's workers to exit after `stop`
/// (PLAN's closing-window bound).
const JOIN_BOUND_FOR_TEST: Duration = Duration::from_secs(5);

/// P6-A2i (Fable 022 item 5): the door keeps ONE long-lived runtime —
/// around 100 calls the process's thread count stays put (the old
/// per-call build spawned and joined two worker threads per call,
/// snapshot and pure DB reads included). A sampler busy-reads the count
/// while the calls run: a per-call runtime's workers appear (+2) only
/// while a call is in flight, so the peak is the tell; the shared
/// runtime's workers are already in the baseline.
#[test]
fn one_runtime_for_all_calls() {
    let _guard = core_lock();
    let dir = temp_dir("one-runtime");
    // A fake endpoint: regtest has no embedded seeds, so `LiveDriver::start`
    // needs a non-empty connect list. Nothing dials it — this test never
    // spawns the driver's startup/pump threads.
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // One warm-up call first: the runtime's workers are in the baseline
    // either way (tokio may start them lazily at the first `block_on`).
    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let Ok(Ok(_snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the warm-up snapshot did not arrive");
    };
    let baseline = thread_count();

    // Sampler: busy-read the count while the 100 calls run.
    let peak = Arc::new(AtomicUsize::new(baseline));
    let stop_sampler = Arc::new(AtomicBool::new(false));
    let sample_peak = Arc::clone(&peak);
    let stop_sample = Arc::clone(&stop_sampler);
    let sampler = std::thread::Builder::new()
        .name("thread-count-sampler".into())
        .spawn(move || {
            while !stop_sample.load(Ordering::SeqCst) {
                let n = thread_count();
                let _ = sample_peak.fetch_max(n, Ordering::SeqCst);
            }
        })
        .expect("sampler spawns");

    // ~100 calls through the door — snapshots (the cheap DB-read path).
    for _ in 0..99 {
        let (tx, rx) = mpsc::channel();
        handle.snapshot(move |res| {
            let _ = tx.send(res);
        });
        let Ok(Ok(_snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
            panic!("snapshot result did not arrive");
        };
    }
    stop_sampler.store(true, Ordering::SeqCst);
    sampler.join().expect("sampler joins");

    // No runtime build was observed mid-call (+1 slack for a stray).
    let peak_seen = peak.load(Ordering::SeqCst);
    assert!(
        peak_seen <= baseline + 1,
        "thread count peaked at {peak_seen} (baseline {baseline}): a runtime was being built per call"
    );
    // No net growth after the calls (the old code's workers were joined
    // back down, so both shapes sit flat here — the peak is the tell).
    let after = thread_count();
    assert!(
        after <= baseline + 1,
        "thread count grew to {after} (baseline {baseline}) across the calls"
    );

    // The runtime dies with the handle: `stop` ends the command thread and
    // this drop releases the last reference, so its workers are gone (wait
    // for the condition; the 5 s bound is PLAN's closing-window bound).
    handle.stop();
    let deadline = Instant::now() + JOIN_BOUND_FOR_TEST;
    loop {
        let reclaimed = thread_count();
        if reclaimed <= baseline || Instant::now() >= deadline {
            assert!(
                reclaimed <= baseline,
                "after stop the runtime's workers must be gone (baseline {baseline}), got {reclaimed}"
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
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
            agreed: true,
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
            maturing_sats: 0,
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

/// Fable 003 (P5-FX-003): the event pump is a function of the handle.
/// Node-less (NO driver threads — the `Core` never emits an event), so the
/// only thing that can ever reach the flush channel is the wiring's
/// snapshot flush: it must arrive on attach — WITH NO EVENT — and it must
/// arrive AGAIN after a `restart`, against the NEW `Core`'s bus (the old
/// pump exits with the old bus; the handle re-runs the wiring itself).
#[test]
fn pump_follows_a_restart() {
    let _guard = core_lock();
    let dir = temp_dir("restart");
    // A fake endpoint: regtest has no embedded seeds, so `LiveDriver::start`
    // needs a non-empty connect list. Nothing dials it — this test never
    // relies on the driver's startup/pump threads emitting (the restart
    // respawns them; the assertion below is about the GUI pump, not theirs).
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // The app's wiring (the bootstrap shape): subscribe the pump, deliver
    // every flush over an mpsc the test reads, post the snapshot flush
    // through the handle's door.
    let (tx, rx) = mpsc::channel::<UiFlush>();
    let attach_tx = tx.clone();
    let deliver_tx = tx.clone();
    let snap_tx = tx;
    handle.attach_pump(move |h: &CoreHandle| {
        // Per-call clones (the wiring re-runs after every restart).
        let lag_h = h.clone();
        let lag = attach_tx.clone();
        let pump_deliver = deliver_tx.clone();
        let snap_flush = snap_tx.clone();
        let pump = events::spawn_pump(
            h.subscribe(),
            move || {
                let hh = lag_h.clone();
                let t = lag.clone();
                hh.snapshot(move |res| match res {
                    Ok(snap) => {
                        let _ = t.send(events::snapshot_to_flush(snap));
                    }
                    Err(e) => tracing::error!("test: lag recovery snapshot failed: {e}"),
                });
            },
            move |flush: UiFlush| {
                let _ = pump_deliver.send(flush);
            },
        );
        if let Err(e) = pump {
            panic!("test: the pump failed to spawn: {e}");
        }
        h.snapshot(move |res| match res {
            Ok(snap) => {
                let _ = snap_flush.send(events::snapshot_to_flush(snap));
            }
            Err(e) => tracing::error!("test: snapshot flush failed: {e}"),
        });
    });

    // 1. The snapshot flush arrives WITH NO EVENT: no driver thread runs, so
    //    the bus never saw an event — only the wiring's flush can be here.
    let Ok(flush) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the initial snapshot flush did not arrive");
    };
    assert_eq!(
        flush.sync.map(|s| s.phase),
        Some(SyncPhase::Idle),
        "a fresh node-less Core sits at Idle"
    );
    assert!(
        flush.warnings.is_empty() && flush.txs.is_empty(),
        "no ordered kinds without events"
    );

    // 2. `restart`: the old `Core` (and the old pump's bus) is dropped, a
    //    fresh `Core` comes up. The handle re-runs the wiring against it.
    let (done_tx, done_rx) = mpsc::channel();
    handle.restart(regtest_cfg(dir.clone()), move |res| {
        let _ = done_tx.send(res);
    });
    let res = done_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("restart result arrives");
    assert!(res.is_ok(), "restart: {res:?}");

    // 3. Within 1 s of the restart: a flush carrying the NEW Core's state
    //    reaches the channel. With no events on a node-less bus, the hook's
    //    snapshot flush is the guaranteed carrier (the bus does not replay);
    //    a `Sync` event from the respawned startup thread may ride along.
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut saw_new_state = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Ok(flush) = rx.recv_timeout(left)
            && let Some(s) = flush.sync
        {
            assert_eq!(s.height, 0, "no peers, nothing synced");
            assert!(
                matches!(s.phase, SyncPhase::Idle | SyncPhase::Headers),
                "phase {:?} after a node-less restart",
                s.phase
            );
            saw_new_state = true;
        }
    }
    assert!(
        saw_new_state,
        "no flush carried the new Core's state within 1 s of the restart"
    );

    // 4. `stop` joins everything (the respawned driver threads too).
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P5-FX-005 (Fable 005 item 1): a restart with an UNPARSEABLE proxy must
/// not cost the running Core — the transactional contract: the refusal
/// happens BEFORE the teardown, the `Err` reports it, and `snapshot()`
/// still answers from the OLD Core (the session never died).
#[test]
fn restart_with_unparseable_proxy_keeps_the_old_core() {
    let _guard = core_lock();
    let dir = temp_dir("restart-kept");
    let cfg = regtest_cfg(dir.clone());
    let (core, driver) =
        LiveDriver::start(cfg.clone(), Some(vec![("127.0.0.1".to_string(), 18445)]))
            .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    // The fallback (what a post-teardown failure would restart on).
    handle.note_config(cfg.clone());

    // The bad config: no host:port — the parser refuses it before any
    // teardown (no DNS, no dial).
    let mut bad = cfg.clone();
    bad.socks5 = Some("socks5://not-a-proxy".into());
    let (tx, rx) = mpsc::channel();
    handle.restart(bad, move |res| {
        let _ = tx.send(res);
    });
    let Err(e) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the restart result arrives")
    else {
        panic!("the unparseable proxy must fail the restart");
    };
    assert!(
        e.to_string().contains("not host:port"),
        "the refusal carries the parse error: {e}"
    );

    // The old Core still answers through the door.
    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let Ok(Ok(snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the old Core must still answer snapshot()");
    };
    assert_eq!(snap.sync.phase, SyncPhase::Idle);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-A2j (Fable 022 item 6): the fast lane for local work — while a slow
/// network call (a fake preview fetch that blocks, the shape of
/// `Core::asset_preview` through a slow gateway) occupies a lane worker,
/// `Core::lock` (the auto-lock call) dispatched through the same door runs
/// on another worker and completes while the fetch is still in flight.
/// Before P6-A2j every call ran serially on the one command thread holding
/// the core slot for its whole duration, so the lock queued behind the
/// fetch. Also proves `subscribe`/`stop_flag` read the swap slots (not the
/// call mutex): both return while the fetch is in flight.
///
/// P6-V42 (finding 070 item 6): ordered, not timed. The fetch blocks until
/// the test releases it (a 20 s guard instead of a fixed 5 s sleep) and
/// flags when it ends; the lock and the slot reads must come back before
/// that flag is set. Work queued behind the fetch can only come back after
/// it ends. The times are printed.
#[test]
fn lock_not_delayed_by_a_slow_call() {
    let _guard = core_lock();
    let dir = temp_dir("lanes");
    // A fake endpoint: regtest has no embedded seeds, so `LiveDriver::start`
    // needs a non-empty connect list. Nothing dials it — this test never
    // spawns the driver's startup/pump threads.
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // Warm-up: the lane pool and the shared runtime's workers are up before
    // the measurements below (they sit in the baseline either way — and the
    // warm-up leaves the FIRST lane worker free for the lock below).
    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let Ok(Ok(_snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the warm-up snapshot did not arrive");
    };

    // 1. The fake preview fetch: a call that blocks until the test
    //    releases it (20 s guard). It must really be IN FLIGHT (its worker
    //    running) before the lock below — poll its start flag, never a
    //    fixed sleep.
    let fetch_running = Arc::new(AtomicBool::new(false));
    let fetch_ended = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (fetch_tx, fetch_rx) = mpsc::channel();
    let (started, ended) = (Arc::clone(&fetch_running), Arc::clone(&fetch_ended));
    handle.call(
        move |_core, _rt| {
            started.store(true, Ordering::SeqCst);
            let released = release_rx.recv_timeout(Duration::from_secs(20)).is_ok();
            ended.store(true, Ordering::SeqCst);
            if released { "preview" } else { "guard expired" }
        },
        move |res| {
            let _ = fetch_tx.send(res);
        },
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fetch_running.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "the fake fetch never reached its worker"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // 2. While the fetch blocks: `Core::lock` (the auto-lock call — node-
    //    less here a no-op on key material, but the full door path) through
    //    the same door. The fast lane: back while the fetch is in flight.
    let t0 = Instant::now();
    let (lock_tx, lock_rx) = mpsc::channel();
    handle.call(
        move |core, rt| {
            rt.block_on(core.lock());
        },
        move |res| {
            let _ = lock_tx.send(res);
        },
    );
    let res: Result<(), CoreError> = lock_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the lock result arrives");
    let lock_elapsed = t0.elapsed();
    eprintln!("lock took {lock_elapsed:?} with the fetch in flight");
    assert!(res.is_ok(), "the lock must complete: {res:?}");
    assert!(
        !fetch_ended.load(Ordering::SeqCst),
        "the lock came back only after the fetch ended ({lock_elapsed:?}): \
         local work queued behind the slow call"
    );

    // 3. The swap-slot reads: `subscribe` and `stop_flag` from this thread
    //    while the fetch still runs — they must not be held up by the
    //    in-flight call's slot guard.
    let t0 = Instant::now();
    let _rx = handle.subscribe();
    let stop_flag = handle.stop_flag();
    let slot_elapsed = t0.elapsed();
    eprintln!("subscribe/stop_flag took {slot_elapsed:?} with the fetch in flight");
    assert!(stop_flag.is_some(), "the driver is still running");
    assert!(
        !fetch_ended.load(Ordering::SeqCst),
        "subscribe/stop_flag came back only after the fetch ended \
         ({slot_elapsed:?}): held behind the in-flight call"
    );

    // 4. The slow call is not KILLED by the lane — released, it runs to
    //    completion and reports its result (not the guard's).
    release_tx.send(()).expect("the fetch is still waiting");
    let fetch_res: Result<&str, CoreError> = fetch_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the fetch result arrives");
    assert_eq!(fetch_res, Ok("preview"));

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X31 (fix-check a2 Fable F5): the lock goes to the idle lane whatever
/// the call count. Round-robin dealt every second call to the lane a slow
/// call held (`confirm`'s broadcast runs up to 30 s), so a padlock or idle
/// lock after one quick background call waited behind it. Here one call
/// blocks a lane and two locks follow (so they fall on both parities). Each
/// must come back while the slow call still runs.
#[test]
fn lock_goes_to_the_idle_lane_whatever_the_call_count() {
    let _guard = core_lock();
    let dir = temp_dir("idle-lane");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // One quick call first, waited for (the pool is up).
    let (tx, rx) = mpsc::channel();
    handle.call(
        |_core, _rt| 1u8,
        move |res| {
            let _ = tx.send(res);
        },
    );
    let Ok(Ok(1)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the quick call did not come back");
    };

    // The slow call: it holds its lane until the test releases it.
    let running = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (slow_tx, slow_rx) = mpsc::channel();
    let (r, e) = (Arc::clone(&running), Arc::clone(&ended));
    handle.call(
        move |_core, _rt| {
            r.store(true, Ordering::SeqCst);
            let released = release_rx.recv_timeout(Duration::from_secs(30)).is_ok();
            e.store(true, Ordering::SeqCst);
            released
        },
        move |res| {
            let _ = slow_tx.send(res);
        },
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !running.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the slow call never started");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Two locks in a row: one of them falls on the slow call's lane by the
    // count (round-robin), whichever lane that is.
    for round in 0..2 {
        let t0 = Instant::now();
        let (lock_tx, lock_rx) = mpsc::channel();
        handle.call(
            move |core, rt| {
                rt.block_on(core.lock());
            },
            move |res| {
                let _ = lock_tx.send(res);
            },
        );
        let res: Result<(), CoreError> = lock_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| {
                panic!(
                    "lock {round}: not back after 10 s: it queued behind the slow call on a busy \
                     lane while the other lane was idle"
                )
            });
        eprintln!(
            "lock {round} took {:?} with the slow call in flight",
            t0.elapsed()
        );
        assert!(res.is_ok(), "lock {round} must complete: {res:?}");
        assert!(
            !ended.load(Ordering::SeqCst),
            "lock {round} came back only after the slow call ended"
        );
    }

    // The slow call is not cancelled: released, it reports its own result.
    release_tx.send(()).expect("the slow call is still waiting");
    let slow: Result<bool, CoreError> = slow_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the slow call's result arrives");
    assert_eq!(slow, Ok(true));

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X83 (a5 GPT1 F3): a call's lane stays counted busy until its
/// `on_done` returns. The CSV export writes its file in `on_done`, on the
/// lane; the load used to drop before `on_done` ran, so the dispatcher saw
/// that lane idle and dealt the next call to it, behind the write, while the
/// other lane sat idle. Here a call's body returns at once but its `on_done`
/// blocks; two locks follow (both parities) and each must come back while
/// that `on_done` still runs.
#[test]
fn a_lane_stays_busy_while_its_on_done_runs() {
    let _guard = core_lock();
    let dir = temp_dir("busy-on-done");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // One quick call first, waited for (the pool is up).
    let (tx, rx) = mpsc::channel();
    handle.call(
        |_core, _rt| 1u8,
        move |res| {
            let _ = tx.send(res);
        },
    );
    let Ok(Ok(1)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the quick call did not come back");
    };

    // The call whose `on_done` holds its lane until the test releases it.
    let running = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel();
    let (r, e) = (Arc::clone(&running), Arc::clone(&ended));
    handle.call(
        |_core, _rt| 7u8,
        move |res| {
            r.store(true, Ordering::SeqCst);
            let released = release_rx.recv_timeout(Duration::from_secs(30)).is_ok();
            e.store(true, Ordering::SeqCst);
            let _ = done_tx.send((res, released));
        },
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !running.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the on_done never started");
        std::thread::sleep(Duration::from_millis(10));
    }

    for round in 0..2 {
        let (lock_tx, lock_rx) = mpsc::channel();
        handle.call(
            move |core, rt| {
                rt.block_on(core.lock());
            },
            move |res| {
                let _ = lock_tx.send(res);
            },
        );
        let res: Result<(), CoreError> = lock_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| {
                panic!(
                    "lock {round}: not back after 10 s: it queued behind a running on_done on a                      lane counted idle while the other lane was idle"
                )
            });
        assert!(res.is_ok(), "lock {round} must complete: {res:?}");
        assert!(
            !ended.load(Ordering::SeqCst),
            "lock {round} came back only after the on_done ended"
        );
    }
    release_tx.send(()).expect("the on_done is still waiting");
    let done = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the on_done finishes");
    assert_eq!(done, (Ok(7u8), true));

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-W12 (P5-A0-F2-R note a): the `CoreHandle::restart` respawn at the GUI
/// level. The driver-level respawn is covered in rl-core; here the HANDLE
/// is what drives it: after a restart with a new config, the OLD pair must
/// be fully stopped (its bus dies — the pre-restart subscription closes),
/// the NEW pair must serve calls through the door, the subscription point
/// must move to the new bus (a post-restart `subscribe()` is live), and the
/// fresh driver's threads — which the app spawns only ONCE, at startup —
/// must be respawned by the handle and joined by `stop`. A FAILED restart
/// keeping the old Core is the P5-FX-005 test above.
#[test]
fn restart_respawn_stops_the_old_core_and_serves_the_new_one() {
    let _guard = core_lock();
    let dir1 = temp_dir("respawn-a");
    let dir2 = temp_dir("respawn-b");
    // A fake endpoint: regtest has no embedded seeds, so `LiveDriver::start`
    // needs a non-empty connect list. Nothing dials it.
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir1.clone()),
        Some(vec![("127.0.0.1".to_string(), 18445)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // Warm-up: the old Core answers through the door.
    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let Ok(Ok(snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the old Core must answer the warm-up snapshot");
    };
    assert_eq!(
        snap.sync.phase,
        SyncPhase::Idle,
        "a fresh node-less Core sits at Idle"
    );

    // The app's shape: the driver's startup/pump threads are spawned once at
    // startup (main.rs) — never for this old pair, so while the lock holds
    // there is no "spv-pump" in the process.
    assert_eq!(
        named_thread_count("spv-pump"),
        0,
        "no pump thread before the restart"
    );

    // A subscription on the OLD bus — what the app's pump holds.
    let mut old_rx = handle.subscribe();

    // `restart` with a NEW config (a second data dir): the handle swaps the
    // pair, respawns the fresh driver's threads, and re-runs the pump wiring.
    let (done_tx, done_rx) = mpsc::channel();
    handle.restart(regtest_cfg(dir2.clone()), move |res| {
        let _ = done_tx.send(res);
    });
    let res = done_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the restart result arrives");
    assert!(res.is_ok(), "restart: {res:?}");

    // 1. The old Core is STOPPED: the teardown dropped the old runtime (the
    //    slot goes empty before the new start fills it), so the old bus lost
    //    every sender — the pre-restart subscription must close. Any buffered
    //    event is drained first; a closed bus reports `Closed` forever.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match old_rx.try_recv() {
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            Err(_empty_or_lagged) => {
                assert!(
                    Instant::now() < deadline,
                    "the old bus never closed (the old Core is not stopped)"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    // 2. The NEW one serves calls through the door: the slot holds exactly
    //    one pair and the old one is proven gone (step 1), so the answer
    //    comes from the new Core.
    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let Ok(Ok(snap)) = rx.recv_timeout(Duration::from_secs(30)) else {
        panic!("the new Core must answer snapshot() after the restart");
    };
    assert!(
        matches!(snap.sync.phase, SyncPhase::Idle | SyncPhase::Headers),
        "phase {:?} on the fresh node-less Core",
        snap.sync.phase
    );
    assert_eq!(snap.sync.height, 0, "no peers, nothing synced");

    // 3. Subscriptions MOVE to the new bus: a post-restart `subscribe()` is
    //    LIVE — `Empty` means an open channel (a sender exists); `Closed`
    //    would mean the subscription never moved. (The pump's re-wired
    //    flush against this bus is `pump_follows_a_restart`'s assertion.)
    let mut new_rx = handle.subscribe();
    if let Err(tokio::sync::broadcast::error::TryRecvError::Closed) = new_rx.try_recv() {
        panic!("the post-restart subscription is on a dead bus — it never moved");
    }

    // 4. RESPAWN: the handle spawned the fresh driver's threads (a fresh
    //    pair has none — the app only spawns them once, at startup).
    assert!(
        named_thread_count("spv-pump") >= 1,
        "the restarted driver's pump thread must be respawned"
    );

    // 5. `stop` joins them within the closing window.
    handle.stop();
    let deadline = Instant::now() + JOIN_BOUND_FOR_TEST * 2;
    loop {
        if named_thread_count("spv-pump") == 0 || Instant::now() >= deadline {
            assert_eq!(
                named_thread_count("spv-pump"),
                0,
                "the respawned pump thread must be joined by stop"
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(&dir1);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// How many of the process's OS threads carry the name `name` (their 15-char
/// `comm`, same `/proc/self/task` basis as [`thread_count`] — the gate runs on
/// Linux). Named threads are the driver's ("spv-startup", "spv-pump"): a
/// count of them proves which pair's threads are alive, independent of the
/// tokio workers a runtime may add or drop.
#[allow(clippy::expect_used, clippy::unwrap_used)] // test helper panics on failure (clippy.toml intent)
fn named_thread_count(name: &str) -> usize {
    let mut n = 0;
    for entry in std::fs::read_dir("/proc/self/task").expect("read /proc/self/task") {
        let entry = entry.expect("task dir entry");
        let id = entry.file_name().to_string_lossy().into_owned();
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/self/task/{id}/comm"))
            && comm.trim() == name
        {
            n += 1;
        }
    }
    n
}

/// P6-X63b: `restart_then` runs its step on the NEW Core (here: a
/// snapshot read, the new data dir's wallet-less Core answers) once, on
/// the core-restart thread before the startup spawns, and hands the value
/// back through `on_done`; a refused restart (an unparseable proxy) never
/// runs it and reports the refusal. A Fast restore/import creates its
/// wallet in that step, so the startup's Scan phase adopts it.
#[test]
fn restart_then_runs_the_step_on_the_new_core_only() {
    let _guard = core_lock();
    let dir = temp_dir("restart-then-a");
    let dir2 = temp_dir("restart-then-b");
    let cfg = regtest_cfg(dir.clone());
    let (core, driver) =
        LiveDriver::start(cfg.clone(), Some(vec![("127.0.0.1".to_string(), 18445)]))
            .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    handle.note_config(cfg.clone());

    // Refused: the step never runs.
    let ran = Arc::new(AtomicUsize::new(0));
    let mut bad = cfg.clone();
    bad.socks5 = Some("socks5://not-a-proxy".into());
    let (tx, rx) = mpsc::channel();
    let ran_bad = Arc::clone(&ran);
    handle.restart_then(
        bad,
        move |_core, _rt| {
            ran_bad.fetch_add(1, Ordering::SeqCst);
            7u32
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    let res = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the refused restart reports");
    assert!(res.is_err(), "the unparseable proxy fails the restart");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "a refused restart runs no step"
    );

    // Started: the step runs once on the new Core and its value returns.
    let (tx, rx) = mpsc::channel();
    let ran_ok = Arc::clone(&ran);
    handle.restart_then(
        regtest_cfg(dir2.clone()),
        move |core, _rt| {
            ran_ok.fetch_add(1, Ordering::SeqCst);
            core.snapshot().sync.phase
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    let res = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the restart reports");
    let phase = res.expect("the restart succeeds");
    assert_eq!(phase, SyncPhase::Idle, "the step ran before any sync");
    assert_eq!(ran.load(Ordering::SeqCst), 1, "the step runs exactly once");
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// P6-X63b review C2: a panic in `restart_then`'s step (a rule-5 bug in
/// the Fast restore's wallet creation) comes back as an error value, and
/// the NEW Core still runs: a later call reaches it. The old code let the
/// panic unwind through the restart, which had already taken both slots,
/// so the new pair dropped and every later call said `NotStarted`.
#[test]
fn restart_then_step_panic_keeps_the_new_core() {
    let _guard = core_lock();
    let dir = temp_dir("restart-then-panic-a");
    let dir2 = temp_dir("restart-then-panic-b");
    let cfg = regtest_cfg(dir.clone());
    let (core, driver) =
        LiveDriver::start(cfg.clone(), Some(vec![("127.0.0.1".to_string(), 18445)]))
            .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    handle.note_config(cfg);

    let (tx, rx) = mpsc::channel();
    handle.restart_then(
        regtest_cfg(dir2.clone()),
        |_core, _rt| {
            panic!("x63b-step-panic");
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    let res: Result<u32, CoreError> = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the restart reports");
    let Err(CoreError::Other(msg)) = res else {
        panic!("the step's panic must arrive as an error value: {res:?}");
    };
    assert!(msg.contains("x63b-step-panic"), "{msg}");

    let (tx, rx) = mpsc::channel();
    handle.snapshot(move |res| {
        let _ = tx.send(res);
    });
    let snap = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the snapshot result arrives");
    assert!(
        snap.is_ok(),
        "the new Core still runs after its step panicked: {:?}",
        snap.err()
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}
