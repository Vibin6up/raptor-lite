//! P6-X52a (X34 review L-C2): a scan PAUSED while a growth re-check is
//! held below the stored headers. P6-X45b (X52a review C1, C2): a paused
//! start with such a floor, and a store that comes to cover the floor
//! while the user is still paused.
//!
//! Its own test binary, like `growth_pause.rs`: the scan pause token is
//! process-wide (`rl_spv::scan::scanner::set_scan_pause`), so a pause held
//! here would also stop the scans of every other test in the same process.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{SyncPhase, SyncProgress};
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, HiddenFetchError, MempoolPhase, PumpRound,
    PumpScanBatch, ScanBatch, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide, WalletWatch,
};
use rl_core::{Address, Chain, Params, api::Event};
use rl_primitives::block::{Block, BlockHeader};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root_mutated;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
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
            keyed: Default::default(),
            pubkeys: Vec::new(),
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
/// P6-X45b (X52a review C2; the owner, 11-26 17:46, "don't report synced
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
        Some(ScanState::Recheck),
        "paused with a re-check owed is not settled (P6-X69f: and says what is owed)"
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

// ---- P6-X69e (X69 review C3's paused start; X69-d1's C2 test) ----

/// The wallet's address, and one a payment to it derives.
const PAYEE: Hash160 = Hash160::from_stored([0xA7; 20]);
const FAR: Hash160 = Hash160::from_stored([0xB7; 20]);

/// A payment to `payee`; `prev` is what it spends.
fn pay(payee: &Hash160, prev: OutPoint) -> RawTx {
    let mut script = vec![0x76, 0xa9, 0x14];
    script.extend_from_slice(payee.as_bytes());
    script.extend_from_slice(&[0x88, 0xac]);
    RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: prev,
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            script,
            value: 100_000_000,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn outpoint(txid: Hash256) -> OutPoint {
    OutPoint { txid, vout: 0 }
}

/// The wallet as the product reads it: its addresses and the ledger's
/// unspent coins. Records the floor each scan-path mark came with.
struct BookWallet {
    ledger_path: PathBuf,
    widens: bool,
    hashes: Mutex<Vec<Hash160>>,
    floors: Mutex<Vec<u64>>,
}

impl BookWallet {
    fn new(db_path: &Path, widens: bool) -> Self {
        let ledger_path = db_path.with_file_name("ledger.sqlite");
        let ledger = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        ledger
            .db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![Address::p2pkh(PAYEE).display(&Params::REGTEST)],
            )
            .unwrap();
        Self {
            ledger_path,
            widens,
            hashes: Mutex::new(vec![PAYEE]),
            floors: Mutex::new(Vec::new()),
        }
    }
}

