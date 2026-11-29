//! P5-A0-1 acceptance for [`rl_core::driver::LiveDriver`]: the live side
//! `rl-cli` drove by hand now runs beside a started `Core` —
//! start → steady state through scripted phases (a failing phase backs
//! off per phase, P5-FX-017c), the 5 s pump over 20 s, and a stop that
//! joins a mid-phase startup thread within its 5 s bound.
//!
//! No network: a fake [`SpvSide`] scripts the phases (the side is
//! swapped through the `set_spv_side` seam BEFORE the first `spv_*`
//! call, so `ensure_spv` builds the runtime from the fake and the
//! production `LiveNet` the driver wires is released at once); a fake
//! broadcaster stands in for `P2pBroadcaster` (never dialed); the
//! hidden-tx plan stays empty (no wallet → no catch-up range), so
//! nothing ever opens a connection. The one endpoint handed to
//! `start` is loopback with nothing listening.
//!
//! One `Core` per process (the process-wide core slot): the lifecycle
//! test starts → restarts → starts again, shutting each down in turn;
//! the copied `broadcaster_endpoints` tier test needs no core at all.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core_guard::CoreStop;
use rl_core::driver::{
    LiveDriver, PEER_LIMIT, RestartError, broadcaster_endpoints, load_address_book,
};
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide, spv_register_own,
};
use rl_core::{
    Chain, Endpoint, PeerRecord,
    api::{
        CoreConfig, CoreError, CoreWarning, CreateWallet, Event, PeerSummary, SecretString,
        SyncPhase,
    },
    broadcast::Broadcaster,
    embedded_seeds, set_broadcaster, set_spv_side,
};
use rl_primitives::hash::Hash256;
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};

/// A scripted side: `headers` fails its first `fail_headers` calls
/// (sleeping `headers_sleep` per call, so a stop lands mid-phase), then
/// succeeds at tip 42; every call records a timestamp (the retry-gap
/// and pump-rhythm checks). Everything else succeeds quietly.
///
/// Two P5-A0-3 shapes: `slow_scan` makes `scan` a long restore (it
/// spins in 250 ms slices checking the stop flag the driver publishes
/// on the startup thread — the production scanner's batch-boundary
/// cancel, seen from the fake's seat); `hang` sticks both `headers`
/// and `pump` in a loop that ignores the driver's stop flag until
/// `release` trips (threads stuck in a syscall: stop must detach them
/// at the ONE shared deadline, not per thread).
#[derive(Clone)]
struct FakeSide {
    fail_headers: Arc<Mutex<u32>>,
    headers_sleep: Duration,
    pump_sleep: Duration,
    /// P6-A2e: the wall-clock jump to apply DURING a `pump` round (the
    /// machine slept while the round ran). Advances the shared scripted
    /// clock by this much inside `pump`, so the driver's `round_wall`
    /// measurement sees a jump beyond 3× the round interval.
    pump_wall_jump: Duration,
    /// The scripted clock `pump_wall_jump` advances (P6-A2e). `None` for
    /// every pre-existing shape (no mid-round jump).
    jump_clock: Option<Arc<ScriptedClock>>,
    slow_scan: bool,
    scan_calls: Arc<AtomicU32>,
    hang: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    headers_calls: Arc<Mutex<Vec<Instant>>>,
    pump_calls: Arc<Mutex<Vec<Instant>>>,
    /// Remaining scripted `sml` failures (P5-FX-017c-F1): `sml` fails
    /// its next `n` calls, then succeeds — a steady finality outage the
    /// test ends on command.
    sml_fail: Arc<Mutex<u32>>,
    /// Every `sml` call (the gate check: skipped rounds must not call
    /// it).
    sml_calls: Arc<AtomicU32>,
    /// P5-FX-011: this round's peer facts `(connected, distinct /16)` —
    /// the test mutates it between rounds to drive `PeersChanged` and the
    /// `LowPeers` dip latch.
    facts: Arc<Mutex<(u32, u32)>>,
    /// Fable 013 (P6-W4): true while a `pump()` round is running (from its
    /// entry to its exit) — by the time this is set, `spv_pump` has taken the
    /// runtime out of the slot (`spv_out`). Lets a test wait for the checkout
    /// to actually be in effect before driving `spv_register_own`.
    pump_active: Arc<AtomicBool>,
    /// P6-X83: the next `pump()` panics (once), with the runtime checked out.
    panic_once: Arc<AtomicBool>,
}

