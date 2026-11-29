//! P6-X52a (X34 review L-C2): a scan PAUSED while a growth re-check is
//! held below the stored headers. P6-X45b (X52a review C1, C2): a paused
//! start with such a floor, and a store that comes to cover the floor
//! while the user is still paused.
//!
//! Its own test binary, like `growth_pause.rs`: the scan pause token is
//! process-wide (`rl_spv::scan::scanner::set_scan_pause`), so a pause held
//! here would also stop the scans of every other test in the same process.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{SyncPhase, SyncProgress};
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, PumpRound, ScanBatch, ScanPhase, SpvError, SpvEvent,
    SpvRuntime, SpvSide, WalletWatch,
};
use rl_core::{Chain, Params, api::Event};
use rl_primitives::hash::{Hash160, Hash256};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::Ledger;
use tokio::sync::broadcast;

/// The fixture chain: the resume point at the tip, and a growth floor an
/// earlier, cut pass left below it.
const TIP: u64 = 100;
const FLOOR: u64 = 50;
/// The header store's base while the re-check is held (above the floor).
const BASE: u64 = 80;

fn setting(db_path: &Path, key: &str) -> Option<String> {
    rl_store::WalletDb::open(db_path)
        .unwrap()
        .settings_get(key)
        .unwrap()
        .filter(|v| !v.is_empty())
}

/// One watched address; the window never grows.
struct OneWallet(Hash160);

impl WalletWatch for OneWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: vec![self.0],
            outpoints: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
}

/// A side whose header store starts at `base`: `covers` refuses below it.
/// Every `scan_batch` start is logged; a paused scan is cancelled.
struct BaseSide {
    base: Arc<AtomicU64>,
    starts: Arc<Mutex<Vec<u64>>>,
}