impl WalletWatch for BookWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let ledger = Ledger::open(&self.ledger_path, Params::REGTEST).unwrap();
        let outpoints = ledger
            .db()
            .conn()
            .prepare("SELECT txid FROM utxos WHERE spent_by_txid IS NULL")
            .unwrap()
            .query_map([], |r| r.get::<_, Vec<u8>>(0))
            .unwrap()
            .map(|t| outpoint(Hash256::from_stored(t.unwrap().try_into().unwrap())))
            .collect();
        Ok(WatchSet {
            hash160s: self.hashes.lock().unwrap().clone(),
            outpoints,
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    fn mark_paid(&self, _hash: &Hash160) -> Result<(), SpvError> {
        let mut hashes = self.hashes.lock().unwrap();
        if self.widens && !hashes.contains(&FAR) {
            hashes.push(FAR);
        }
        Ok(())
    }

    fn mark_paid_floored(&self, hash: &Hash160, floor: u64) -> Result<bool, SpvError> {
        self.floors.lock().unwrap().push(floor);
        self.mark_paid(hash).map(|()| false)
    }
}

/// [`BaseSide`]'s phases; 20-block batches that deliver `txs` as a peer's
/// filter would (an address or a spent coin of the watch it was handed),
/// and report `withheld`. `pause_in`: the user pauses during this batch
/// (1 = the first). `session1` (P6-X107): the heights through this one were
/// asked for with this watch by a session that a switch ended; only a second
/// ask (the re-check) runs there with the set the runtime hands over.
/// `extend_watch` refuses a closing app.
struct TxSide {
    base: BaseSide,
    txs: Vec<(u64, RawTx)>,
    withheld: Vec<(Hash256, u64)>,
    pause_in: Option<(usize, Arc<AtomicBool>)>,
    session1: Option<(u64, WatchSet)>,
    watch: Arc<Mutex<WatchSet>>,
}

impl SpvSide for TxSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.base.headers()
    }
    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        self.base.sml(tip)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        self.base.chainlock(tip)
    }
    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.base.scan(watch, start)
    }
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        let again = self.base.starts.lock().unwrap().contains(&start);
        self.base.scan_batch(watch, start)?;
        *self.watch.lock().unwrap() = watch.clone();
        if let Some((nth, pause)) = &self.pause_in
            && self.base.starts.lock().unwrap().len() == *nth
        {
            pause.store(true, Ordering::SeqCst);
        }
        let end = (start + 19).min(TIP);
        let watch = match &self.session1 {
            Some((through, first)) if !again && end <= *through => first,
            _ => watch,
        };
        let hit = |tx: &RawTx| {
            let pays = |h: &Hash160| tx.outputs[0].script[3..23] == h.as_bytes()[..];
            watch.hash160s.iter().any(pays) || watch.outpoints.contains(&tx.inputs[0].prev_out)
        };
        Ok(ScanBatch {
            scanned: end,
            events: (self.txs.iter())
                .filter(|(h, tx)| (start..=end).contains(h) && hit(tx))
                .map(|(h, tx)| {
                    let __x162 = tx.clone();
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height: *h,
                        block_hash: Hash256::of(&h.to_le_bytes()),
                    }
                })
                .collect(),
            withheld: (self.withheld.iter())
                .filter(|(_, h)| (start..=end).contains(h))
                .copied()
                .collect(),
            done: end >= TIP,
        })
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        self.base.mempool()
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn pump_round(&self) -> PumpRound {
        PumpRound::default()
    }
    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        if rl_spv::scan::scanner::stop_requested() {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "cancelled by the stop".into(),
            });
        }
        *self.watch.lock().unwrap() = watch.clone();
        Ok(())
    }
}

/// [`floor_fixture`]'s wallet files with a runtime over a [`TxSide`]: the
/// runtime, the wallet db's path and the set the side last ran with.
fn tx_fixture(
    tag: &str,
    side: impl FnOnce(BaseSide, Arc<Mutex<WatchSet>>) -> TxSide,
) -> (SpvRuntime, PathBuf, Arc<Mutex<WatchSet>>) {
    let (_rt, _rx, db_path, base, starts) = floor_fixture(tag, 0);
    let watch = Arc::new(Mutex::new(WatchSet::default()));
    let side = side(BaseSide { base, starts }, watch.clone());
    let (ev_tx, _) = broadcast::channel::<Event>(256);
    let ledger = Ledger::open(db_path.with_file_name("ledger.sqlite"), Params::REGTEST).unwrap();
    let rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    (rt, db_path, watch)
}

fn set(db_path: &Path, key: &str, value: &str) {
    rl_store::WalletDb::open(db_path)
        .unwrap()
        .settings_set(key, value)
        .unwrap();
}

fn booked(db_path: &Path, tx: &RawTx) -> bool {
    let path = db_path.with_file_name("ledger.sqlite");
    let ledger = Ledger::open(path, Params::REGTEST).unwrap();
    ledger.status_of(&tx.txid()).unwrap().is_some()
}

