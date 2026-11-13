//! P5-A0-1 acceptance for [`rl_core::driver::LiveDriver`]: the live side
//! `rl-cli` drove by hand now runs beside a started `Core` —
//! start → steady state through scripted phases (a failing phase
//! retries after 5 s), the 5 s pump over 20 s, and a stop that joins a
//! mid-phase startup thread within its 5 s bound.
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

use rl_core::driver::{
    LiveDriver, PEER_LIMIT, RestartError, broadcaster_endpoints, load_address_book,
};
use rl_core::spv::{ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide};
use rl_core::{
    Chain, Endpoint, PeerRecord,
    api::{CoreConfig, CoreError, CreateWallet, SecretString, SyncPhase},
    broadcast::Broadcaster,
    embedded_seeds, set_broadcaster, set_spv_side,
};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{RawTx, Txid};
use rl_spv::bloom::policy::WatchSet;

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
    slow_scan: bool,
    scan_calls: Arc<AtomicU32>,
    hang: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    headers_calls: Arc<Mutex<Vec<Instant>>>,
    pump_calls: Arc<Mutex<Vec<Instant>>>,
}

impl FakeSide {
    fn new(fail_headers: u32, headers_sleep: Duration) -> Self {
        Self {
            fail_headers: Arc::new(Mutex::new(fail_headers)),
            headers_sleep,
            pump_sleep: Duration::ZERO,
            slow_scan: false,
            scan_calls: Arc::new(AtomicU32::new(0)),
            hang: Arc::new(AtomicBool::new(false)),
            release: Arc::new(AtomicBool::new(false)),
            headers_calls: Arc::new(Mutex::new(Vec::new())),
            pump_calls: Arc::new(Mutex::new(Vec::new())),
        }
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
            // The long restore: 250 ms slices, checking the stop flag
            // the driver published on this thread (the scanner reads it
            // at each batch boundary; from the fake's seat the same
            // thread-local is the contract).
            loop {
                if rl_spv::scan::scanner::stop_requested() {
                    return Err(SpvError::Phase {
                        phase: "scan",
                        message: "cancelled by the stop flag".into(),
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
        self.hang_while();
        if self.pump_sleep > Duration::ZERO {
            std::thread::sleep(self.pump_sleep);
        }
        self.pump_calls.lock().unwrap().push(Instant::now());
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// The broadcaster seam's stand-in (P3-B3-2 shape): it counts calls;
/// the lifecycle never broadcasts, so the count stays 0 and nothing
/// dials a peer.
#[derive(Clone, Default)]
struct FakeBroadcaster {
    broadcasts: Arc<AtomicU32>,
}

impl Broadcaster for FakeBroadcaster {
    fn broadcast<'a>(
        &'a self,
        _tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.broadcasts.fetch_add(1, Ordering::SeqCst);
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
    let side = FakeSide::new(2, Duration::from_millis(300));
    set_spv_side(Arc::new(side.clone())).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster.clone())).expect("the fake broadcaster wires");

    // ---- 1) scripted phases → steady state; a failed phase retries
    // after 5 s (two scripted failures, then success).
    driver.spawn_startup();
    let t0 = Instant::now();
    let mut saw_headers = false;
    loop {
        let snap = core.snapshot();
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
    let snap = core.snapshot();
    assert_eq!(
        snap.tip_height, 42,
        "the scripted tip is published: {snap:?}"
    );
    assert!(
        !snap.tip_chainlocked,
        "tip 42 is above the chainlock at 40: {snap:?}"
    );
    // Two scripted failures + the successful attempt, ~5 s apart.
    let calls = side.headers_calls.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        3,
        "two scripted failures + the successful attempt: {calls:?}"
    );
    for i in 1..calls.len() {
        let gap = (calls[i] - calls[i - 1]).as_secs_f64();
        assert!(
            (gap - 5.0).abs() <= 1.0,
            "retry attempt {i}: {gap}s from the previous (want ~5s)"
        );
    }

    // ---- 2) the pump: a round every 5 s over 20 s.
    driver.spawn_pump(Duration::from_secs(5));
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
    let (core2, driver2) = driver
        .restart(core, cfg(&dir), None)
        .expect("restart re-opens the core");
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
    driver2.spawn_startup();
    let t0 = Instant::now();
    loop {
        if core2.snapshot().sync.phase == SyncPhase::Headers {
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
    driver2.stop(core2);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "stop took {:?} (the join bound is 5 s)",
        t0.elapsed()
    );

    // ---- 5) the slot is clear after stop: a fresh start succeeds,
    // and stopping a driver whose threads were never spawned is inert.
    let (core3, driver3) =
        LiveDriver::start(cfg(&dir), connect_list()).expect("the slot is clear after stop");
    driver3.stop(core3);
    // (The last production LiveSide stays behind in the seam slots until
    // this process exits — nothing calls it, and a stopped core cannot
    // accept a side swap, so there is nothing further to release.)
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
            core.create_wallet(CreateWallet {
                name: "scanw".into(),
                password: SecretString::new("pw".to_string()),
                passphrase: None,
            })
            .await
            .expect("a wallet is created");
            core.receive_address(None).await; // one watched address
        });
    }

    driver.spawn_startup();
    // Wait until the startup thread is actually inside the slow scan.
    let t0 = Instant::now();
    while side.scan_calls.load(Ordering::SeqCst) < 1 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "no scan attempt within 10 s (phase {:?})",
            core.snapshot().sync.phase
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let it enter a slice so the stop lands mid-scan, not between calls.
    std::thread::sleep(Duration::from_millis(300));

    let t0 = Instant::now();
    driver.stop(core);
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
    let side = FakeSide::new(0, Duration::ZERO); // everything succeeds at first
    set_spv_side(Arc::new(side.clone())).expect("the side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");

    // Phase 1: steady state, so the pump thread actually runs rounds.
    driver.spawn_startup();
    let t0 = Instant::now();
    while core.snapshot().sync.phase != SyncPhase::SteadyState {
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "no steady state within 15 s (phase {:?})",
            core.snapshot().sync.phase
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    driver.spawn_pump(Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(2_000)); // at least one round

    // Phase 2: both side calls hang (ignoring the stop flag — the
    // "stuck in a syscall" pair). The pump enters its hang at its next
    // round (≤1 s); the re-spawned startup thread enters `headers` at
    // once (the first one already exited on steady state).
    side.hang.store(true, Ordering::SeqCst);
    driver.spawn_startup();
    std::thread::sleep(Duration::from_millis(1_500)); // both are inside their hangs

    let t0 = Instant::now();
    driver.stop(core);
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
    let side = FakeSide::new(0, Duration::from_millis(100));
    set_spv_side(Arc::new(side)).expect("the fake side wires");
    let broadcaster = FakeBroadcaster::default();
    set_broadcaster(Arc::new(broadcaster)).expect("the fake broadcaster wires");
    let snap0 = core.snapshot();

    // The unparseable proxy: `socks5://not-a-proxy` has no `host:port`.
    let mut bad = cfg(&dir);
    bad.socks5 = Some("socks5://not-a-proxy".into());
    match driver.restart(core, bad, None) {
        Err(RestartError::Kept { pair, error }) => {
            assert!(
                error.to_string().contains("not host:port"),
                "the Kept error carries the parse refusal: {error}"
            );
            let (core, driver) = pair; // the old pair — still running
            // The old Core still answers (same runtime, same slot).
            let snap1 = core.snapshot();
            assert_eq!(
                snap1.sync.phase, snap0.sync.phase,
                "the old Core is untouched: {snap0:?} vs {snap1:?}"
            );
            // And the session survives: the kept pair restarts with a
            // good config (a dead session would fail at the take).
            let (core2, driver2) = driver
                .restart(core, cfg(&dir), None)
                .expect("the kept pair restarts with a good config");
            driver2.stop(core2);
        }
        Err(other) => panic!("an unparseable proxy must Kept the pair, got: {other:?}"),
        Ok(_) => panic!("an unparseable proxy must fail the restart"),
    }
}