impl SpvSide for BaseSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: TIP,
            hash: Hash256::of(&[TIP as u8; 32]),
            pow_verified_through: TIP,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip.saturating_sub(8))
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(tip),
            live: true,
        })
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: TIP,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn scan_batch(&self, _watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        if rl_spv::scan::scanner::scan_paused() {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "cancelled by the scan pause".into(),
            });
        }
        let slow = SLOW_BATCH_MS.load(Ordering::SeqCst);
        if slow > 0 {
            // P6-X69 (T6): one block per batch, each taking `slow` ms; a
            // stop cancels the batch, as the real scanner's control does.
            let until = Instant::now() + Duration::from_millis(slow);
            while Instant::now() < until {
                if rl_spv::scan::scanner::stop_requested() {
                    return Err(SpvError::Phase {
                        phase: "scan",
                        message: "cancelled by the stop".into(),
                    });
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.starts.lock().unwrap().push(start);
            return Ok(ScanBatch {
                scanned: start,
                events: Vec::new(),
                withheld: Vec::new(),
                done: start >= TIP,
            });
        }
        self.starts.lock().unwrap().push(start);
        Ok(ScanBatch {
            scanned: TIP,
            events: Vec::new(),
            withheld: Vec::new(),
            done: true,
        })
    }

    fn covers(&self, height: u64) -> bool {
        height >= self.base.load(Ordering::SeqCst)
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn pump_round(&self) -> PumpRound {
        PumpRound::default()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// P6-X69 (T6): when above 0, [`BaseSide::scan_batch`] scans one block per
/// batch and takes this long for each. One per process, like the tokens.
static SLOW_BATCH_MS: AtomicU64 = AtomicU64::new(0);

/// The pause token is one per process: the tests of this binary run one
/// at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A wallet whose resume point is the tip, with a growth floor an earlier,
/// cut pass left at [`FLOOR`]; a runtime on it over a [`BaseSide`]. Returns
/// the runtime, its event stream, the wallet db's path, the side's base and
/// the starts its `scan_batch` saw.
#[allow(clippy::type_complexity)]
fn floor_fixture(
    tag: &str,
    base_at: u64,
) -> (
    SpvRuntime,
    broadcast::Receiver<Event>,
    PathBuf,
    Arc<AtomicU64>,
    Arc<Mutex<Vec<u64>>>,
) {
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "rl-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("wallet.sqlite");
    let db = rl_store::WalletDb::create(&db_path).unwrap();
    db.settings_set("scanned_height", &TIP.to_string()).unwrap();
    db.settings_set("scan_growth_floor", &FLOOR.to_string())
        .unwrap();
    drop(db);
    let ledger = Ledger::create(dir.join("ledger.sqlite"), Params::REGTEST).unwrap();
    let base = Arc::new(AtomicU64::new(base_at));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let side = BaseSide {
        base: base.clone(),
        starts: starts.clone(),
    };
    let (ev_tx, rx) = broadcast::channel::<Event>(256);
    let rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    (rt, rx, db_path, base, starts)
}

/// Every `Sync` sent since the last call.
fn syncs(rx: &mut broadcast::Receiver<Event>) -> Vec<SyncProgress> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Sync(p) = ev {
            out.push(p);
        }
    }
    out
}

/// The wallet is held for a re-check floor below the stored headers, and
/// the user pauses the scan. The round must keep saying "incomplete":
/// nothing below the base was re-checked, paused or not. Before, a paused
/// re-check answered `Held` without looking at the coverage, the round's
/// gate saw no uncovered start and dropped `uncovered_below`, and the pill
/// read synced until Resume.
///
/// P6-X45b (X52a review C2; Michael 11-26 17:46, "don't report synced
/// until it is synced"): the state ends only once the re-check has RUN,
/// which takes coverage and Resume. Coverage alone, while the user is
/// still paused, does not end it (the header said so before, the code
/// ended it on coverage): the "paused, then covered" leg pins that.
#[test]
fn x52a_pause_during_a_recheck_hold_keeps_the_incomplete_state() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let pause = Arc::new(AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let (mut rt, mut rx, db_path, base, starts) = floor_fixture("x52a-recheck-pause", 0);
    let wallet = OneWallet(Hash160::from_stored([0xA1; 20]));

    // A paused start on covered ground: the re-check waits, the floor stays.
    rt.startup(&wallet)
        .expect("a paused startup is not an error");
    assert_eq!(setting(&db_path, "scan_growth_floor"), Some("50".into()));
    assert!(starts.lock().unwrap().is_empty(), "nothing was re-checked");

    let incomplete = |round: &[SyncProgress], what: &str| {
        assert!(!round.is_empty(), "{what}: the held round sends a Sync");
        assert!(
            round
                .iter()
                .all(|p| p.phase == SyncPhase::Scanning && p.uncovered_below.is_some()),
            "{what}: every Sync says incomplete, none says synced: {round:?}"
        );
        assert!(starts.lock().unwrap().is_empty(), "{what}: no re-check ran");
        assert_eq!(
            setting(&db_path, "scan_growth_floor"),
            Some("50".into()),
            "{what}: the floor stays"
        );
    };

    // Resume, but the store now starts above the floor: held, incomplete.
    pause.store(false, Ordering::SeqCst);
    base.store(BASE, Ordering::SeqCst);
    syncs(&mut rx);
    rt.pump(&wallet).expect("the held round completes");
    incomplete(&syncs(&mut rx), "held");

    // The user pauses: the floor is still below the base.
    pause.store(true, Ordering::SeqCst);
    rt.pump(&wallet).expect("the paused held round completes");
    incomplete(&syncs(&mut rx), "paused");

    // Resume alone does not end it.
    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed held round completes");
    incomplete(&syncs(&mut rx), "resumed, uncovered");

    // P6-X45b: paused, then covered. The store comes to cover the floor
    // while the user is paused again. Nothing was re-checked, so no round
    // says synced: the "incomplete" state of the rounds above stands.
    pause.store(true, Ordering::SeqCst);
    base.store(0, Ordering::SeqCst);
    for round in 1..=2 {
        rt.pump(&wallet)
            .expect("the paused, covered round completes");
        let sent = syncs(&mut rx);
        assert!(
            sent.iter()
                .all(|p| p.phase == SyncPhase::Scanning && p.uncovered_below.is_some()),
            "paused, covered, round {round}: nothing says synced before the re-check ran: {sent:?}"
        );
        assert!(
            starts.lock().unwrap().is_empty(),
            "paused, covered: no re-check ran"
        );
        assert_eq!(
            setting(&db_path, "scan_growth_floor"),
            Some("50".into()),
            "paused, covered: the floor stays"
        );
    }

    // Resume on covered ground: the re-check runs from the floor.
    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the covered round completes");
    assert_eq!(*starts.lock().unwrap(), vec![FLOOR + 1]);
    assert_eq!(setting(&db_path, "scan_growth_floor"), None);
    let round = syncs(&mut rx);
    let last = round.last().expect("the round says the hold is over");
    assert_eq!(
        (last.phase, last.uncovered_below),
        (SyncPhase::SteadyState, None)
    );

    rl_spv::scan::scanner::set_scan_pause(None);
}

/// P6-X45b (X52a review C1): **a paused start with a re-check floor below
/// the stored headers finishes its startup.** Since P6-X52a the re-check
/// looks at the coverage before the pause, and the startup failed on
/// `Uncovered`; a failed startup cannot extend the store (its retry resumes
/// at the scan phase, and the pump waits for the steady state), so the
/// wallet sat "incomplete" with no tip and no mempool until a restart.
/// Paused, the start completes; the pump's first round holds the re-check
/// and says "incomplete", and its header passes can extend the store. The
/// re-check runs once the floor is covered and the user has resumed.
#[test]
fn x45b_paused_startup_with_an_uncovered_floor_finishes_then_the_pump_holds_it() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let pause = Arc::new(AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let (mut rt, mut rx, db_path, base, starts) = floor_fixture("x45b-paused-start", BASE);
    let wallet = OneWallet(Hash160::from_stored([0xA1; 20]));

    rt.startup(&wallet)
        .expect("a paused startup with a floor below the base is not an error");
    assert_eq!(setting(&db_path, "scan_growth_floor"), Some("50".into()));
    assert!(starts.lock().unwrap().is_empty(), "nothing was re-checked");

    // The pump's first round (still paused) holds it and says so.
    syncs(&mut rx);
    rt.pump(&wallet).expect("the held round completes");
    let round = syncs(&mut rx);
    assert!(!round.is_empty(), "the held round sends a Sync");
    assert!(
        round
            .iter()
            .all(|p| p.phase == SyncPhase::Scanning && p.uncovered_below.is_some()),
        "the first round says incomplete: {round:?}"
    );
    assert!(starts.lock().unwrap().is_empty(), "no re-check ran");
    assert_eq!(setting(&db_path, "scan_growth_floor"), Some("50".into()));

    // Covered and resumed: the re-check runs and the state ends.
    base.store(0, Ordering::SeqCst);
    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the covered round completes");
    assert_eq!(*starts.lock().unwrap(), vec![FLOOR + 1]);
    assert_eq!(setting(&db_path, "scan_growth_floor"), None);
    let round = syncs(&mut rx);
    let last = round.last().expect("the round says the hold is over");
    assert_eq!(
        (last.phase, last.uncovered_below),
        (SyncPhase::SteadyState, None)
    );

    rl_spv::scan::scanner::set_scan_pause(None);
}

/// P6-X69 (X69-DESIGN §3.5, T6): the app closes while a steady round is
/// scanning. The round's re-check (50 one-block batches of 150 ms: 7.5 s
/// if nothing stops it) sees the stop at its next batch boundary and the
/// round returns well inside the 5 s shutdown bound, as a round that
/// completed, not as a scan failure. The floor and the cursor stay, and
/// the next round goes on after the cursor. Before, a round's scan never
/// looked at the stop flag: the pump thread was detached with "shutdown
/// exceeded 5 s", and a re-check a stop cut was reported as "scan failed".
#[test]
fn x69_t6_stop_during_a_round_scan_ends_the_round_within_the_bound() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let pause = Arc::new(AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let (mut rt, _rx, db_path, _base, starts) = floor_fixture("x69-round-stop", 0);
    let wallet = OneWallet(Hash160::from_stored([0xA1; 20]));
    // A paused start: the wallet is attached, the re-check is left to the
    // rounds.
    rt.startup(&wallet)
        .expect("a paused startup is not an error");
    assert!(starts.lock().unwrap().is_empty(), "nothing was re-checked");
    pause.store(false, Ordering::SeqCst);

    SLOW_BATCH_MS.store(150, Ordering::SeqCst);
    let stop = Arc::new(AtomicBool::new(false));
    rl_spv::scan::scanner::set_stop_flag(Some(Arc::clone(&stop)));
    let stopper = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            stop.store(true, Ordering::SeqCst);
        })
    };
    let began = Instant::now();
    let round = rt.pump(&wallet);
    let took = began.elapsed();
    stopper.join().unwrap();
    rl_spv::scan::scanner::set_stop_flag(None);
    SLOW_BATCH_MS.store(0, Ordering::SeqCst);

    assert!(round.is_ok(), "a stop is not a scan failure: {round:?}");
    assert!(
        took < Duration::from_secs(5),
        "the round ends inside the shutdown bound, took {took:?}"
    );
    let done = starts.lock().unwrap().clone();
    assert!(
        !done.is_empty() && done.len() < 10,
        "the re-check ran a few batches, then stopped: {done:?}"
    );
    assert_eq!(done[0], FLOOR + 1);
    assert_eq!(
        setting(&db_path, "scan_growth_floor"),
        Some("50".into()),
        "the range is still owed"
    );
    assert_eq!(
        setting(&db_path, "scanned_height"),
        Some(TIP.to_string()),
        "the marker stays"
    );
    // The cursor is one batch behind the last finished one.
    let cursor: Option<u64> = setting(&db_path, "scan_recheck_through").map(|s| s.parse().unwrap());
    let want = (done.len() >= 2).then(|| done[done.len() - 2]);
    assert_eq!(cursor, want, "batches finished: {done:?}");

    // The next round (the app again, or the same run with the stop
    // cleared) goes on after the cursor and finishes.
    rt.pump(&wallet).expect("the next round completes");
    let all = starts.lock().unwrap().clone();
    assert_eq!(
        all[done.len()],
        cursor.unwrap_or(FLOOR) + 1,
        "the re-check resumes after its cursor: {all:?}"
    );
    assert_eq!(setting(&db_path, "scan_growth_floor"), None);
    assert_eq!(setting(&db_path, "scan_recheck_through"), None);

    rl_spv::scan::scanner::set_scan_pause(None);
}