impl FakeSide {
    fn new(fail_headers: u32, headers_sleep: Duration) -> Self {
        Self {
            fail_headers: Arc::new(Mutex::new(fail_headers)),
            headers_sleep,
            pump_sleep: Duration::ZERO,
            pump_wall_jump: Duration::ZERO,
            jump_clock: None,
            slow_scan: false,
            scan_calls: Arc::new(AtomicU32::new(0)),
            hang: Arc::new(AtomicBool::new(false)),
            release: Arc::new(AtomicBool::new(false)),
            headers_calls: Arc::new(Mutex::new(Vec::new())),
            pump_calls: Arc::new(Mutex::new(Vec::new())),
            sml_fail: Arc::new(Mutex::new(0)),
            sml_calls: Arc::new(AtomicU32::new(0)),
            facts: Arc::new(Mutex::new((0, 0))),
            pump_active: Arc::new(AtomicBool::new(false)),
            panic_once: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A steady finality outage (P5-FX-017c-F1): `sml` fails its next
    /// `n` calls (the startup call included), then succeeds.
    #[must_use]
    fn with_sml_fail(self, n: u32) -> Self {
        *self.sml_fail.lock().unwrap() = n;
        self
    }

    /// (Re)set the scripted `sml` failure count — end (0) or start
    /// (non-zero) the outage.
    fn set_sml_fail(&self, n: u32) {
        *self.sml_fail.lock().unwrap() = n;
    }

    /// P5-FX-011: (re)set the round's peer facts `(connected, distinct)`.
    fn set_facts(&self, connected: u32, distinct: u32) {
        *self.facts.lock().unwrap() = (connected, distinct);
    }

    /// P6-A2e: the wall-clock jump a `pump` round applies to the shared
    /// scripted clock (the machine slept while the round ran). `jump`
    /// must be the clock the driver's pump measures against.
    #[must_use]
    fn with_wall_jump(self, jump: Duration, clock: Arc<ScriptedClock>) -> Self {
        let mut s = self;
        s.pump_wall_jump = jump;
        s.jump_clock = Some(clock);
        s
    }

    /// The slow-scan shape: `headers` succeeds at once, `scan` spins
    /// until the stop flag trips (P5-A0-3).
    fn slow_scan() -> Self {
        let mut s = Self::new(0, Duration::ZERO);
        s.slow_scan = true;
        s
    }

    /// Release the hung threads (the "syscall" returns).
    fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
    }

    /// Fable 013 (P6-W4): a round is inside `pump()` (the runtime is checked
    /// out in the slot). The test polls this to wait for the checkout before
    /// driving `spv_register_own`.
    fn pump_active(&self) -> bool {
        self.pump_active.load(Ordering::SeqCst)
    }

    /// One hung slice: stick until `release` (the stop flag is
    /// deliberately ignored — that is the point).
    fn hang_while(&self) {
        if self.hang.load(Ordering::SeqCst) {
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

impl SpvSide for FakeSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.hang_while();
        let failed = {
            let mut g = self.fail_headers.lock().unwrap();
            if *g > 0 {
                *g -= 1;
                true
            } else {
                false
            }
        };
        self.headers_calls.lock().unwrap().push(Instant::now());
        std::thread::sleep(self.headers_sleep);
        if failed {
            return Err(SpvError::Phase {
                phase: "headers",
                message: "scripted failure".into(),
            });
        }
        Ok(HeaderPhase {
            tip: 42,
            hash: Hash256::of(&[7u8; 32]),
            pow_verified_through: 42,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        let failed = {
            let mut g = self.sml_fail.lock().unwrap();
            if *g > 0 {
                *g -= 1;
                true
            } else {
                false
            }
        };
        // Count the COMPLETED call (the failure's retry report is
        // written right after this return, so a completed count marks a
        // stable report window).
        self.sml_calls.fetch_add(1, Ordering::SeqCst);
        if failed {
            return Err(SpvError::Phase {
                phase: "sml",
                message: "scripted failure".into(),
            });
        }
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
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        if self.slow_scan {
            // The long restore: 250 ms slices, checking the stop flag the
            // driver published on this thread AND the scan-pause token
            // (P5-FX-004a): the production scanner checks both at each
            // batch boundary — a stop ends the session, a pause stops the
            // scan but the driver keeps running.
            loop {
                if rl_spv::scan::scanner::stop_requested() || rl_spv::scan::scanner::scan_paused() {
                    return Err(SpvError::Phase {
                        phase: "scan",
                        message: "cancelled by the stop flag or the scan pause".into(),
                    });
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        Ok(ScanPhase {
            scanned: 42,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        // Fable 013 (P6-W4): the runtime is checked out by the time we enter
        // (spv_pump took it out before calling here) — expose that so a test
        // can wait for the checkout to be in effect before driving confirm.
        self.pump_active.store(true, Ordering::SeqCst);
        if self.panic_once.swap(false, Ordering::SeqCst) {
            self.pump_active.store(false, Ordering::SeqCst);
            panic!("P6-X83: a pump round panics with the runtime checked out");
        }
        self.hang_while();
        if self.pump_sleep > Duration::ZERO {
            std::thread::sleep(self.pump_sleep);
        }
        // P6-A2e: the machine slept while the round ran — advance the
        // shared scripted clock so the driver's `round_wall` sees it.
        if let Some(clock) = &self.jump_clock
            && self.pump_wall_jump > Duration::ZERO
        {
            clock.jump(self.pump_wall_jump);
        }
        self.pump_calls.lock().unwrap().push(Instant::now());
        self.pump_active.store(false, Ordering::SeqCst);
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }

    /// P5-FX-011: the scripted peer facts (default `(0, 0)` — the
    /// trait's default shape, so pre-existing tests see no change).
    fn peer_facts(&self) -> (u32, u32) {
        *self.facts.lock().unwrap()
    }
}

/// The broadcaster seam's stand-in (P3-B3-2 shape): it counts calls;
/// the lifecycle never broadcasts, so the count stays 0 and nothing
/// dials a peer. P5-FX-011: it also records the txids it was asked to
/// (re-)send — the rebroadcast tests assert the same tx goes out again.
#[derive(Clone, Default)]
struct FakeBroadcaster {
    broadcasts: Arc<AtomicU32>,
    recorded: Arc<Mutex<Vec<Txid>>>,
}

impl Broadcaster for FakeBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.broadcasts.fetch_add(1, Ordering::SeqCst);
        self.recorded.lock().unwrap().push(tx.txid());
        Box::pin(async { Ok(Txid::of(&[9u8; 32])) })
    }
}

/// Fresh temp data dir for this process (never reused across runs).
fn data_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-core-driver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cfg(dir: &std::path::Path) -> CoreConfig {
    CoreConfig {
        data_dir: dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    }
}

/// The loopback endpoint the driver wires; nothing listens on it.
const LOOPBACK: (&str, u16) = ("127.0.0.1", 9_999);

fn connect_list() -> Option<Vec<(String, u16)>> {
    Some(vec![(LOOPBACK.0.into(), LOOPBACK.1)])
}

/// The full acceptance lifecycle: start → scripted phases → steady
/// state (5 s retry per failing phase) → 5 s pump over 20 s → restart
/// (stop mid-phase + re-start) → stop with no threads → clear slot.
#[test]
fn live_driver_scripted_lifecycle() {
    let dir = data_dir();

    // ---- start: Core + broadcaster + live side; then swap the fakes
    // in through the public seams BEFORE the first spv_* call, so
    // ensure_spv builds the runtime from the fake side (the production
    // LiveNet the start wired is released the moment the swap lands).
    let (core, driver) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the driver starts a core");
    // P6-G30: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the pair on the unwind path.
    let mut guard = CoreStop::new(core, driver);
    let side = FakeSide::new(2, Duration::from_millis(300));
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");

    // ---- 1) scripted phases → steady state; a failed phase retries
    // after 5 s (two scripted failures, then success).
    guard.drv().spawn_startup();
    let t0 = Instant::now();
    let mut saw_headers = false;
    loop {
        let snap = guard.core().snapshot();
        if snap.sync.phase == SyncPhase::Headers {
            saw_headers = true;
        }
        if snap.sync.phase == SyncPhase::SteadyState {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "no steady state within 60 s (phase {:?})",
            snap.sync.phase
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(saw_headers, "the snapshot passed through the headers phase");
    let snap = guard.core().snapshot();
    assert_eq!(
        snap.tip_height, 42,
        "the scripted tip is published: {snap:?}"
    );
    assert!(
        !snap.tip_chainlocked,
        "tip 42 is above the chainlock at 40: {snap:?}"
    );
    // Two scripted failures + the successful attempt: the first retry
    // sleeps the 5 s base, the second doubles to the 10 s base
    // (P5-FX-017c, ±20 % jitter); the headers call itself sleeps 300 ms.
    let calls = side.headers_calls.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        3,
        "two scripted failures + the successful attempt: {calls:?}"
    );
    let gap1 = (calls[1] - calls[0]).as_secs_f64();
    assert!(
        (4.2..=6.4).contains(&gap1),
        "first retry gap {gap1}s (want 5 s base + 0.3 s call sleep, ±20 % jitter)"
    );
    let gap2 = (calls[2] - calls[1]).as_secs_f64();
    assert!(
        (8.2..=12.4).contains(&gap2),
        "second retry gap {gap2}s (want 10 s base + 0.3 s call sleep, ±20 % jitter)"
    );

    // ---- 2) the pump: a round every 5 s over 20 s.
    guard.drv().spawn_pump(Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(20_500));
    let pumps = side.pump_calls.lock().unwrap().clone();
    assert!(
        pumps.len() >= 3,
        "expected ≥3 rounds over 20 s: {}",
        pumps.len()
    );
    for pair in pumps.windows(2) {
        let gap = (pair[1] - pair[0]).as_secs_f64();
        assert!((gap - 5.0).abs() <= 1.0, "pump gap {gap}s (want 5s ± 1s)");
    }

    // ---- 3) restart: stop (bounded joins + shutdown) + fresh start
    // with the ORIGINAL connect list.
    let (core, driver) = guard.take_parts();
    let (core2, driver2) = driver
        .restart(core, cfg(&dir), None)
        .expect("restart re-opens the core");
    guard.rearm(core2, driver2);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        0,
        "the lifecycle never broadcasts"
    );

    // ---- 4) stop MID-PHASE: the second side never reaches steady —
    // its headers call sleeps 1.5 s — and stop must join within its
    // 5 s bound.
    let side2 = FakeSide::new(u32::MAX, Duration::from_millis(1_500));
    set_spv_side(Arc::new(side2.clone())).expect("the second fake side wires");
    guard.drv().spawn_startup();
    let t0 = Instant::now();
    loop {
        if guard.core().snapshot().sync.phase == SyncPhase::Headers {
            break; // the first attempt is in flight (its headers sleeps 1.5 s)
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "no headers phase within 10 s"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !side2.headers_calls.lock().unwrap().is_empty(),
        "the startup thread entered its headers call before the stop"
    );

    let t0 = Instant::now();
    guard.stop();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the join bound is 5 s)",
        t0.elapsed()
    );

    // ---- 5) the slot is clear after stop: a fresh start succeeds,
    // and stopping a driver whose threads were never spawned is inert.
    let (core3, driver3) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the slot is clear after stop");
    CoreStop::new(core3, driver3).stop();
    // (The last production LiveSide stays behind in the seam slots until
    // this process exits — nothing calls it, and a stopped core cannot
    // accept a side swap, so there is nothing further to release.)
}

// ---------------------------------------------------------------------------
// P5-FX-017c: failing phases back off from 5 s to 2 min and report the
// error.

/// A scripted [`RetryClock`](rl_core::driver::RetryClock) for the
/// backoff tests: every requested sleep is recorded. With `speedup > 0`
/// the sleep ALSO really waits `gap / speedup` in ≤100 ms slices that
/// check the stop flag — so a nominal 120 s wait takes 12 s real and a
/// stop still wins inside a slice. `hold_nth` parks one sleep for 600 ms
/// of real time, a stable window in which the test reads the recorded
/// gaps and the snapshot while the driver thread is parked.
struct ScriptedClock {
    now: Mutex<Instant>,
    gaps: Arc<Mutex<Vec<Duration>>>,
    speedup: u32,
    /// When set: the sleep for this 0-based gap index really waits
    /// 600 ms (in ≤100 ms slices that check the stop flag) — a stable
    /// window in which the test reads the recorded gaps and the
    /// snapshot while the driver thread is parked.
    hold_nth: Option<usize>,
}

impl ScriptedClock {
    fn new(speedup: u32, hold_nth: Option<usize>) -> Self {
        Self {
            now: Mutex::new(Instant::now()),
            gaps: Arc::new(Mutex::new(Vec::new())),
            speedup,
            hold_nth,
        }
    }

    /// The gaps the driver asked for so far.
    fn recorded(&self) -> Vec<Duration> {
        self.gaps.lock().unwrap().clone()
    }

    /// Advance the scripted wall clock (the computer slept and woke):
    /// the pacer's 3×-expected-gap jump check fires on the next
    /// due/retry check.
    fn jump(&self, d: Duration) {
        *self.now.lock().unwrap() += d;
    }
}

impl rl_core::driver::RetryClock for ScriptedClock {
    fn now(&self) -> Instant {
        *self.now.lock().unwrap()
    }

    fn sleep(&self, gap: Duration, stop: &AtomicBool) -> bool {
        let idx = {
            let mut g = self.gaps.lock().unwrap();
            g.push(gap);
            g.len() - 1
        };
        *self.now.lock().unwrap() += gap;
        if self.hold_nth == Some(idx) {
            // A real, stop-checked hold (600 ms ≫ the 100 ms slice):
            // the recorded gaps and the snapshot freeze while the test
            // reads them.
            return rl_core::driver::RealClock.sleep(Duration::from_millis(600), stop);
        }
        if self.speedup == 0 {
            // Record only — no real waiting. Stop still wins (checked
            // before returning), so a stop lands on the next pump
            // iteration even when the cadence is nominal-only.
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            return true;
        }
        rl_core::driver::RealClock.sleep(gap / self.speedup, stop)
    }
}

/// Assert `gap` lies within ±20 % of the `base` seconds (the card's
/// jitter band).
fn assert_within(gap: &Duration, base: u64, what: &str) {
    let secs = gap.as_secs_f64();
    assert!(
        secs >= base as f64 * 0.8 && secs <= base as f64 * 1.2,
        "{what}: {secs}s outside ±20 % of the {base} s base"
    );
}

/// A phase that ALWAYS fails: the retry gaps are 5, 10, 20, 40, 80,
/// 120, 120 s (within jitter), and `SyncProgress` reports the failing
/// phase + its error and the seconds to the next retry.
#[test]
fn failing_phase_backs_off_to_two_minutes() {
    let dir = data_dir();
    let scripted = Arc::new(ScriptedClock::new(0, Some(6))); // park in the 7th gap
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone(); // upcast
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core with the scripted clock");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(u32::MAX, Duration::ZERO); // headers always fails
    set_spv_side(Arc::new(side)).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    guard.drv().spawn_startup();
    // Gaps 1–6 are recorded instantly; when the SEVENTH is recorded the
    // thread is parked in its held (600 ms) sleep — a stable window in
    // which both reads below see a frozen state.
    let t0 = Instant::now();
    loop {
        if scripted.recorded().len() >= 7 {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "no seven retry gaps within 60 s: {:?}",
            scripted.recorded()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let gaps = scripted.recorded();
    let bases = [5u64, 10, 20, 40, 80, 120, 120];
    for (i, (gap, base)) in gaps.iter().zip(bases).enumerate() {
        assert_within(gap, base, &format!("gap {i}"));
    }
    // SyncProgress reports the error (phase + user-safe message) and
    // the seconds to the next retry (the last requested gap).
    let snap = guard.core().snapshot();
    assert!(
        snap.sync
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with("headers:")),
        "last_error names the failing phase: {:?}",
        snap.sync.last_error
    );
    assert_eq!(
        snap.sync.next_retry_secs,
        Some(gaps.last().unwrap().as_secs()),
        "next_retry_secs is the last requested gap: {snap:?}"
    );

    // The thread is parked in its held sleep: stop lands inside a
    // ≤100 ms slice, so it returns well within the 5 s bound (and the
    // slot clears for the later tests — one core per process).
    let t1 = Instant::now();
    guard.stop();
    assert!(
        t1.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the 5 s bound holds mid backoff wait)",
        t1.elapsed()
    );
}

/// A success of the phase resets its next gap to the 5 s base.
#[test]
fn a_success_resets_the_next_gap_to_base() {
    let mut pacer = rl_core::driver::RetryPacer::new();
    let t0 = Instant::now();
    let g1 = pacer.next_gap("headers", t0); // first failure: 5 s base
    let g2 = pacer.next_gap("headers", t0 + g1); // consecutive: doubles to 10 s
    assert_within(&g1, 5, "first gap");
    assert_within(&g2, 10, "second gap");
    // The phase succeeded: its next failure sleeps the base again.
    pacer.reset("headers");
    let g3 = pacer.next_gap("headers", t0 + g1 + g2);
    assert_within(&g3, 5, "post-success gap");
}

/// A wall-clock jump beyond 3× the expected gap (the computer woke from
/// sleep) resets the backoff immediately — to the 5 s base.
#[test]
fn a_wall_clock_jump_resets_the_backoff() {
    let mut pacer = rl_core::driver::RetryPacer::new();
    let t0 = Instant::now();
    let g1 = pacer.next_gap("headers", t0);
    let g2 = pacer.next_gap("headers", t0 + g1); // the expected gap is now g2
    assert_within(&g2, 10, "second gap");
    // The machine slept through 3× the expected gap and more: the next
    // failure sees the jump and resets to the base.
    let wake = t0 + g1 + g2 + g2 * 3 + Duration::from_secs(1);
    let g3 = pacer.next_gap("headers", wake);
    assert_within(&g3, 5, "post-jump gap");

    // Sanity: the SAME sequence WITHOUT the jump is the third
    // consecutive failure — the 20 s base, not the reset.
    let mut no_jump = rl_core::driver::RetryPacer::new();
    let h1 = no_jump.next_gap("headers", t0);
    let h2 = no_jump.next_gap("headers", t0 + h1);
    let h3 = no_jump.next_gap("headers", t0 + h1 + h2);
    assert_within(&h3, 20, "un-jumped third gap");
}

/// `stop()` returns within its 5 s bound while the startup thread is
/// mid-120 s backoff wait (the sleep checks the stop flag in slices of
/// 100 ms or less). The scripted clock speeds the waits 10×: the
/// nominal 5+10+20+40+80 s take ~15.5 s real to reach the 120 s
/// ceiling, whose wait itself runs 12 s real.
#[test]
fn stop_returns_within_5s_during_a_120s_wait() {
    let dir = data_dir();
    let scripted = Arc::new(ScriptedClock::new(10, None)); // 10× speedup, real sliced sleeps
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone(); // upcast
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core with the scripted clock");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(u32::MAX, Duration::ZERO); // headers always fails
    set_spv_side(Arc::new(side)).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    guard.drv().spawn_startup();
    // Five failures take the backoff to the 120 s ceiling; when the
    // SIXTH gap is recorded, the thread is inside its 120 s (nominal)
    // wait — 12 s real.
    let t0 = Instant::now();
    loop {
        if scripted.recorded().len() >= 6 {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(90),
            "no sixth retry gap within 90 s: {:?}",
            scripted.recorded()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let gap6 = scripted.recorded().last().copied().unwrap();
    assert_within(&gap6, 120, "sixth gap (the 2 min ceiling)");

    let t1 = Instant::now();
    guard.stop();
    let close = t1.elapsed();
    assert!(
        close < Duration::from_secs(5),
        "stop took {close:?} (the 5 s bound holds mid 120 s wait)"
    );
}

// ---------------------------------------------------------------------------
// P5-A0-3: cancel a restore in flight and close within 5 s.

/// The GUI cancels a restore that is MID-SCAN: the startup thread runs
/// `spv_startup_with_stop` with the driver's flag, which is published to
/// the `rl-spv` side on that thread; the slow scan sees it on its next
/// 250 ms slice and fails the phase, the startup maps `Cancelled` to a
/// CLEAN EXIT (not a retry), and `stop` joins well inside 5 s.
#[test]
fn stop_cancels_a_slow_scan_within_5s() {
    let dir = data_dir();
    let (core, driver) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::slow_scan();
    set_spv_side(Arc::new(side.clone())).expect("the slow-scan side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");

    // A wallet with one watched address: an EMPTY watch skips the scan
    // phase outright (steady without a scan call), so the slow scan
    // needs real watched material to drive.
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime for the wallet calls");
        rt.block_on(async {
            guard
                .core()
                .create_wallet(CreateWallet {
                    name: "scanw".into(),
                    password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                    passphrase: None,
                })
                .await
                .expect("a wallet is created");
            guard.core().receive_address(None).await; // one watched address
        });
    }

    guard.drv().spawn_startup();
    // Wait until the startup thread is actually inside the slow scan.
    let t0 = Instant::now();
    while side.scan_calls.load(Ordering::SeqCst) < 1 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "no scan attempt within 10 s (phase {:?})",
            guard.core().snapshot().sync.phase
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let it enter a slice so the stop lands mid-scan, not between calls.
    std::thread::sleep(Duration::from_millis(300));

    let t0 = Instant::now();
    guard.stop();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "stop took {elapsed:?} (a cancelled restore closes within 5 s)"
    );
    // The cancel is a clean exit, NOT a retry: the startup thread makes
    // exactly ONE scan call (a retrying loop would start a second one
    // after its 5 s delay — give it past one delay window).
    std::thread::sleep(Duration::from_millis(5_500));
    assert_eq!(
        side.scan_calls.load(Ordering::SeqCst),
        1,
        "Cancelled exits the startup thread; it does not retry the scan"
    );
}

// ---------------------------------------------------------------------------
// P5-FX-004a (Fable 004 item a, the owner's D5): cancel a scan — the wallet
// stays, the driver keeps running.

/// The user cancels a restore that is MID-SCAN with [`LiveDriver::cancel_scan`]
/// (NOT `stop`): the slow scan sees the pause on its next 250 ms slice, the
/// startup batch loop maps it to a PAUSED exit (steady state — not a retry,
/// not a shutdown), and the driver's pump keeps running rounds while the scan
/// stays paused (a `Sync` event keeps flowing). `resume_scan` clears the fact;
/// `stop` still closes within its 5 s bound.
#[test]
fn cancel_scan_pauses_the_scan_but_the_driver_keeps_running() {
    let dir = data_dir();
    let (core, driver) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::slow_scan();
    set_spv_side(Arc::new(side.clone())).expect("the slow-scan side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");

    // A wallet with one watched address: an EMPTY watch skips the scan
    // phase outright (steady without a scan call), so the slow scan
    // needs real watched material to drive.
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime for the wallet calls");
        rt.block_on(async {
            guard
                .core()
                .create_wallet(CreateWallet {
                    name: "cancelw".into(),
                    password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                    passphrase: None,
                })
                .await
                .expect("a wallet is created");
            guard.core().receive_address(None).await; // one watched address
        });
    }

    guard.drv().spawn_startup();
    guard.drv().spawn_pump(Duration::from_secs(1));

    // Wait until the startup thread is actually inside the slow scan
    // (P6-G30: 30 s — under load the first scan attempt can arrive much
    // later than on an idle machine).
    let t0 = Instant::now();
    while side.scan_calls.load(Ordering::SeqCst) < 1 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no scan attempt within 30 s (phase {:?})",
            guard.core().snapshot().sync.phase
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let it enter a slice so the cancel lands mid-scan, not between calls.
    std::thread::sleep(Duration::from_millis(300));

    // Cancel the SCAN — not the driver.
    guard.drv().cancel_scan();
    assert!(
        guard.drv().scan_paused(),
        "cancel_scan sets the scan_paused fact"
    );

    // 1) The startup sequence ends in steady state with the scan PAUSED
    // (it is a pause, not a shutdown: no retry, no error).
    let t0 = Instant::now();
    while guard.core().snapshot().sync.phase != SyncPhase::SteadyState {
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "no steady state within 15 s of the cancel (phase {:?})",
            guard.core().snapshot().sync.phase
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        guard.drv().scan_paused(),
        "the pause survives the phase ending"
    );

    // 2) The driver KEPT RUNNING: the pump keeps doing rounds (each round
    // emits a Sync event) while the scan stays paused.
    let pumps_before = side.pump_calls.lock().unwrap().len();
    let t0 = Instant::now();
    while side.pump_calls.lock().unwrap().len() <= pumps_before {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "no pump round within 5 s of steady — the driver died on cancel"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // 3) Resume clears the fact (the next scan would continue from the
    // last persisted batch boundary).
    guard.drv().resume_scan();
    assert!(!guard.drv().scan_paused(), "resume_scan clears the fact");

    // Stop still closes within its bound (teardown; the scan fact is
    // irrelevant here — a stop is a shutdown either way).
    let t0 = Instant::now();
    guard.stop();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "stop took {:?}",
        t0.elapsed()
    );
}

/// P5-A0-R1 note b: `stop` gives the TWO thread joins ONE total 5 s
/// deadline, not 5 s each — a hung pair (threads stuck in a syscall,
/// ignoring the stop flag) must not push the close past the bound.
///
/// Both threads are hung in a side call: the pump sits in a `pump()`
/// round (the core is in steady state, so its rounds run), and a
/// re-spawned startup thread sits in `headers()`. Neither exits within
/// the deadline; stop warns and detaches both at the SHARED bound and
/// returns well under twice it (per-thread bounds would pass ~10 s).
#[test]
fn stop_uses_one_total_deadline_for_both_joins() {
    let dir = data_dir();
    let (core, driver) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO); // everything succeeds at first
    set_spv_side(Arc::new(side.clone())).expect("the side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    // Phase 1: steady state, so the pump thread actually runs rounds.
    guard.drv().spawn_startup();
    let t0 = Instant::now();
    while guard.core().snapshot().sync.phase != SyncPhase::SteadyState {
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "no steady state within 15 s (phase {:?})",
            guard.core().snapshot().sync.phase
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    guard.drv().spawn_pump(Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(2_000)); // at least one round

    // Phase 2: both side calls hang (ignoring the stop flag — the
    // "stuck in a syscall" pair). The pump enters its hang at its next
    // round (≤1 s); the re-spawned startup thread enters `headers` at
    // once (the first one already exited on steady state).
    side.hang.store(true, Ordering::SeqCst);
    guard.drv().spawn_startup();
    std::thread::sleep(Duration::from_millis(1_500)); // both are inside their hangs

    let t0 = Instant::now();
    guard.stop();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(7),
        "stop took {elapsed:?} (ONE shared 5 s deadline across both joins — per-thread bounds would pass ~10 s)"
    );

    // Release the detached threads (their "syscall" returns): both see
    // the driver's stop flag on their next slice and exit, so nothing
    // outlives the test into the next core's slot.
    side.release();
    std::thread::sleep(Duration::from_millis(500));
}

// ---------------------------------------------------------------------------
// The broadcaster endpoint tiers — copied unchanged from `rl-cli` by
// P5-A0-1 (the CLI keeps its copy until P5-A0-2 switches it).

/// A synthetic book record: `handshake` = last successful handshake in
/// unix seconds (0 = never), `score` taken as-is.
fn book_rec(host: &str, port: u16, score: f64, handshake: u32) -> PeerRecord {
    let mut r = PeerRecord::new(
        Endpoint {
            host: host.into(),
            port,
        },
        handshake.max(1),
    );
    r.score = score;
    r.last_handshake = handshake;
    r
}

/// A book record banned until `until` (unix seconds).
fn banned_rec(host: &str, port: u16, score: f64, handshake: u32, until: u32) -> PeerRecord {
    let mut r = book_rec(host, port, score, handshake);
    r.banned_until = Some(until);
    r
}

fn unix_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

#[test]
fn broadcaster_endpoints_tiers_connect_book_seeds_unhandshaken() {
    // P3-G-F2 decision 2 + P4-T2 decision 2 + the 2026-11-03 tier
    // decision: a `--connect` list wins outright; otherwise the tiers
    // concatenate — handshooked book rows (best score first, ≤
    // PEER_LIMIT) → embedded seeds (mainnet only) → never-handshooked
    // book rows (best score first, ≤ PEER_LIMIT) — skipping duplicates.
    // Banned rows (`banned_until` in the future) are left out of both
    // book tiers.
    let now = unix_secs();
    let connect = Some(vec![("1.2.3.4".into(), 10226)]);
    let book = vec![
        book_rec("10.0.0.2", 20226, 5.0, 1_000),
        book_rec("10.0.0.1", 20226, 9.0, 1_000),
        book_rec("10.0.0.3", 20226, 7.0, 0), // never handshooked: tier 4
    ];
    // Tier 1: `--connect` wins over book and seeds on both networks.
    let e = broadcaster_endpoints(Chain::Mainnet, &connect, &book);
    assert_eq!(e, vec![("1.2.3.4".to_string(), 10226)]);
    let e = broadcaster_endpoints(Chain::Regtest, &connect, &book);
    assert_eq!(e, vec![("1.2.3.4".to_string(), 10226)]);
    // The embedded seeds (mainnet): non-empty, 10226-only.
    let seeds = embedded_seeds(Chain::Mainnet);
    let seed_list: Vec<(String, u16)> = seeds.iter().map(|ep| (ep.host.clone(), ep.port)).collect();
    assert!(!seed_list.is_empty(), "mainnet seeds must be non-empty");
    assert!(
        seed_list.iter().all(|(_, p)| *p == 10226),
        "10226 only: {seed_list:?}"
    );
    // Tiers 2+3(+4): handshooked book rows first (best score first),
    // then the seeds, then the never-handshooked row — concatenated.
    let expected: Vec<(String, u16)> = vec![
        ("10.0.0.1".to_string(), 20226),
        ("10.0.0.2".to_string(), 20226),
    ]
    .into_iter()
    .chain(seed_list.iter().cloned())
    .chain(std::iter::once(("10.0.0.3".to_string(), 20226)))
    .collect();
    let e = broadcaster_endpoints(Chain::Mainnet, &None, &book);
    assert_eq!(
        e, expected,
        "concat: handshooked > seeds > unhandshooked: {e:?}"
    );
    // Tier 4 on regtest (no seeds): the never-handshooked row supplies
    // the third endpoint — the loopback /16-cap case (P4-T2 finding).
    let e = broadcaster_endpoints(Chain::Regtest, &None, &book);
    assert_eq!(
        e,
        vec![
            ("10.0.0.1".to_string(), 20226),
            ("10.0.0.2".to_string(), 20226),
            ("10.0.0.3".to_string(), 20226)
        ],
        "tier 4 fills in on regtest: {e:?}"
    );
    // Each book tier caps at PEER_LIMIT, best score first.
    for handshake in [0u32, 1u32] {
        let big: Vec<PeerRecord> = (0..PEER_LIMIT + 3)
            .map(|i| book_rec("10.1.0.0", 20_000 + i as u16, i as f64, handshake))
            .collect();
        let e = broadcaster_endpoints(Chain::Regtest, &None, &big);
        assert_eq!(
            e.len(),
            PEER_LIMIT,
            "handshake={handshake}: capped at the peer limit: {e:?}"
        );
        assert_eq!(
            e[0],
            ("10.1.0.0".to_string(), 20_000 + (PEER_LIMIT + 2) as u16),
            "handshake={handshake}: highest score first: {e:?}"
        );
    }
    // Banned rows are dropped from both book tiers; an expired ban
    // (banned_until in the past) still qualifies.
    let banned_book = vec![
        book_rec("10.3.0.1", 20226, 9.0, 1_000),
        banned_rec("10.3.0.2", 20226, 8.0, 1_000, now + 3_600), // tier 2 ban
        book_rec("10.3.0.3", 20226, 7.0, 0),
        banned_rec("10.3.0.4", 20226, 6.0, 0, now + 3_600), // tier 4 ban
        banned_rec("10.3.0.5", 20226, 5.0, 0, 1_000_000_000), // expired ban
    ];
    let e = broadcaster_endpoints(Chain::Regtest, &None, &banned_book);
    assert_eq!(
        e,
        vec![
            ("10.3.0.1".to_string(), 20226),
            ("10.3.0.3".to_string(), 20226),
            ("10.3.0.5".to_string(), 20226)
        ],
        "banned rows dropped, expired ban kept: {e:?}"
    );
    // Duplicates skipped: a book row equal to an embedded seed is
    // listed once — a handshooked copy keeps its tier-2 position, an
    // unhandshooked copy rides in at the seeds' position and is not
    // repeated from tier 4.
    let dup = seeds.first().cloned().expect("seeds non-empty");
    let dup_host = dup.host.clone();
    let e = broadcaster_endpoints(
        Chain::Mainnet,
        &None,
        &[book_rec(&dup_host, dup.port, 9.0, 1_000)],
    );
    assert_eq!(
        e, seed_list,
        "handshooked seed copy stays first, seed listed once: {e:?}"
    );
    let dup_book = vec![
        book_rec(&dup_host, dup.port, 9.0, 0),
        book_rec("10.4.0.9", 20226, 1.0, 0),
    ];
    let e = broadcaster_endpoints(Chain::Mainnet, &None, &dup_book);
    let expected: Vec<(String, u16)> = seed_list
        .clone()
        .into_iter()
        .chain(std::iter::once(("10.4.0.9".to_string(), 20226)))
        .collect();
    assert_eq!(
        e, expected,
        "unhandshooked seed copy not repeated after tier 4: {e:?}"
    );
    // Empty book: mainnet falls back to the embedded seeds; a fresh
    // regtest (no seeds) leaves the broadcaster unwired.
    let e = broadcaster_endpoints(Chain::Mainnet, &None, &[]);
    assert_eq!(e, seed_list, "seeds only: {e:?}");
    assert!(broadcaster_endpoints(Chain::Regtest, &None, &[]).is_empty());
    // Regtest `--connect` still wins outright.
    let e = broadcaster_endpoints(
        Chain::Regtest,
        &Some(vec![("127.0.0.1".into(), 20226)]),
        &book,
    );
    assert_eq!(e, vec![("127.0.0.1".to_string(), 20226)]);
}

/// The address-book loader: no chain store file → empty book (and no
/// error); a present but unreadable store would warn the same way.
#[test]
fn load_address_book_without_chain_store_is_empty() {
    let dir = std::env::temp_dir().join(format!("rl-core-driver-book-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(
        load_address_book(&dir, Chain::Regtest).is_empty(),
        "no chain store → empty book"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// P5-FX-017c-F1: the steady round's finality retry backs off too.

/// The steady finality tests' pump cadence (7 s: it never coincides
/// with a jittered backoff gap — the bands are 4–6, 8–12, … s).
const CADENCE: Duration = Duration::from_secs(7);

/// Whether `secs` (whole seconds, as reported in `SyncProgress`) lies
/// within ±20 % of the `base` seconds (the card's jitter band).
fn in_band_secs(secs: u64, base: u64) -> bool {
    let s = secs as f64;
    (s >= base as f64 * 0.8) && (s <= base as f64 * 1.2)
}

/// Poll the snapshot until `ok` holds (≤ `deadline` real time).
fn wait_snapshot(
    core: &rl_core::api::Core,
    what: &str,
    deadline: Duration,
    ok: impl Fn(&rl_core::api::Snapshot) -> bool,
) {
    let t0 = Instant::now();
    loop {
        let snap = core.snapshot();
        if ok(&snap) {
            return;
        }
        assert!(
            t0.elapsed() < deadline,
            "{what}: still false after {deadline:?}: {snap:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Wait (≤ 120 s real time) until `side` has completed at least `n`
/// `sml` calls AND `SyncProgress.next_retry_secs` lies within ±20 % of
/// the `base` seconds — the report of THAT call's failure (a stale
/// report from an earlier call falls outside the band, so the wait
/// lands on the right one).
fn wait_report(side: &FakeSide, core: &rl_core::api::Core, n: u32, base: u64, what: &str) {
    let t0 = Instant::now();
    loop {
        let calls = side.sml_calls.load(Ordering::SeqCst);
        if calls >= n {
            let snap = core.snapshot();
            if snap
                .sync
                .next_retry_secs
                .is_some_and(|nr| in_band_secs(nr, base))
            {
                return;
            }
        }
        assert!(
            t0.elapsed() < Duration::from_secs(120),
            "{what}: still no {base} s report after 120 s ({calls} sml calls)"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `sml` always fails in steady state: the gaps between finality
/// retries grow 5, 10, 20, 40, 80, 120, 120 s (within jitter), the
/// skipped rounds never call `sml`, and `SyncProgress` reports the
/// failing finality phase and the next retry; recovery resets the gap
/// and clears the report.
#[test]
fn steady_finality_retry_backs_off_and_reports() {
    let dir = data_dir();
    // speedup 7 → the pump's 7 s cadence is a 1 s REAL sleep: the retry
    // reports (one per round) are spaced ~1 s apart in real time, so
    // the test reads each one before the next overwrites it.
    let scripted = Arc::new(ScriptedClock::new(7, None));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone();
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    // headers succeed at once; sml fails 1000 calls (the startup call
    // plus every steady retry) — a finality outage until the test ends
    // it.
    let side = FakeSide::new(0, Duration::ZERO).with_sml_fail(1000);
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(60), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });
    guard.drv().spawn_pump(CADENCE);

    // The outage: each failing steady retry reports its next gap in
    // SyncProgress — the gaps between finality retries grow 5, 10, 20,
    // 40, 80, 120, 120. Call 1 is the startup failure (it warns but
    // does not report); retries k = 1..=7 are calls 2..=8.
    let bases = [5u64, 10, 20, 40, 80, 120, 120];
    for (k, base) in (1u32..=7).zip(bases) {
        wait_report(
            &side,
            guard.core(),
            k + 1,
            base,
            &format!("the {}th retry gap", k),
        );
        let snap = guard.core().snapshot();
        assert!(
            snap.sync
                .last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("finality (sml)")),
            "last_error names the failing finality phase: {:?}",
            snap.sync.last_error
        );
    }
    // The gate skips: the pump ran many rounds, but `sml` was called at
    // startup plus once per DUE retry only — the outage's full SML fetch
    // (with its new connections) no longer runs every round.
    let rounds = scripted
        .recorded()
        .iter()
        .filter(|g| **g == CADENCE)
        .count();
    let sml_calls = side.sml_calls.load(Ordering::SeqCst);
    assert!(
        rounds > sml_calls as usize,
        "skipped rounds must not call sml (rounds {rounds}, sml calls {sml_calls})"
    );

    // Recovery: sml succeeds → the retry recovers the pin and clears
    // the retry report (the pacer's "finality" backoff resets with it —
    // a later outage would start at the 5 s base again; the reset
    // itself is the pacer-level shape `a_success_resets_the_next_gap_to_base`
    // pins).
    side.set_sml_fail(0);
    wait_snapshot(
        guard.core(),
        "recovery clears the report",
        Duration::from_secs(60),
        |s| s.sync.last_error.is_none() && s.sync.next_retry_secs.is_none(),
    );

    let t0 = Instant::now();
    guard.stop();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the 5 s bound holds mid backoff wait)",
        t0.elapsed()
    );
}

/// A wall-clock jump (the computer woke from sleep) resets the steady
/// finality backoff to the 5 s base mid-outage — the jump check the
/// startup backoff has (P5-FX-017c) applies to the "finality" key too.
#[test]
fn a_wall_clock_jump_resets_the_steady_finality_backoff() {
    let dir = data_dir();
    let scripted = Arc::new(ScriptedClock::new(7, None));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone();
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO).with_sml_fail(u32::MAX);
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(60), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });
    guard.drv().spawn_pump(CADENCE);

    // Three post-startup failures: gaps 5, 10, 20 (calls 2..=4).
    wait_report(&side, guard.core(), 2, 5, "the first retry gap");
    wait_report(&side, guard.core(), 3, 10, "the second retry gap");
    wait_report(&side, guard.core(), 4, 20, "the third retry gap");
    // The machine slept through more than 3× the expected gap.
    let last = guard
        .core()
        .snapshot()
        .sync
        .next_retry_secs
        .expect("the third gap is reported");
    let before = side.sml_calls.load(Ordering::SeqCst);
    scripted.jump(Duration::from_secs(last * 3 + 30));
    // The next retry after the wake starts the backoff over (5 s base).
    wait_report(&side, guard.core(), before + 1, 5, "the post-jump gap");
    let nr = guard
        .core()
        .snapshot()
        .sync
        .next_retry_secs
        .expect("the post-jump gap is reported");
    assert!(
        in_band_secs(nr, 5),
        "the jump resets the backoff to the 5 s base: {nr}"
    );

    let t0 = Instant::now();
    guard.stop();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the 5 s bound holds mid backoff wait)",
        t0.elapsed()
    );
}

/// P6-A2e (finding 023): the machine sleeps WHILE A ROUND RUNS — the
/// round's wall stretches beyond 3× the round interval. The pump runs
/// ONE catch-up pass at once (no timer wait), and a slow pass never
/// chains another: over 9 pump iterations the fake side's 25 s
/// mid-round jump (bound 3×7 s = 21 s) fires a pass on iterations 1, 3
/// and 5 — pump calls go 2, 1, 2, 1, 2, 1, 2, 1, 2 (= 14, not 18 and
/// not 9).
#[test]
fn a_mid_round_wall_jump_runs_one_catch_up_pass_at_once() {
    let dir = data_dir();
    // speedup 0: the waits are nominal-only (instant real); the park
    // freezes both counters in a 600 ms read window.
    let scripted = Arc::new(ScriptedClock::new(0, Some(9)));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone();
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    // The machine slept 25 s mid-round on every round — beyond the 3×
    // bound of the 7 s cadence (21 s).
    let side =
        FakeSide::new(0, Duration::ZERO).with_wall_jump(Duration::from_secs(25), scripted.clone());
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(60), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });
    guard.drv().spawn_pump(CADENCE);

    // Park at the 10th wait: 9 iterations done (the 5th round is still
    // its own), so the counters freeze at (10 waits, 14 pump calls).
    let t0 = Instant::now();
    let mut stable = 0;
    loop {
        let rec = scripted.recorded().len();
        let rnd = side.pump_calls.lock().unwrap().len();
        if rec == 10 && rnd == 14 {
            stable += 1;
            if stable >= 3 {
                break; // three frozen reads inside the 600 ms park
            }
        } else {
            stable = 0;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no park window within 30 s (recorded {rec}, calls {rnd})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let t1 = Instant::now();
    guard.stop();
    assert!(
        t1.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the 5 s bound holds mid park)",
        t1.elapsed()
    );
}

/// P6-A2e (finding 023): the quiet negative — without a wall jump the
/// pump NEVER runs a catch-up pass: exactly one round per timer tick
/// (frozen at the park: 10 waits recorded, 9 rounds done, the 10th
/// waiting).
#[test]
fn a_quiet_steady_cadence_runs_no_catch_up_passes() {
    let dir = data_dir();
    let scripted = Arc::new(ScriptedClock::new(0, Some(9)));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone();
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO); // fast rounds, no jump
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(60), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });
    guard.drv().spawn_pump(CADENCE);