/// C3, the paused start: the user pauses right after the first batch booked
/// a coin. The floor is stored, and the runtime and its side (the mempool
/// phase runs while paused) hold the coin. Resumed, the re-check finds its
/// spend in the same blocks.
#[test]
fn x69e_c3_a_start_paused_after_a_coin_keeps_its_floor_and_its_watch() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let pause = Arc::new(AtomicBool::new(false));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let coin = pay(&PAYEE, outpoint(Hash256::of(&[0xC3; 32])));
    let spend = pay(&FAR, outpoint(coin.txid()));
    let (mut rt, db_path, side_watch) = tx_fixture("x69e-c3-pause", |base, watch| TxSide {
        base,
        txs: vec![(5, coin.clone()), (8, spend.clone())],
        withheld: Vec::new(),
        pause_in: Some((1, pause.clone())),
        session1: None,
        watch,
    });
    set(&db_path, "scanned_height", "");
    set(&db_path, "scan_growth_floor", "");
    let wallet = BookWallet::new(&db_path, false);

    rt.startup(&wallet).expect("the paused startup completes");
    assert!(booked(&db_path, &coin));
    assert_eq!(setting(&db_path, "scanned_height").as_deref(), Some("20"));
    assert_eq!(setting(&db_path, "scan_growth_floor").as_deref(), Some("0"));
    let held = vec![outpoint(coin.txid())];
    assert_eq!(rt.watch().outpoints, held, "the runtime's set");
    assert_eq!(side_watch.lock().unwrap().outpoints, held, "the side's set");

    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    assert!(booked(&db_path, &spend), "the spend is found");
    assert_eq!(setting(&db_path, "scan_growth_floor"), None);

    rl_spv::scan::scanner::set_scan_pause(None);
}

/// P6-X107: the user pauses right after a mid-scan switch, which the runtime
/// does not see: in the last batch of the session it ended, or in the first
/// one of the next. The ended session's requests, through block 20, all went
/// out with the watch it started with, so the coin's spend at 18 was not
/// delivered, and the next session (21 and up) never asks for it. The floor
/// stays through the pause; resumed, the re-check finds the spend.
#[test]
fn x107_a_pause_right_after_a_switch_keeps_what_the_session_passed() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (nth, marker) in [(1, "20"), (2, "40")] {
        let pause = Arc::new(AtomicBool::new(false));
        rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
        let coin = pay(&PAYEE, outpoint(Hash256::of(&[0xC3; 32])));
        let spend = pay(&FAR, outpoint(coin.txid()));
        let first = WatchSet {
            hash160s: vec![PAYEE],
            keyed: Default::default(),
            ..WatchSet::default()
        };
        let (mut rt, db_path, _) = tx_fixture("x107-switch-pause", |base, watch| TxSide {
            base,
            txs: vec![(5, coin.clone()), (18, spend.clone())],
            withheld: Vec::new(),
            pause_in: Some((nth, pause.clone())),
            session1: Some((20, first)),
            watch,
        });
        set(&db_path, "scanned_height", "");
        set(&db_path, "scan_growth_floor", "");
        let wallet = BookWallet::new(&db_path, false);

        rt.startup(&wallet).expect("the paused startup completes");
        assert!(booked(&db_path, &coin) && !booked(&db_path, &spend));
        assert_eq!(setting(&db_path, "scanned_height").as_deref(), Some(marker));
        rt.pump(&wallet).expect("a paused round");
        assert_eq!(setting(&db_path, "scan_growth_floor").as_deref(), Some("0"));

        pause.store(false, Ordering::SeqCst);
        rt.pump(&wallet).expect("the resumed round completes");
        assert!(booked(&db_path, &spend), "the spend is found");
        assert_eq!(setting(&db_path, "scan_growth_floor"), None);
    }
    rl_spv::scan::scanner::set_scan_pause(None);
}

/// P6-X69f: a [`TxSide`] with the live side's step 2: each round scans from
/// the stored marker with the watch the side holds, and skips the wallet while
/// it holds none (the live guard).
struct GuardSide {
    inner: TxSide,
    db_path: PathBuf,
}