/// Review r1 C5: a paused scan is not a settled one. The startup is paused
/// with a re-check still owed; it ends steady as before (the pause has its
/// own fact), but the scan-state slot must not say `Settled`, and it does
/// only once the user has resumed and the re-check has run. Before the
/// fix the "what is owed" question answered "nothing" for any paused scan,
/// so the slot (and the "scan: settled" log line) said settled here.
#[test]
fn x69_r1_a_paused_scan_does_not_read_settled() {
    use rl_core::spv::{ScanState, spv_scan_state};
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let pause = Arc::new(AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let (mut rt, _rx, db_path, base, starts) = floor_fixture("x69-r1-c5", BASE);
    let wallet = OneWallet(Hash160::from_stored([0xA5; 20]));
    // P6-X77-f1: a restored wallet's flag keeps its sends refused while its
    // first scan is paused, and goes with the settled scan.
    let flag = |db_path: &Path| setting(db_path, "first_scan_pending");
    rl_store::WalletDb::open(&db_path)
        .unwrap()
        .settings_set("first_scan_pending", "1")
        .unwrap();

    rt.startup(&wallet).expect("the paused startup completes");
    assert_eq!(setting(&db_path, "scan_growth_floor"), Some("50".into()));
    assert!(starts.lock().unwrap().is_empty(), "nothing was re-checked");
    rt.pump(&wallet).expect("a paused round completes");
    assert_eq!(flag(&db_path).as_deref(), Some("1"), "paused");
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::CatchUp),
        "paused with a re-check owed is not settled"
    );

    base.store(0, Ordering::SeqCst);
    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    assert_eq!(setting(&db_path, "scan_growth_floor"), None);
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::Settled),
        "resumed, re-checked, marker at the tip"
    );
    assert_eq!(flag(&db_path).as_deref(), Some("0"), "settled");

    rl_spv::scan::scanner::set_scan_pause(None);
}