    let t0 = Instant::now();
    let mut stable = 0;
    loop {
        let rec = scripted.recorded().len();
        let rnd = side.pump_calls.lock().unwrap().len();
        if rec == 10 && rnd == 9 {
            stable += 1;
            if stable >= 3 {
                break;
            }
        } else {
            stable = 0;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no park window within 30 s (recorded {rec}, calls {rnd})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let t1 = Instant::now();
    guard.stop();
    assert!(
        t1.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the 5 s bound holds mid park)",
        t1.elapsed()
    );
}

/// P5-FX-005 (contract change): a restart whose new config the parser
/// refuses (the `socks5` URL has no host:port — refused BEFORE any
/// teardown, no DNS involved) must NOT cost the running Core: it
/// returns [`RestartError::Kept`] with the still-running old pair, the
/// old `Core` still answers `snapshot()`, and the pair restarts again
/// with a good config — the session never died.
#[test]
fn restart_with_unparseable_proxy_keeps_the_running_core() {
    let dir = data_dir();
    // A running Core (fake side + fake broadcaster; nothing is dialed).
    let (core, driver) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let mut guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::from_millis(100));
    set_spv_side(Arc::new(side)).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");
    let snap0 = guard.core().snapshot();

    // The unparseable proxy: `socks5://not-a-proxy` has no `host:port`.
    let mut bad = cfg(&dir);
    bad.socks5 = Some("socks5://not-a-proxy".into());
    let (core, driver) = guard.take_parts();
    match driver.restart(core, bad, None) {
        Err(RestartError::Kept { pair, error }) => {
            let (core, driver) = pair; // the old pair — still running
            // The old pair is guarded again BEFORE the next assertion.
            guard.rearm(core, driver);
            assert!(
                error.to_string().contains("not host:port"),
                "the Kept error carries the parse refusal: {error}"
            );
            // The old Core still answers (same runtime, same slot).
            let snap1 = guard.core().snapshot();
            assert_eq!(
                snap1.sync.phase, snap0.sync.phase,
                "the old Core is untouched: {snap0:?} vs {snap1:?}"
            );
            // And the session survives: the kept pair restarts with a
            // good config (a dead session would fail at the take).
            let (core, driver) = guard.take_parts();
            let (core2, driver2) = driver
                .restart(core, cfg(&dir), None)
                .expect("the kept pair restarts with a good config");
            guard.rearm(core2, driver2);
            guard.stop();
        }
        Err(other) => panic!("an unparseable proxy must Kept the pair, got: {other:?}"),
        Ok(pair) => {
            // Re-hold the running pair so the unwind stops it.
            guard.rearm(pair.0, pair.1);
            panic!("an unparseable proxy must fail the restart")
        }
    }
}