impl SpvSide for GuardSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.inner.headers()
    }
    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        self.inner.sml(tip)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        self.inner.sporks()
    }
    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        self.inner.chainlock(tip)
    }
    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.inner.scan(watch, start)
    }
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        self.inner.scan_batch(watch, start)
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        self.inner.mempool()
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn pump_round(&self) -> PumpRound {
        let mut round = PumpRound::default();
        let watch = self.inner.watch.lock().unwrap().clone();
        let mut marker = setting(&self.db_path, "scanned_height").and_then(|s| s.parse().ok());
        while let Some(from) = marker.filter(|m| !watch.is_empty() && *m < TIP) {
            let b = self.inner.scan_batch(&watch, from + 1).unwrap();
            marker = Some(b.scanned);
            round.scan.push(PumpScanBatch {
                events: b.events,
                resume: b.scanned,
                scanned: b.scanned,
                withheld: Vec::new(),
            });
        }
        round
    }
    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        self.inner.extend_watch(watch)
    }
}

/// P6-X69f (X93 review F2, X69c review C2): the user's pause stands before
/// the startup, so its scan phase runs no batch. The side still gets the
/// watch, so the first round after Resume scans the wallet. Meanwhile the
/// scan-state slot says the first scan is not done.
#[test]
fn x69f_a_pause_before_the_first_batch_resumes_with_the_watch() {
    use rl_core::spv::{ScanState, spv_scan_state};
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let pause = Arc::new(AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let coin = pay(&PAYEE, outpoint(Hash256::of(&[0xF2; 32])));
    let (_rt, _rx, db_path, base, starts) = floor_fixture("x69f-f2", 0);
    set(&db_path, "scanned_height", "");
    set(&db_path, "scan_growth_floor", "");
    set(&db_path, "first_scan_pending", "1");
    let side = GuardSide {
        inner: TxSide {
            base: BaseSide {
                base,
                starts: starts.clone(),
            },
            txs: vec![(5, coin.clone())],
            withheld: Vec::new(),
            pause_in: None,
            session1: None,
            watch: Arc::default(),
        },
        db_path: db_path.clone(),
    };
    let (ev_tx, _) = broadcast::channel::<Event>(256);
    let ledger = Ledger::open(db_path.with_file_name("ledger.sqlite"), Params::REGTEST).unwrap();
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    let wallet = BookWallet::new(&db_path, false);

    rt.startup(&wallet).expect("the paused startup completes");
    assert!(starts.lock().unwrap().is_empty(), "no batch ran");
    assert_eq!(setting(&db_path, "scanned_height").as_deref(), Some("0"));
    assert_eq!(
        spv_scan_state(),
        Some(ScanState::Initial),
        "paused, the first scan is not done"
    );

    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    assert!(booked(&db_path, &coin), "the wallet's range is scanned");
    assert_eq!(
        setting(&db_path, "scanned_height"),
        Some(TIP.to_string()),
        "the marker reaches the tip"
    );

    rl_spv::scan::scanner::set_scan_pause(None);
}

/// Serves one block; the app is closed while it is fetched.
struct StopFetcher {
    hash: Hash256,
    block: Block,
    stop: Arc<AtomicBool>,
}

impl HiddenBlockFetcher for StopFetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        assert_eq!(hash, self.hash);
        self.stop.store(true, Ordering::SeqCst);
        let block = self.block.clone();
        Box::pin(async move { Ok(block) })
    }
}

/// C2: the re-check (floor 50, resumed at its cursor 60) settles a withheld
/// payment at its pass end and the app is closed during the fetch. `Held`,
/// not an error; the floor is stored and the cursor is empty, whether the
/// payment widens the window or only adds its coin (a spend of which may lie
/// in 51..=60). Its mark carries the floor.
#[test]
fn x69e_c2_a_stop_during_the_pass_end_fetch_leaves_no_cursor() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    const AT: u64 = 65;
    for widens in [true, false] {
        let paid = pay(&PAYEE, outpoint(Hash256::of(&[0xC2; 32])));
        let coinbase = RawTx {
            inputs: Vec::new(),
            ..pay(&FAR, outpoint(Hash256::ZERO))
        };
        let txs = vec![coinbase, paid.clone()];
        let ids: Vec<Hash256> = txs.iter().map(|t| t.txid()).collect();
        let mut header = BlockHeader {
            version: 0,
            prev_block: Hash256::ZERO,
            merkle_root: merkle_root_mutated(&ids).0,
            time: 1_614_369_600,
            bits: 0,
            nonce: 0,
        };
        let (rt, db_path, _) = tx_fixture("x69e-c2", |base, watch| TxSide {
            base,
            txs: Vec::new(),
            withheld: vec![(paid.txid(), AT)],
            pause_in: None,
            session1: None,
            watch,
        });
        let chain_dir = db_path.with_file_name("chain");
        std::fs::create_dir_all(&chain_dir).unwrap();
        let mut store = Store::open_cold(&chain_dir, 1).unwrap();
        for h in 1..=AT {
            store.append(&header).unwrap();
            if h < AT {
                header.prev_block = header.hash();
            }
        }
        store.dat.flush().unwrap();
        drop(store);
        set(&db_path, "scan_recheck_through", "60");
        let wallet = BookWallet::new(&db_path, widens);
        let stop = Arc::new(AtomicBool::new(false));
        rl_spv::scan::scanner::set_stop_flag(Some(Arc::clone(&stop)));
        let fetcher: Arc<dyn HiddenBlockFetcher> = Arc::new(StopFetcher {
            hash: header.hash(),
            block: Block {
                header,
                transactions: txs,
            },
            stop: stop.clone(),
        });
        let mut rt = rt
            .with_chain_dir(chain_dir)
            .with_hidden_fetcher(Some(fetcher))
            .with_watch(wallet.watch().unwrap());

        rt.pump(&wallet).expect("a stop is not a scan failure");
        rl_spv::scan::scanner::set_stop_flag(None);
        assert!(stop.load(Ordering::SeqCst), "the block was fetched");
        assert!(booked(&db_path, &paid), "widens {widens}");
        assert_eq!(*wallet.floors.lock().unwrap(), vec![FLOOR], "the mark's");
        assert_eq!(
            setting(&db_path, "scan_growth_floor").as_deref(),
            Some("50")
        );
        assert_eq!(
            setting(&db_path, "scan_recheck_through"),
            None,
            "widens {widens}: the next start re-checks from the floor"
        );
    }
}

// ---- P6-X120: a long withheld list ends between two slices ----

/// 300 blocks in one batch, with a withheld txid in each.
struct HeldSide {
    base: BaseSide,
    withheld: Vec<(Hash256, u64)>,
}

impl SpvSide for HeldSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 300,
            ..self.base.headers()?
        })
    }
    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        self.base.sml(tip)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        self.base.chainlock(tip)
    }
    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.base.scan(watch, start)
    }
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        let held = |(_, h): &&(Hash256, u64)| *h >= start;
        Ok(ScanBatch {
            scanned: 300,
            withheld: self.withheld.iter().filter(held).copied().collect(),
            ..self.base.scan_batch(watch, start)?
        })
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        self.base.mempool()
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// Serves every block; `flag` (a pause, or the app closes) goes up at the
/// first one.
struct FlagFetcher {
    blocks: Vec<Block>,
    asked: Mutex<Vec<Hash256>>,
    flag: Arc<AtomicBool>,
}

impl HiddenBlockFetcher for FlagFetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        self.flag.store(true, Ordering::SeqCst);
        self.asked.lock().unwrap().push(hash);
        let block = self.blocks.iter().find(|b| b.header.hash() == hash);
        let block = block.unwrap().clone();
        Box::pin(async move { Ok(block) })
    }
}