// ---------------------------------------------------------------------------
// P5-FX-011: rebroadcast unmined own txs on a timer; real peer counts
// (Fable 011 / the owner's D8): the `on_new_peer` hook had no caller, so an
// unmined tx was never re-sent and the peer count never left 0. The steady
// round now re-sends the unmined set every 10 minutes (first round after
// start included — the registry is reloaded from the ledger at startup)
// and publishes the side's peer facts as `PeersChanged`.

/// A minimal own tx (the fund_tx shape in `tests/events.rs`): a single
/// input, a single p2pkh-shaped output — the bytes are irrelevant to the
/// rebroadcast machinery, only the txid matters.
fn own_tx(tag: u8) -> RawTx {
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(&[0x42u8; 20]);
    script.extend_from_slice(&[0x88, 0xac]);
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([tag; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 1_000,
            script,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// Drain the event stream up to `cap` events (whatever has arrived).
fn drain_events(rx: &mut tokio::sync::broadcast::Receiver<Event>, cap: usize) -> Vec<Event> {
    let mut out = Vec::new();
    while out.len() < cap {
        match rx.try_recv() {
            Ok(ev) => out.push(ev),
            Err(_) => break,
        }
    }
    out
}

/// The card's test 1 (3 peers → the count that moved off 0): the round
/// publishes `PeersChanged { connected: 3 }` and the snapshot carries it;
/// quiet rounds emit nothing; recovery and the next dip each behave —
/// `LowPeers` fires exactly once per dip.
#[test]
fn peer_facts_publish_and_low_peers_once_per_dip() {
    let dir = data_dir().join("peer-facts");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (core, driver) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO);
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");
    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(30), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });

    // Three handshaken peers spanning one /16 (all loopback).
    side.set_facts(3, 1);
    let mut rx = guard.core().subscribe();
    guard.drv().steady_round(None);

    // The UI's "3/8 peers": both the event and the cached snapshot.
    let snap = guard.core().snapshot();
    assert_eq!(
        snap.peers,
        PeerSummary {
            connected: 3,
            limit: 8,
            distinct_subnets: 1
        },
        "the published summary is the side's facts plus the configured limit: {snap:?}"
    );
    let evs = drain_events(&mut rx, 50);
    let mut saw_changed = false;
    let mut low_peers = 0;
    for ev in evs {
        match ev {
            Event::PeersChanged(p)
                if p.connected == 3 && p.limit == 8 && p.distinct_subnets == 1 =>
            {
                saw_changed = true;
            }
            Event::Warning(CoreWarning::LowPeers(3)) => low_peers += 1,
            _ => {}
        }
    }
    assert!(
        saw_changed,
        "the round emitted PeersChanged with the live facts"
    );
    assert_eq!(
        low_peers, 1,
        "3 below the limit of 8 warns exactly once on the dip"
    );

    // Quiet rounds: same facts → no `PeersChanged`, no second warning.
    guard.drv().steady_round(None);
    guard.drv().steady_round(None);
    let evs = drain_events(&mut rx, 50);
    for ev in evs {
        match ev {
            Event::PeersChanged(_) => panic!("facts unchanged → no PeersChanged"),
            Event::Warning(CoreWarning::LowPeers(_)) => {
                panic!("the dip latch held — LowPeers must fire once per dip")
            }
            _ => {}
        }
    }

    // Recovery: 9 ≥ 8 → the change is published, the dip clears.
    side.set_facts(9, 2);
    guard.drv().steady_round(None);
    let evs = drain_events(&mut rx, 50);
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::PeersChanged(p) if p.connected == 9)),
        "recovery publishes the new count"
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, Event::Warning(CoreWarning::LowPeers(_)))),
        "recovered — no warning"
    );

    // The NEXT dip (1 < 8) warns again — the latch is per dip, not once ever.
    side.set_facts(1, 1);
    guard.drv().steady_round(None);
    let evs = drain_events(&mut rx, 50);
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Warning(CoreWarning::LowPeers(1)))),
        "the next dip warns again"
    );

    guard.stop();
}