/// The user pauses, or closes the app, while the first blocks of a long
/// withheld list are fetched: that slice is settled, the rest is kept for
/// the next start, and the floor its coin owes is stored.
#[test]
fn x120_a_stop_between_two_slices_keeps_the_rest_withheld() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for closes in [false, true] {
        let mut header = BlockHeader {
            version: 0,
            prev_block: Hash256::ZERO,
            merkle_root: Hash256::ZERO,
            time: 1_614_369_600,
            bits: 0,
            nonce: 0,
        };
        let (mut blocks, mut withheld) = (Vec::new(), Vec::new());
        for h in 1..=300u64 {
            let payee = if [50, 200].contains(&h) { &PAYEE } else { &FAR };
            let coinbase = RawTx {
                inputs: Vec::new(),
                ..pay(&FAR, outpoint(Hash256::ZERO))
            };
            let tx = pay(payee, outpoint(Hash256::of(&h.to_le_bytes())));
            withheld.push((tx.txid(), h));
            header.merkle_root = merkle_root_mutated(&[coinbase.txid(), tx.txid()]).0;
            blocks.push(Block {
                header,
                transactions: vec![coinbase, tx],
            });
            header.prev_block = header.hash();
        }
        let hashes: Vec<Hash256> = blocks.iter().map(|b| b.header.hash()).collect();
        let (_rt, _rx, db_path, base, starts) = floor_fixture("x120", 0);
        set(&db_path, "scanned_height", "0");
        set(&db_path, "scan_growth_floor", "");
        let chain_dir = db_path.with_file_name("chain");
        std::fs::create_dir_all(&chain_dir).unwrap();
        let mut store = Store::open_cold(&chain_dir, 1).unwrap();
        for block in &blocks {
            store.append(&block.header).unwrap();
        }
        store.dat.flush().unwrap();
        drop(store);
        let wallet = BookWallet::new(&db_path, false);
        let flag = Arc::new(AtomicBool::new(false));
        let fetcher = Arc::new(FlagFetcher {
            blocks: blocks.clone(),
            asked: Mutex::new(Vec::new()),
            flag: flag.clone(),
        });
        let start = || {
            let wired: Arc<dyn HiddenBlockFetcher> = fetcher.clone();
            let ledger = Ledger::open(db_path.with_file_name("ledger.sqlite"), Params::REGTEST);
            SpvRuntime::new(
                Chain::Regtest,
                Arc::new(HeldSide {
                    base: BaseSide {
                        base: base.clone(),
                        starts: starts.clone(),
                    },
                    withheld: withheld.clone(),
                }),
                None,
                broadcast::channel::<Event>(256).0,
                Box::new(|| 1_700_000_000u64),
                Some(ledger.unwrap()),
            )
            .with_wallet_db(Some(db_path.clone()))
            .with_chain_dir(chain_dir.clone())
            .with_hidden_fetcher(Some(wired))
            .startup(&wallet)
        };
        if closes {
            rl_spv::scan::scanner::set_stop_flag(Some(flag.clone()));
        } else {
            rl_spv::scan::scanner::set_scan_pause(Some(flag.clone()));
        }
        let first = start();
        rl_spv::scan::scanner::set_stop_flag(None);
        rl_spv::scan::scanner::set_scan_pause(None);
        assert_eq!(first.is_err(), closes, "{first:?}");
        assert_eq!(*fetcher.asked.lock().unwrap(), hashes[..128], "one slice");
        assert_eq!(
            setting(&db_path, "scanned_height").as_deref(),
            Some("128"),
            "the rest keeps its cap"
        );
        let tx = |h: usize| &blocks[h - 1].transactions[1];
        assert!(booked(&db_path, tx(50)) && !booked(&db_path, tx(200)));
        assert_eq!(setting(&db_path, "scan_growth_floor").as_deref(), Some("0"));

        fetcher.asked.lock().unwrap().clear();
        start().expect("the next start completes");
        // The floor's re-check first; then the rest, from where it stopped.
        assert_eq!(fetcher.asked.lock().unwrap()[128..300], hashes[128..]);
        assert!(booked(&db_path, tx(200)));
        assert_eq!(
            setting(&db_path, "scanned_height").as_deref(),
            Some("300"),
            "nothing is withheld any more"
        );
    }
}