/// The card's test 2 (an own unmined tx is sent again after 10 minutes):
/// the first steady round re-sends it (the timer's start), a round right
/// after sends nothing, 599 s still nothing, and the 600 s mark re-sends
/// the same tx (D8: "then every 10 minutes while it stays unmined").
#[test]
fn rebroadcast_repeats_every_ten_minutes() {
    let dir = data_dir().join("rebroadcast-timer");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let scripted = Arc::new(ScriptedClock::new(0, None));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone(); // upcast
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO);
    set_spv_side(Arc::new(side)).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");
    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(30), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });

    // A mid-session send (B3-2's confirm shape): registered in the
    // runtime's registry — with no wallet here, the registry alone is
    // what the timer re-sends.
    let tx = own_tx(7);
    spv_register_own(&tx);

    // The first steady round: the timer starts — the tx goes out.
    guard.drv().steady_round(None);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        1,
        "the first steady round rebroadcasts the unmined set"
    );
    assert_eq!(
        broadcaster.recorded.lock().unwrap().as_slice(),
        [tx.txid()],
        "it sent our tx"
    );

    // Right after: the 10-minute period has not elapsed.
    guard.drv().steady_round(None);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        1,
        "no rebroadcast before the period elapses"
    );

    // 599 s: one short of the period.
    scripted.jump(Duration::from_secs(599));
    guard.drv().steady_round(None);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        1,
        "599 s is not 10 minutes"
    );

    // The 600 s mark: the same tx goes out again.
    scripted.jump(Duration::from_secs(1));
    guard.drv().steady_round(None);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        2,
        "10 minutes later the unmined tx is re-sent"
    );
    assert_eq!(
        broadcaster.recorded.lock().unwrap().as_slice(),
        [tx.txid(), tx.txid()],
        "the re-send is the SAME tx"
    );

    guard.stop();
}

/// Fable 013 (P6-W4): a confirm made while the driver has the SPV runtime
/// checked out ends with the tx in the STORED runtime's own set — not in a
/// second, throwaway runtime that the put-back drops. `spv_register_own` must
/// not build a second runtime while `spv_out`; it queues the fact and the
/// driver drains it on put-back (FIFO). Red on main: the unfixed path builds
/// a second runtime (one extra `RecordingBroadcaster` layer per confirm) and
/// registers the tx into it, so the stored runtime never tracks it.
/// P6-G30: this test's stop-on-drop cleanup (previously the local
/// `CheckoutGuard`) now comes from the shared `CoreStop` in core_guard.rs.
#[test]
fn confirm_during_checked_out_runtime_lands_in_stored_runtime() {
    let dir = data_dir().join("checkout-confirm");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let scripted = Arc::new(ScriptedClock::new(0, None));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone(); // upcast
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    // Cleanup on every exit path (including assertion panics) — see CoreStop.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO);
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");
    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(30), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });

    // Baseline: the process-wide build counter. It accumulates across every
    // test in this binary (each one's startup `ensure_spv` builds a runtime),
    // so we measure the DELTA, never the absolute value. A confirm made while
    // the runtime is checked out must not build a second one.
    let builds_before = rl_core::spv::spv_build_count();

    // Block the next pump round inside the side: it takes the runtime OUT of
    // the slot (spv_out) and parks in `pump` until released.
    side.hang.store(true, Ordering::SeqCst);
    let pump_thread = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });

    // Wait for the checkout to actually be in effect (the round has taken the
    // runtime out and is parked in the side's pump) — a condition wait, not a
    // fixed sleep.
    let t0 = Instant::now();
    loop {
        if side.pump_active() {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the round never reached the side's pump (runtime never checked out)"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // THREE confirms while the runtime is checked out: each must queue (not
    // build a second runtime). They drain FIFO when the round puts it back.
    let txs = [own_tx(1), own_tx(2), own_tx(3)];
    for tx in &txs {
        rl_core::spv::spv_register_own(tx);
    }

    // Release the round: it completes, stores the runtime back, and drains the
    // queued facts into it.
    side.release();
    pump_thread.join().expect("the pump round thread joins");

    // One runtime identity: the confirms did not build a second runtime (which
    // would also have added a RecordingBroadcaster layer to the slot's
    // broadcaster — the build count is the layer count's proxy).
    let builds_after = rl_core::spv::spv_build_count();
    assert_eq!(
        builds_after, builds_before,
        "a confirm during a checked-out runtime must not build a second runtime"
    );

    // Drain order: all three queued confirms are replayed (FIFO) into the
    // stored runtime's own set.
    for (i, tx) in txs.iter().enumerate() {
        assert!(
            rl_core::spv::spv_own_tracked(tx.txid()),
            "queued confirm #{i} landed in the stored runtime's own set"
        );
    }
    // `guard` drops here -> driver.stop(core) on every exit path.
}

/// The card's test 3 (a fresh process with an unmined `OwnBroadcast` row
/// rebroadcasts in its first round): the registry is empty at process
/// start, so the startup reload re-registers the ledger row (`Pending`,
/// relay count 0, raw kept) before the first steady round runs.
#[test]
fn fresh_process_rebroadcasts_the_ledger_row_in_its_first_round() {
    let dir = data_dir().join("fresh-process");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("regtest").join("wallets")).unwrap();

    // The PREVIOUS session's state: a wallet db with one unmined own
    // broadcast — `OwnBroadcast` books a Pending row (relay 0, raw kept).
    let tx = own_tx(11);
    let txid = tx.txid();
    let path = dir.join("regtest").join("wallets").join("w.sqlite");
    {
        let mut ledger = Ledger::create(&path, Params::REGTEST).expect("the ledger creates");
        ledger
            .apply(&LedgerEvent::OwnBroadcast { tx })
            .expect("the row books");
    }

    // The FRESH process: a new runtime with an empty registry.
    let scripted = Arc::new(ScriptedClock::new(0, None));
    let clock: Arc<dyn rl_core::driver::RetryClock> = scripted.clone(); // upcast
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the fresh process starts");
    // P6-G30: a panic must still free the process-wide Core slot.
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO);
    set_spv_side(Arc::new(side)).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");
    // `Core::start` opened the single existing wallet db itself (core.rs:
    // exactly the one wallet per data dir) — no create here; the row survives.
    assert!(
        guard.core().wallet_status().exists,
        "the fresh process opened the existing wallet db"
    );

    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(30), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });

    // The first steady round: the startup reload put the row in the
    // registry, so the timer's first run re-sends it.
    guard.drv().steady_round(None);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        1,
        "the first round rebroadcasts the loaded row"
    );
    assert_eq!(
        broadcaster.recorded.lock().unwrap().as_slice(),
        [txid],
        "it re-sent THAT tx"
    );

    // And the timer holds: no second send before the period.
    guard.drv().steady_round(None);
    assert_eq!(
        broadcaster.broadcasts.load(Ordering::SeqCst),
        1,
        "no re-send before 10 minutes"
    );

    guard.stop();
}

// ---------------------------------------------------------------------------
// P6-X26: the own-send rebroadcast registry follows the ledger (an undo while
// the runtime is checked out, a send in flight, a row-less entry, a failed
// undo write).

/// P6-X26: an inner broadcaster whose FIRST call (the foreground send) parks
/// until `open`, then returns `Ok` when `first_ok` (else `Err`); every later
/// call (a rebroadcast, a retry) returns at once, `Ok` when `later_ok`. It
/// records the txid of every call.
///
/// P6-X53: a failure is `BroadcastRejected { reason, .. }` when `reject` holds a
/// reason (two peers refused it), else `Other`; with `unconfirmed` set, a
/// success first notes the txid Unconfirmed (what `broadcast_tx` does at its
/// deadline), so the recorder raises the "waiting for the network" caveat.
#[derive(Clone, Default)]
struct GatedBroadcaster {
    sent: Arc<Mutex<Vec<Txid>>>,
    entered: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
    first_ok: Arc<AtomicBool>,
    later_ok: Arc<AtomicBool>,
    reject: Arc<Mutex<Option<String>>>,
    unconfirmed: Arc<AtomicBool>,
    /// P6-X56: a success first notes the txid "one peer only".
    one_peer: Arc<AtomicBool>,
}

impl GatedBroadcaster {
    /// How many calls carried `id`.
    fn count(&self, id: Txid) -> usize {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|t| **t == id)
            .count()
    }
}

impl Broadcaster for GatedBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let id = tx.txid();
        let first = {
            let mut sent = self.sent.lock().unwrap();
            sent.push(id);
            sent.len() == 1
        };
        Box::pin(async move {
            let ok = if first {
                self.entered.store(true, Ordering::SeqCst);
                while !self.open.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                self.first_ok.load(Ordering::SeqCst)
            } else {
                self.later_ok.load(Ordering::SeqCst)
            };
            if ok {
                if self.unconfirmed.load(Ordering::SeqCst) {
                    rl_spv::broadcast::mark_unconfirmed(id);
                }
                if self.one_peer.load(Ordering::SeqCst) {
                    rl_spv::broadcast::mark_one_peer(id);
                }
                Ok(id)
            } else if let Some(reason) = self.reject.lock().unwrap().clone() {
                Err(CoreError::BroadcastRejected { reason, fee: false })
            } else {
                Err(CoreError::Other("no sender accepted the tx".into()))
            }
        })
    }
}

/// P6-X26: a foreground send through the production recorder (what
/// `Core::confirm` hands the tx to), on its own thread and runtime.
fn x26_send(b: &GatedBroadcaster, tx: &RawTx) -> std::thread::JoinHandle<Result<Txid, CoreError>> {
    let rec = rl_core::RecordingBroadcaster::new(Arc::new(b.clone()));
    let tx = tx.clone();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(rec.broadcast(&tx))
    })
}

/// P6-X26: wait (bounded) for a condition another thread sets.
fn x26_wait(what: &str, done: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// P6-X26: the row's status, read through a second connection.
fn x26_row(path: &std::path::Path, txid: Txid) -> Option<TxStatus> {
    Ledger::open(path, Params::REGTEST)
        .expect("the ledger opens")
        .status_of(&txid)
        .expect("status_of")
}

/// P6-X26: a steady core with a wallet db (the ledger the record writes to),
/// the hangable fake side, and `b` as the inner broadcaster. Returns the
/// wallet db path.
fn x26_core(tag: &str, b: Arc<dyn Broadcaster>) -> (CoreStop, FakeSide, PathBuf) {
    let dir = data_dir().join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    let wallets = dir.join("regtest").join("wallets");
    std::fs::create_dir_all(&wallets).unwrap();
    let path = wallets.join("w.sqlite");
    drop(Ledger::create(&path, Params::REGTEST).expect("the ledger creates"));
    let clock: Arc<dyn rl_core::driver::RetryClock> = Arc::new(ScriptedClock::new(0, None));
    let (core, driver) = LiveDriver::start_with_clock(cfg(&dir), connect_list(), clock)
        .expect("the driver starts a core");
    let guard = CoreStop::new(core, driver);
    let side = FakeSide::new(0, Duration::ZERO);
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    set_broadcaster(b).expect("the broadcaster wires");
    assert!(
        guard.core().wallet_status().exists,
        "the core opened the wallet db"
    );
    guard.drv().spawn_startup();
    wait_snapshot(guard.core(), "steady state", Duration::from_secs(30), |s| {
        s.sync.phase == SyncPhase::SteadyState
    });
    (guard, side, path)
}

/// P6-X26 (a1F F1 = a4F F1 = a4N F1): a send recorded with the runtime in the
/// slot fails while a pump round has the runtime checked out (`spv_out`).
/// The undo removed the row on disk only; the stored runtime's registry kept
/// the tx, and the next rebroadcast re-sent a send the user was told failed
/// (every 10 minutes for 48 h, with no row and no hold on its inputs). Now
/// the put-back settles the queued undo before the round's rebroadcast, and
/// a retry of the same txid is recorded again. Red on 467e7d1b: the stored
/// runtime still tracks the tx (and the rebroadcast sends it).
#[test]
fn x26_an_undo_while_the_runtime_is_checked_out_leaves_the_registry() {
    let gated = GatedBroadcaster::default();
    let (guard, side, path) = x26_core("x26-undo-out", Arc::new(gated.clone()));
    let tx = own_tx(61);
    let txid = tx.txid();

    // The send is recorded with the runtime in the slot, then parks in its
    // broadcast.
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    assert!(
        rl_core::spv::spv_own_tracked(txid),
        "recorded in the slot's runtime"
    );

    // A pump round takes the runtime out and parks in the side.
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());

    // The broadcast fails while the runtime is out: the undo lands, and its
    // freed coins reach the GUI at once (a `BalanceChanged`, a1F F1 part 4).
    let mut rx = guard.core().subscribe();
    gated.open.store(true, Ordering::SeqCst);
    assert!(
        send.join().expect("the send joins").is_err(),
        "the send failed"
    );
    assert_eq!(x26_row(&path, txid), None, "the record is undone");
    let mut balance_events = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, Event::BalanceChanged(_)) {
            balance_events += 1;
        }
    }
    assert!(
        balance_events > 0,
        "the db-only undo announces the freed coins"
    );

    // The round puts the runtime back.
    side.release();
    pump.join().expect("the pump round joins");
    assert!(
        !rl_core::spv::spv_own_tracked(txid),
        "the stored runtime's registry follows the ledger"
    );

    // The next round's rebroadcast (due: another own send is unmined) hands
    // the broadcaster the other send only.
    let other = own_tx(62);
    spv_register_own(&other);
    guard.drv().steady_round(None);
    assert_eq!(gated.count(other.txid()), 1, "the rebroadcast ran");
    assert_eq!(gated.count(txid), 1, "the failed send never went out again");

    // A retry over the same coins builds the same txid: it is recorded again.
    gated.later_ok.store(true, Ordering::SeqCst);
    let retry = x26_send(&gated, &tx).join().expect("the retry joins");
    assert_eq!(retry.expect("the retry is sent"), txid);
    assert_eq!(
        x26_row(&path, txid),
        Some(TxStatus::Pending),
        "the retry has its row"
    );
    assert!(rl_core::spv::spv_own_tracked(txid));
    guard.stop();
}

/// P6-X26-R: a send recorded db-only (the runtime checked out) whose broadcast
/// fails after a peer relayed it keeps its row and the hold on its inputs
/// (the ledger's rule). It was in no registry until a restart's reload: no
/// rebroadcast and no 48 h drop meanwhile. The put-back's settle now brings
/// the kept row into the stored runtime's registry. Red without the reload in
/// `undo_own`: the stored runtime does not track the tx.
#[test]
fn x26_a_relayed_send_recorded_while_out_joins_the_registry_at_the_put_back() {
    let gated = GatedBroadcaster::default();
    let (guard, side, path) = x26_core("x26-relayed-out", Arc::new(gated.clone()));
    let tx = own_tx(66);
    let txid = tx.txid();

    // A pump round takes the runtime out and parks in the side.
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());

    // The send is recorded on the db only, then parks in its broadcast.
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));

    // A peer relays the tx back (what `on_seen` writes for a wallet tx; this
    // fake tx pays no wallet address, so the count is set directly), then the
    // broadcast reports a failure.
    let relayed = rusqlite::Connection::open(&path)
        .expect("a second connection")
        .execute(
            "UPDATE transactions SET relay_peer_count = 1 WHERE txid = ?1",
            [txid.as_bytes().to_vec()],
        )
        .expect("the relay count is written");
    assert_eq!(relayed, 1, "the recorded row");
    gated.open.store(true, Ordering::SeqCst);
    assert!(
        send.join().expect("the send joins").is_err(),
        "the send failed"
    );
    assert_eq!(
        x26_row(&path, txid),
        Some(TxStatus::Pending),
        "a row a peer relayed stays"
    );

    // The round puts the runtime back: the kept row joins its registry.
    side.release();
    pump.join().expect("the pump round joins");
    assert!(
        rl_core::spv::spv_own_tracked(txid),
        "the kept send is in the registry (rebroadcast, 48 h rule)"
    );
    guard.stop();
}

/// P6-X26 (a4G F3 = a1G F3): the steady rebroadcast must not send a tx whose
/// first broadcast is still in flight, so that attempt alone decides whether
/// the record stands (a rebroadcast that reached a peer while the first
/// attempt then failed and undid the record would pay after "not sent").
/// Red on 467e7d1b: the timer is unset in a fresh session, so the first
/// steady round re-sends the in-flight tx.
#[test]
fn x26_a_send_in_flight_is_not_rebroadcast() {
    let gated = GatedBroadcaster::default();
    gated.first_ok.store(true, Ordering::SeqCst);
    let (guard, _side, path) = x26_core("x26-in-flight", Arc::new(gated.clone()));
    let tx = own_tx(63);
    let txid = tx.txid();
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });

    guard.drv().steady_round(None);
    assert_eq!(
        gated.count(txid),
        1,
        "no rebroadcast while the first broadcast is in flight"
    );

    gated.open.store(true, Ordering::SeqCst);
    assert_eq!(send.join().expect("the send joins").expect("sent"), txid);
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));

    // The attempt returned: the timer re-sends it as before.
    guard.drv().steady_round(None);
    assert_eq!(
        gated.count(txid),
        2,
        "rebroadcast once the attempt returned"
    );
    guard.stop();
}

/// P6-X26 belt: a registry entry whose ledger row is gone (an undone send) is
/// dropped by the rebroadcast step and never re-sent, however it got there.
/// Red on 467e7d1b: the rebroadcast sends it.
#[test]
fn x26_the_rebroadcast_drops_an_entry_with_no_row() {
    let b = FakeBroadcaster::default();
    let (guard, _side, path) = x26_core("x26-rowless", Arc::new(b.clone()));
    let tx = own_tx(64);
    spv_register_own(&tx);
    assert!(rl_core::spv::spv_own_tracked(tx.txid()));
    // The row goes behind the registry's back (the checked-out undo's write).
    Ledger::open(&path, Params::REGTEST)
        .expect("the ledger opens")
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: tx.txid() })
        .expect("the undo applies");
    assert_eq!(x26_row(&path, tx.txid()), None);

    guard.drv().steady_round(None);
    assert_eq!(
        b.broadcasts.load(Ordering::SeqCst),
        0,
        "a row-less entry is never re-sent"
    );
    assert!(
        !rl_core::spv::spv_own_tracked(tx.txid()),
        "it left the registry"
    );
    guard.stop();
}

/// P6-X26 (a4G F4): the undo's write fails while the runtime is checked out
/// (another connection holds the wallet db's write lock). It was only logged,
/// and the hold on the inputs stayed until a restart. The put-back now tries
/// it again. Red on 467e7d1b: the row is still there after the put-back.
#[test]
fn x26_a_failed_undo_write_is_retried_on_the_put_back() {
    let gated = GatedBroadcaster::default();
    let (guard, side, path) = x26_core("x26-undo-retry", Arc::new(gated.clone()));
    let tx = own_tx(65);
    let txid = tx.txid();
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());

    // Another connection holds the write lock: the undo's write fails (busy).
    let lock = rusqlite::Connection::open(&path).expect("a second connection");
    lock.execute_batch("BEGIN IMMEDIATE")
        .expect("the write lock");
    gated.open.store(true, Ordering::SeqCst);
    assert!(
        send.join().expect("the send joins").is_err(),
        "the send failed"
    );
    lock.execute_batch("ROLLBACK")
        .expect("the lock is released");
    drop(lock);
    assert_eq!(
        x26_row(&path, txid),
        Some(TxStatus::Pending),
        "the undo's write failed: the record and its hold are still there"
    );

    side.release();
    pump.join().expect("the pump round joins");
    assert_eq!(x26_row(&path, txid), None, "the put-back undid it");
    assert!(!rl_core::spv::spv_own_tracked(txid));
    guard.stop();
}

// ---------------------------------------------------------------------------
// P6-X53 (fix-check T1, T3): post-send caveats on the Core's bus, a silent
// rebroadcast, and "nothing was recorded" only when the record is gone.

/// P6-X53: the `CoreWarning::Message` texts that have arrived on `rx`.
fn x53_warnings(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = ev {
            out.push(m);
        }
    }
    out
}

/// P6-X53: the caveat an Unconfirmed send raises (no reject reason).
fn x53_unconfirmed_caveat() -> String {
    format!(
        "{}. {}",
        rl_core::broadcast::UNCONFIRMED_WARNING,
        rl_core::broadcast::COINS_RESERVED
    )
}

/// P6-X53: the text a refused send whose record stayed comes back with.
fn x53_kept_refusal(reason: &str) -> String {
    format!(
        "{} ({reason}). {}.",
        rl_core::broadcast::REFUSED_BY_TWO_PEERS,
        rl_core::broadcast::MAY_STILL_GO_THROUGH
    )
}

/// P6-X53 (T3, a1 Gemini F2): a send that ends Unconfirmed while a pump round
/// has the runtime checked out still raises its caveat ("waiting for the
/// network ... coins stay reserved"), before the put-back. Red on 41ba3828:
/// `emit_broadcast_warnings` went through `rt.spv`, which is `None` then, and
/// dropped every warning.
#[test]
fn x53_caveats_arrive_while_the_runtime_is_checked_out() {
    let gated = GatedBroadcaster::default();
    gated.first_ok.store(true, Ordering::SeqCst);
    gated.open.store(true, Ordering::SeqCst);
    gated.unconfirmed.store(true, Ordering::SeqCst);
    let (guard, side, path) = x26_core("x53-caveat-out", Arc::new(gated.clone()));
    let tx = own_tx(71);
    let txid = tx.txid();

    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());

    let mut rx = guard.core().subscribe();
    assert_eq!(
        x26_send(&gated, &tx)
            .join()
            .expect("the send joins")
            .expect("sent"),
        txid
    );
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));
    let warnings = x53_warnings(&mut rx);
    assert!(
        warnings.contains(&x53_unconfirmed_caveat()),
        "the caveat arrives while the runtime is out: {warnings:?}"
    );

    side.release();
    pump.join().expect("the pump round joins");
    guard.stop();
}

/// P6-X53 (T3, a1 Fable F4): the steady rebroadcast of a send the wallet
/// already knew (`OwnRecord::Known`) is silent on success, even when it ends
/// Unconfirmed (peers that hold the tx do not echo it); the first send still
/// raises its caveat. Red on 41ba3828: the rebroadcast repeated "Sent —
/// waiting for the network to confirm it ..." every 10 minutes.
#[test]
fn x53_a_rebroadcast_of_a_known_send_is_silent() {
    let gated = GatedBroadcaster::default();
    gated.first_ok.store(true, Ordering::SeqCst);
    gated.later_ok.store(true, Ordering::SeqCst);
    gated.open.store(true, Ordering::SeqCst);
    gated.unconfirmed.store(true, Ordering::SeqCst);
    let (guard, _side, _path) = x26_core("x53-rebroadcast-quiet", Arc::new(gated.clone()));
    let tx = own_tx(72);
    let txid = tx.txid();

    let mut rx = guard.core().subscribe();
    assert_eq!(
        x26_send(&gated, &tx)
            .join()
            .expect("the send joins")
            .expect("sent"),
        txid
    );
    let first = x53_warnings(&mut rx);
    assert!(
        first.contains(&x53_unconfirmed_caveat()),
        "the first send raises its caveat: {first:?}"
    );

    guard.drv().steady_round(None);
    assert!(gated.count(txid) >= 2, "the rebroadcast re-sent it");
    let again = x53_warnings(&mut rx);
    assert!(
        !again.contains(&x53_unconfirmed_caveat()),
        "a rebroadcast repeats no caveat: {again:?}"
    );
    guard.stop();
}

/// P6-X53 (T1 a): two peers refuse a send the network had already shown (a
/// peer relayed it while the broadcast was out): the ledger keeps the row and
/// its hold, so the send must not come back as `BroadcastRejected` (the GUI
/// and CLI append "Nothing was recorded; you can send again" to that). It
/// says the payment may still go through. Red on 41ba3828: the result was
/// `BroadcastRejected` while the row stood.
#[test]
fn x53_a_refused_send_the_network_showed_is_not_reported_as_undone() {
    let gated = GatedBroadcaster::default();
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, _side, path) = x26_core("x53-refused-kept", Arc::new(gated.clone()));
    let tx = own_tx(73);
    let txid = tx.txid();

    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    let relayed = rusqlite::Connection::open(&path)
        .expect("a second connection")
        .execute(
            "UPDATE transactions SET relay_peer_count = 1 WHERE txid = ?1",
            [txid.as_bytes().to_vec()],
        )
        .expect("the relay count is written");
    assert_eq!(relayed, 1, "the recorded row");
    gated.open.store(true, Ordering::SeqCst);
    match send.join().expect("the send joins") {
        Err(CoreError::Other(m)) => assert_eq!(m, x53_kept_refusal("tx: bad-txns")),
        other => panic!("a kept row is not reported as undone: {other:?}"),
    }
    assert_eq!(
        x26_row(&path, txid),
        Some(TxStatus::Pending),
        "the row a peer relayed stays"
    );
    assert!(rl_core::spv::spv_own_tracked(txid), "and stays registered");
    guard.stop();
}

/// P6-X53 (T1 b): two peers refuse a send whose undo cannot be written (the
/// runtime is checked out and another connection holds the write lock): the
/// row and its hold stay until the put-back retries, so the refusal must not
/// say nothing was recorded. Red on 41ba3828: `BroadcastRejected`.
#[test]
fn x53_a_refused_send_whose_undo_failed_is_not_reported_as_undone() {
    let gated = GatedBroadcaster::default();
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, side, path) = x26_core("x53-refused-busy", Arc::new(gated.clone()));
    let tx = own_tx(74);
    let txid = tx.txid();
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());

    let lock = rusqlite::Connection::open(&path).expect("a second connection");
    lock.execute_batch("BEGIN IMMEDIATE")
        .expect("the write lock");
    gated.open.store(true, Ordering::SeqCst);
    let result = send.join().expect("the send joins");
    lock.execute_batch("ROLLBACK")
        .expect("the lock is released");
    drop(lock);
    match result {
        Err(CoreError::Other(m)) => assert_eq!(m, x53_kept_refusal("tx: bad-txns")),
        other => panic!("a failed undo is not reported as undone: {other:?}"),
    }
    assert_eq!(
        x26_row(&path, txid),
        Some(TxStatus::Pending),
        "the undo's write failed: the record is still there"
    );

    side.release();
    pump.join().expect("the pump round joins");
    assert_eq!(x26_row(&path, txid), None, "the put-back undid it");
    guard.stop();
}

/// P6-X53 (review C2): the same transaction again after a refusal whose
/// undo could not be written (what the consolidation runner's 5 s retry
/// does with the kept-row refusal, which is not `BroadcastRejected`). The
/// queued undo is the only thing that will remove the row, so:
/// - a retry whose record fails leaves it queued;
/// - a retry whose record succeeds owns the undo again (`New`), and a second
///   refusal undoes the row.
///
/// Red before: the retry dropped the queued undo first and came back
/// `Known`, so the Pending row and the hold on its inputs outlived the
/// put-back (until the 48 h rule).
#[test]
fn x53_a_retry_after_a_failed_undo_owns_the_undo_again() {
    let gated = GatedBroadcaster::default();
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, side, path) = x26_core("x53-retry-undo", Arc::new(gated.clone()));
    let tx = own_tx(76);
    let txid = tx.txid();
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());

    // 1. Refused, and the undo's write fails (busy): the row stays, the
    //    undo is queued for the put-back.
    let lock = rusqlite::Connection::open(&path).expect("a second connection");
    lock.execute_batch("BEGIN IMMEDIATE")
        .expect("the write lock");
    gated.open.store(true, Ordering::SeqCst);
    match send.join().expect("the send joins") {
        Err(CoreError::Other(m)) => assert_eq!(m, x53_kept_refusal("tx: bad-txns")),
        other => panic!("a failed undo is not reported as undone: {other:?}"),
    }

    // 2. The same tx again while the db is still busy: the record fails, so
    //    nothing goes out, and the queued undo must stay queued.
    let again = x26_send(&gated, &tx).join().expect("the retry joins");
    assert!(again.is_err(), "the record failed: {again:?}");
    assert_eq!(gated.count(txid), 1, "a failed record sends nothing");
    lock.execute_batch("ROLLBACK")
        .expect("the lock is released");
    drop(lock);
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));

    // 3. And again with the db free: the old row is still there, yet this
    //    attempt owns the undo, so the second refusal removes the row and
    //    says so (`BroadcastRejected` = undone, nothing recorded).
    match x26_send(&gated, &tx).join().expect("the retry joins") {
        Err(CoreError::BroadcastRejected { reason: r, .. }) => assert_eq!(r, "tx: bad-txns"),
        other => panic!("the retry's refusal undoes the row: {other:?}"),
    }
    assert_eq!(gated.count(txid), 2, "the retry went out once");

    side.release();
    pump.join().expect("the pump round joins");
    assert_eq!(
        x26_row(&path, txid),
        None,
        "the row is gone after the put-back"
    );
    assert!(!rl_core::spv::spv_own_tracked(txid));
    guard.stop();
}

/// P6-X53 (T1 c, green guard): with no relay and a working db the refused
/// send is undone and stays `BroadcastRejected` (the approved "Nothing was
/// recorded" text and, for a fee reason, the Priority offer).
#[test]
fn x53_a_refused_send_that_was_undone_stays_broadcast_rejected() {
    let gated = GatedBroadcaster::default();
    gated.open.store(true, Ordering::SeqCst);
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, _side, path) = x26_core("x53-refused-undone", Arc::new(gated.clone()));
    let tx = own_tx(75);
    let txid = tx.txid();
    match x26_send(&gated, &tx).join().expect("the send joins") {
        Err(CoreError::BroadcastRejected { reason: r, .. }) => assert_eq!(r, "tx: bad-txns"),
        other => panic!("an undone refusal stays BroadcastRejected: {other:?}"),
    }
    assert_eq!(x26_row(&path, txid), None, "the record is undone");
    assert!(!rl_core::spv::spv_own_tracked(txid));
    guard.stop();
}

// ---------------------------------------------------------------------------
// P6-X56 (P6-X45b-d2 review C1): the production broadcaster stack records and
// announces a send once. `start_prepared` wires `RecordingBroadcaster(P2p)`
// and `ensure_spv` wrapped whatever was wired again: the inner layer saw the
// outer one's record (`Known`), consumed the send notes and stayed silent,
// and the outer layer found no notes. No caveat reached the GUI or the CLI
// for a live send.

/// P6-X56: a steady core wired as `LiveDriver::start_prepared` wires it, a
/// `RecordingBroadcaster` over the P2P layer, with `fake` as that layer.
fn x56_core(tag: &str, fake: &GatedBroadcaster) -> (CoreStop, FakeSide, PathBuf) {
    let stack = rl_core::RecordingBroadcaster::new(Arc::new(fake.clone()));
    x26_core(tag, Arc::new(stack))
}

/// P6-X56: hand `tx` to the broadcaster `Core::confirm` would use.
fn x56_send(tx: &RawTx) -> Result<Txid, CoreError> {
    let wired = rl_core::spv::spv_wired_broadcaster().expect("a broadcaster is wired");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime")
        .block_on(wired.broadcast(tx))
}

/// P6-X56: a fake P2P layer whose every send goes out.
fn x56_accepting() -> GatedBroadcaster {
    let gated = GatedBroadcaster::default();
    gated.first_ok.store(true, Ordering::SeqCst);
    gated.later_ok.store(true, Ordering::SeqCst);
    gated.open.store(true, Ordering::SeqCst);
    gated
}

/// P6-X56 (C1): a send through the production stack that comes back
/// Unconfirmed raises "Sent — waiting for the network to confirm it" exactly
/// once, goes to the network once, and its rebroadcast repeats no caveat.
/// Red on 9d757c28: no caveat arrives (two recording layers).
#[test]
fn x56_the_production_stack_raises_the_unconfirmed_caveat_once() {
    let gated = x56_accepting();
    gated.unconfirmed.store(true, Ordering::SeqCst);
    let (guard, _side, path) = x56_core("x56-unconfirmed", &gated);
    let tx = own_tx(81);
    let txid = tx.txid();

    let mut rx = guard.core().subscribe();
    assert_eq!(x56_send(&tx).expect("sent"), txid);
    let caveat = x53_unconfirmed_caveat();
    let warnings = x53_warnings(&mut rx);
    assert_eq!(
        warnings.iter().filter(|w| **w == caveat).count(),
        1,
        "the caveat arrives exactly once: {warnings:?}"
    );
    assert_eq!(gated.count(txid), 1, "one broadcast");
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));
    assert!(rl_core::spv::spv_own_tracked(txid));

    guard.drv().steady_round(None);
    assert!(gated.count(txid) >= 2, "the rebroadcast re-sent it");
    let again = x53_warnings(&mut rx);
    assert!(
        !again.contains(&caveat),
        "a rebroadcast repeats no caveat: {again:?}"
    );
    guard.stop();
}

/// P6-X56 (C1): a send through the production stack that only one peer took
/// raises "Sent to one peer only" exactly once. Red on 9d757c28: no caveat.
#[test]
fn x56_the_production_stack_raises_the_one_peer_caveat_once() {
    let gated = x56_accepting();
    gated.one_peer.store(true, Ordering::SeqCst);
    let (guard, _side, path) = x56_core("x56-one-peer", &gated);
    let tx = own_tx(82);
    let txid = tx.txid();

    let mut rx = guard.core().subscribe();
    assert_eq!(x56_send(&tx).expect("sent"), txid);
    let warnings = x53_warnings(&mut rx);
    assert_eq!(
        warnings
            .iter()
            .filter(|w| *w == rl_core::broadcast::ONE_PEER_WARNING)
            .count(),
        1,
        "the caveat arrives exactly once: {warnings:?}"
    );
    assert_eq!(gated.count(txid), 1, "one broadcast");
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));
    guard.stop();
}

/// P6-X56 (C1): a refusal through the production stack is undone once: the
/// row is gone, the registry dropped the send, the error is the refusal
/// (`BroadcastRejected`, "nothing was recorded"), and a plain accepted send
/// raises no warning at all.
#[test]
fn x56_the_production_stack_undoes_a_refusal_and_is_quiet_on_success() {
    let gated = GatedBroadcaster::default();
    gated.open.store(true, Ordering::SeqCst);
    gated.later_ok.store(true, Ordering::SeqCst);
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, _side, path) = x56_core("x56-refused", &gated);
    let tx = own_tx(83);
    let txid = tx.txid();

    let mut rx = guard.core().subscribe();
    let refused = x56_send(&tx);
    assert!(
        matches!(refused, Err(CoreError::BroadcastRejected { .. })),
        "the refusal comes back as it is: {refused:?}"
    );
    assert_eq!(x26_row(&path, txid), None, "the record is undone");
    assert!(!rl_core::spv::spv_own_tracked(txid));
    let mut balances = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, Event::BalanceChanged(_)) {
            balances += 1;
        }
    }
    assert!(balances > 0, "the undo announces the freed coins");

    // Every later call of the fake succeeds, with no note: a plain send.
    let plain = own_tx(84);
    assert_eq!(x56_send(&plain).expect("sent"), plain.txid());
    let warnings = x53_warnings(&mut rx);
    assert!(
        warnings.is_empty(),
        "a plain send warns nothing: {warnings:?}"
    );
    assert_eq!(x26_row(&path, plain.txid()), Some(TxStatus::Pending));
    guard.stop();
}

/// P6-X56 (X45b-d2 review C4): an undo on the wallet db whose balance read
/// fails after the row was deleted still answers "gone". The refusal comes
/// back as `BroadcastRejected` ("nothing was recorded"), not as "may still
/// go through", and nothing stays queued or tracked. The balance read is
/// made to fail by renaming the table only it reads, while the broadcast is
/// out. Red before: the read's error became the undo's answer.
#[test]
fn x56_a_failed_balance_read_does_not_hide_an_undone_send() {
    let gated = GatedBroadcaster::default();
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, side, path) = x26_core("x56-balance-read", Arc::new(gated.clone()));
    let tx = own_tx(85);
    let txid = tx.txid();

    // The runtime is checked out, so the record and the undo use the db.
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));

    let other = rusqlite::Connection::open(&path).expect("a second connection");
    other
        .execute_batch("ALTER TABLE addresses RENAME TO addresses_x56")
        .expect("the table the balance read needs is moved away");
    gated.open.store(true, Ordering::SeqCst);
    let refused = send.join().expect("the send joins");
    other
        .execute_batch("ALTER TABLE addresses_x56 RENAME TO addresses")
        .expect("the table is back");
    drop(other);
    assert!(
        matches!(refused, Err(CoreError::BroadcastRejected { .. })),
        "the row is gone, so the refusal says so: {refused:?}"
    );
    assert_eq!(x26_row(&path, txid), None, "the record is undone");

    side.release();
    pump.join().expect("the pump round joins");
    assert!(!rl_core::spv::spv_own_tracked(txid));
    guard.stop();
}

/// P6-X83 (X56 review C1): the twin of the test above with the runtime in
/// the slot, so the undo runs on the attached runtime (`SpvRuntime::undo_own`).
/// Its balance read fails after the row and the registry entry are gone; the
/// refusal still comes back as `BroadcastRejected` ("nothing was recorded")
/// and nothing stays tracked. Red before: the read's error failed the undo,
/// so the send came back as "may still go through" (`Other`) and the undo
/// queued as unsettled.
#[test]
fn x83_a_failed_balance_read_on_the_attached_runtime_does_not_hide_an_undone_send() {
    let gated = GatedBroadcaster::default();
    *gated.reject.lock().unwrap() = Some("tx: bad-txns".into());
    let (guard, _side, path) = x26_core("x83-balance-read", Arc::new(gated.clone()));
    let tx = own_tx(86);
    let txid = tx.txid();

    // No pump round: the runtime stays in the slot for the record and the undo.
    let send = x26_send(&gated, &tx);
    x26_wait("the send's broadcast", || {
        gated.entered.load(Ordering::SeqCst)
    });
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));
    assert!(
        rl_core::spv::spv_own_tracked(txid),
        "recorded on the runtime"
    );

    let other = rusqlite::Connection::open(&path).expect("a second connection");
    other
        .execute_batch("ALTER TABLE addresses RENAME TO addresses_x83")
        .expect("the table the balance read needs is moved away");
    gated.open.store(true, Ordering::SeqCst);
    let refused = send.join().expect("the send joins");
    other
        .execute_batch("ALTER TABLE addresses_x83 RENAME TO addresses")
        .expect("the table is back");
    drop(other);
    assert!(
        matches!(refused, Err(CoreError::BroadcastRejected { .. })),
        "the row is gone, so the refusal says so: {refused:?}"
    );
    assert_eq!(x26_row(&path, txid), None, "the record is undone");
    assert!(
        !rl_core::spv::spv_own_tracked(txid),
        "the registry dropped it"
    );
    guard.stop();
}

/// P6-X83 (X56 review): a pump round that panics with the runtime checked
/// out puts it back (`run_checked_out` in spv.rs). Before, the slot stayed
/// empty with `spv_out` set: every later round failed "spv runtime missing"
/// and an own send's record found no runtime to track it on.
#[test]
fn x83_a_panicking_pump_round_puts_the_runtime_back() {
    let gated = GatedBroadcaster::default();
    gated.open.store(true, Ordering::SeqCst);
    gated.first_ok.store(true, Ordering::SeqCst);
    let (guard, side, _path) = x26_core("x83-pump-panic", Arc::new(gated.clone()));

    side.panic_once.store(true, Ordering::SeqCst);
    let unwound = std::panic::catch_unwind(rl_core::spv::spv_pump);
    assert!(unwound.is_err(), "the round panicked");

    rl_core::spv::spv_pump().expect("the next round finds the runtime in the slot");
    let tx = own_tx(87);
    let txid = tx.txid();
    let sent = x26_send(&gated, &tx).join().expect("the send joins");
    assert_eq!(sent.expect("accepted"), txid);
    assert!(
        rl_core::spv::spv_own_tracked(txid),
        "the send is tracked on the put-back runtime"
    );
    guard.stop();
}

// ---------------------------------------------------------------------------
// P6-X79 item 3: a peer's double-spend report marks the send on disk, with
// the runtime in the slot or checked out.

fn x79_reported(path: &std::path::Path, txid: Txid) -> bool {
    Ledger::open(path, Params::REGTEST)
        .expect("the ledger opens")
        .conflict_reported(&txid)
        .expect("conflict_reported")
}

/// P6-X79 item 3: the recorder's mark for a send a peer reported as a
/// double spend lands on the wallet's ledger both with the runtime in the
/// slot (its own ledger) and while a pump round has it checked out (the
/// wallet db). The send stays Pending and tracked either way. Red before
/// P6-X79: no mark existed.
#[test]
fn x79_a_double_spend_report_marks_the_send_in_and_out_of_the_slot() {
    let gated = GatedBroadcaster::default();
    gated.first_ok.store(true, Ordering::SeqCst);
    gated.later_ok.store(true, Ordering::SeqCst);
    gated.open.store(true, Ordering::SeqCst);
    let (guard, side, path) = x26_core("x79-report", Arc::new(gated.clone()));

    // In the slot.
    let tx = own_tx(79);
    let txid = tx.txid();
    assert_eq!(
        x26_send(&gated, &tx)
            .join()
            .expect("the send joins")
            .expect("sent"),
        txid
    );
    assert!(!x79_reported(&path, txid), "a plain send is not marked");
    rl_core::spv::spv_note_conflict_reported(txid);
    assert!(
        x79_reported(&path, txid),
        "marked through the runtime's ledger"
    );
    assert_eq!(x26_row(&path, txid), Some(TxStatus::Pending));
    assert!(
        rl_core::spv::spv_own_tracked(txid),
        "the send stays tracked"
    );

    // Checked out: the mark goes to the wallet db.
    let tx2 = own_tx(80);
    let txid2 = tx2.txid();
    assert_eq!(
        x26_send(&gated, &tx2)
            .join()
            .expect("the send joins")
            .expect("sent"),
        txid2
    );
    side.hang.store(true, Ordering::SeqCst);
    let pump = std::thread::spawn(|| {
        let _ = rl_core::spv::spv_pump();
    });
    x26_wait("the checkout", || side.pump_active());
    rl_core::spv::spv_note_conflict_reported(txid2);
    assert!(
        x79_reported(&path, txid2),
        "marked on the wallet db while out"
    );
    assert_eq!(x26_row(&path, txid2), Some(TxStatus::Pending));

    side.release();
    pump.join().expect("the pump round joins");
    assert!(x79_reported(&path, txid2), "the put-back keeps the mark");
    assert!(rl_core::spv::spv_own_tracked(txid2));
    guard.stop();
}
