//! P5-FX-004a (Fable 004 items a + c): a cancel token for scans, and the
//! appeared-wallet scan runs in batches.
//!
//! Item c: the pump's appeared-wallet rescan used to run in ONE shot —
//! no stop check (the scanner's flag was thread-local, invisible from
//! the pump thread), and nothing was persisted until it finished. Now it
//! streams in height batches like the startup scan: every batch is
//! applied and its `scanned_height` persisted before the next is asked,
//! so a cancel stops after the current batch and a resume continues from
//! the last finished batch.
//!
//! These tests drive `SpvRuntime::pump` directly (no `Core`, no driver)
//! against a scripted batch side. The driver's pause token is bridged in
//! through the `rl-spv` slots the scan paths read (the production bridge
//! is the driver's `start_prepared`/`spv_pump` publish — the same slots).
//! The side's `pump()` emulates the production `LiveSide` step-2 scan
//! (scan `scanned_height + 1 ..= tip` with the side's last watch,
//! persisting per batch, pause-checked at each batch boundary), so the
//! RESUME half runs the same path the driver's rounds run.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanBatch, ScanPhase, SpvError, SpvEvent, SpvRuntime,
    SpvSide, WalletWatch,
};
use rl_core::{Chain, Params, api::Event};
use rl_primitives::hash::{Hash160, Hash256};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::Ledger;

/// The fixture chain's tip: `scanned_height` 41 (the fixture floor) leaves
/// six blocks (42..=47) to scan — two batches of five.
const TIP: u64 = 47;
const BATCH: u64 = 5;
const FLOOR: u64 = 41;

/// RAII: the test's pause token is cleared from the `rl-spv` slot when it
/// drops (no later test inherits a stale token).
///
/// It also holds this file's serial lock: the pause slot is process-wide,
/// so two of these tests running at once would trade tokens (P6-X15).
struct PauseGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
static SERIAL: Mutex<()> = Mutex::new(());
impl Drop for PauseGuard {
    fn drop(&mut self) {
        rl_spv::scan::scanner::set_scan_pause(None);
    }
}

/// Publish `flag` as the pause token (the production bridge's job) and
/// return the guard that clears it.
fn publish_pause(flag: Arc<AtomicBool>) -> PauseGuard {
    let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&flag)));
    PauseGuard(serial)
}

/// A fresh wallet db whose `scanned_height` is the fixture floor (41) + a
/// regtest ledger (the `SpvRuntime` constructor shape of the growth
/// tests).
fn fixture(tag: &str) -> (PathBuf, Ledger) {
    let dir = std::env::temp_dir().join(format!(
        "rl-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("wallet.sqlite");
    let ledger_path = dir.join("ledger.sqlite");
    let db = rl_store::WalletDb::create(&db_path).unwrap();
    db.settings_set("scanned_height", &FLOOR.to_string())
        .unwrap();
    drop(db);
    let ledger = Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    (db_path, ledger)
}

/// A wallet that APPEARED mid-run: one watched address, never pays
/// (no growth — the rescan is a single pass).
#[derive(Clone)]
struct AppearWallet {
    hash: Hash160,
}

impl WalletWatch for AppearWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: vec![self.hash],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    // `mark_paid` stays the trait default (no-op): the wallet never
    // grows, so the rescan reaches its fixed point on the first pass.
}

/// The batch log shared between the side and the test: each runtime-driven
/// batch records `(start, the persisted scanned_height on entry)`.
type BatchLog = Arc<Mutex<Vec<(u64, Option<u64>)>>>;

/// A scripted batch side on tip 47:
///
/// - `scan_batch(watch, start)` yields `[start ..= min(start + BATCH − 1,
///   TIP)]`, `done` at the tip, no events, no withheld payments. Every
///   call records `(start, the persisted scanned_height read on entry)`
///   — the persistence-between-batches evidence. When `trip_at` names a
///   call number, that call sets the pause token and fails with the
///   scanner's boundary-error shape (the side's own batch-boundary check
///   firing).
/// - `pump()` emulates the production `LiveSide` step-2: with a non-empty
///   last watch it scans `[scanned_height + 1 ..= TIP]` in the same
///   batches, persisting `scanned_height` per batch, pause-checked at
///   each batch boundary (a paused round scans nothing new); it records
///   the range's start (the resume point the resumed scan continued
///   from).
#[derive(Clone)]
struct BatchSide {
    db_path: PathBuf,
    pause: Arc<AtomicBool>,
    trip_at: Option<u32>,
    /// P6-X15: the scripted trip is a peer error, not a pause (the token
    /// stays clear).
    trip_is_error: bool,
    batch_count: Arc<std::sync::atomic::AtomicUsize>,
    calls: BatchLog,
    last_watch: Arc<Mutex<Vec<Hash160>>>,
    step2_starts: Arc<Mutex<Vec<u64>>>,
    /// P6-X27: the header store's base — `covers` refuses below it.
    store_base: Arc<AtomicU64>,
    /// P6-X27: `pump()` reports the tip first (a running runtime knows it).
    tip_in_head: bool,
}

impl BatchSide {
    fn new(db_path: PathBuf, pause: Arc<AtomicBool>, trip_at: Option<u32>) -> Self {
        Self {
            db_path,
            pause,
            trip_at,
            trip_is_error: false,
            batch_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            calls: Arc::new(Mutex::new(Vec::new())),
            last_watch: Arc::new(Mutex::new(Vec::new())),
            step2_starts: Arc::new(Mutex::new(Vec::new())),
            store_base: Arc::new(AtomicU64::new(0)),
            tip_in_head: false,
        }
    }

    /// The scripted trip as a peer error (no pause).
    fn peer_error(mut self) -> Self {
        self.trip_is_error = true;
        self
    }

    /// One batch of `[start ..= scanned]` (the side's scanner shape): the
    /// pause is checked at the batch boundary first (the scanner's own
    // check), then the scripted trip, then the batch is built.
    fn one_batch(&self, start: u64) -> Result<ScanBatch, SpvError> {
        if rl_spv::scan::scanner::scan_paused() {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "cancelled by the scan pause".into(),
            });
        }
        // The 1-based index of this batch among ALL batches the side ran
        // (runtime-driven and step-2 alike) — the scripted trip's target.
        let n = self.batch_count.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(trip) = self.trip_at
            && trip as usize == n
        {
            // The user's cancel lands here: the side's scanner stops the
            // batch in flight — the finished batches keep their points.
            if self.trip_is_error {
                return Err(SpvError::Phase {
                    phase: "scan",
                    message: "injected peer error".into(),
                });
            }
            self.pause.store(true, Ordering::SeqCst);
            return Err(SpvError::Phase {
                phase: "scan",
                message: "cancelled by the scan pause".into(),
            });
        }
        let scanned = (start + BATCH.saturating_sub(1)).min(TIP);
        Ok(ScanBatch {
            scanned,
            events: Vec::new(),
            withheld: Vec::new(),
            done: scanned >= TIP,
        })
    }

    fn scanned_from_db(&self) -> Option<u64> {
        let db = rl_store::WalletDb::open(&self.db_path).ok()?;
        db.settings_get("scanned_height")
            .ok()?
            .and_then(|s| s.parse().ok())
    }

    fn persist_scanned(&self, height: u64) {
        rl_store::WalletDb::open(&self.db_path)
            .unwrap()
            .settings_set("scanned_height", &height.to_string())
            .unwrap();
    }

    /// The step-2 emulation (production `LiveSide::pump`'s scan step):
    /// scan `[scanned_height + 1 ..= TIP]` with the last watch, batch by
    /// batch, persisting per batch; a pause at a boundary ends the step
    /// (the production side logs and breaks).
    fn step2(&self) -> Vec<SpvEvent> {
        let watch = self.last_watch.lock().unwrap().clone();
        if watch.is_empty() {
            return Vec::new(); // an empty watch scans nothing (the side's seat)
        }
        // P6-X15: no stored marker, no scan, exactly like the live side
        // (`live.rs` step 2: `let Some(scanned) = self.scanned_height()`).
        let Some(sh) = self.scanned_from_db() else {
            return Vec::new();
        };
        let mut cursor = sh + 1;
        let mut events = Vec::new();
        while cursor <= TIP {
            if rl_spv::scan::scanner::scan_paused() {
                break; // paused: the next round resumes from the persisted point
            }
            let start = cursor;
            self.step2_starts.lock().unwrap().push(start);
            match self.one_batch(start) {
                Ok(sc) => {
                    self.persist_scanned(sc.scanned);
                    events.extend(sc.events);
                    if sc.done {
                        break;
                    }
                    cursor = sc.scanned + 1;
                }
                Err(_) => break, // the scanner cancelled the step (pause)
            }
        }
        events
    }
}

impl SpvSide for BatchSide {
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

    fn sml(&self, _tip: u64) -> Result<u64, SpvError> {
        Ok(TIP.saturating_sub(8))
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(TIP),
            live: true,
        })
    }

    fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        // The one-shot shape is gone from the runtime's appeared path —
        // the growth block streams `scan_batch`; this fallback keeps the
        // trait total for any caller that still asks for a one-shot.
        let sc = self.one_batch(start)?;
        Ok(ScanPhase {
            scanned: sc.scanned,
            events: sc.events,
            withheld: sc.withheld,
        })
    }

    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        // The side keeps the watch it last scanned with (step 2's set).
        *self.last_watch.lock().unwrap() = watch.hash160s.clone();
        // Record the persisted resume point ON ENTRY — what the previous
        // batch (or the fixture) left behind.
        self.calls
            .lock()
            .unwrap()
            .push((start, self.scanned_from_db()));
        self.one_batch(start)
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        let mut events = Vec::new();
        if self.tip_in_head {
            events.push(SpvEvent::Tip {
                height: TIP,
                hash: Hash256::of(&[TIP as u8; 32]),
                pow_verified_through: TIP,
                chainlocked_height: Some(TIP),
                agreed: true,
            });
        }
        events.extend(self.step2());
        events
    }

    fn covers(&self, height: u64) -> bool {
        height >= self.store_base.load(Ordering::SeqCst)
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        *self.last_watch.lock().unwrap() = watch.hash160s.clone();
        Ok(())
    }
}

/// Item c, batch half: a wallet that appears mid-run is scanned in TWO
/// or more batches (the fixture floor 41 → tip 47 is six blocks, two
/// batches of five), and `scanned_height` is persisted BETWEEN the
/// batches — the second batch sees the first batch's point on entry, and
/// the final point is the tip.
#[test]
fn appeared_wallet_scans_in_batches_persisting_between_them() {
    let (db_path, ledger) = fixture("fx004a-batch");
    let pause = Arc::new(AtomicBool::new(false));
    let _guard = publish_pause(Arc::clone(&pause)); // the driver would publish it
    let side = BatchSide::new(db_path.clone(), pause, None);
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side.clone()),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    // The watch a startup left behind: EMPTY — the wallet below has
    // appeared since.
    .with_watch(WatchSet::default());

    rt.pump(&AppearWallet {
        hash: Hash160::from_stored([0xAB; 20]),
    })
    .expect("the appeared-wallet round completes");

    let calls = side.calls.lock().unwrap().clone();
    assert!(
        calls.len() >= 2,
        "the appeared scan streamed in {} batch(es) — it must run in at least two",
        calls.len()
    );
    assert_eq!(calls[0].0, FLOOR + 1, "the rescan starts at the floor + 1");
    assert_eq!(
        calls[0].1,
        Some(FLOOR),
        "the first batch sees the fixture's persisted floor"
    );
    assert_eq!(
        calls[1].0,
        calls[0].0 + BATCH,
        "the second batch starts at the first batch's boundary"
    );
    assert_eq!(
        calls[1].1,
        Some(FLOOR + BATCH),
        "scanned_height was persisted BETWEEN the batches (the second batch sees 46, not the floor)"
    );
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some(TIP.to_string().as_str()),
        "the final persisted point is the scanned tip"
    );
}

/// Items a + c together: a cancel landing BETWEEN batches stops the
/// appeared-wallet scan after the first batch (its resume point persists
/// at the batch boundary), and — after `resume` — the next round's
/// step-2 scan CONTINUES from that boundary (`scanned_height + 1`), not
/// from the range's start.
#[test]
fn cancel_between_batches_stops_the_scan_and_resume_continues() {
    let (db_path, ledger) = fixture("fx004a-resume");
    let pause = Arc::new(AtomicBool::new(false));
    let _guard = publish_pause(Arc::clone(&pause));
    // The cancel lands on the SECOND scan_batch call (between batch 1
    // and batch 2 of the appeared rescan).
    let side = BatchSide::new(db_path.clone(), pause.clone(), Some(2));
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side.clone()),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_watch(WatchSet::default());

    // ---- round 1: the rescan runs batch 1 (42..=46), then the cancel
    // lands at batch 2's boundary.
    rt.pump(&AppearWallet {
        hash: Hash160::from_stored([0xAB; 20]),
    })
    .expect("the round ends cleanly at the pause (a pause is not an error)");
    assert!(
        pause.load(Ordering::SeqCst),
        "the side's scanner tripped the cancel between batches"
    );
    assert_eq!(
        side.calls.lock().unwrap().len(),
        2,
        "batch 2 was requested (and cancelled) but batch 1 finished"
    );
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some((FLOOR + BATCH).to_string().as_str()),
        "the finished batch's boundary is the persisted resume point (46, not the floor, not the tip)"
    );

    // ---- resume (the driver's `resume_scan` clears the token).
    pause.store(false, Ordering::SeqCst);

    // ---- round 2: the side's step-2 scan resumes from the persisted
    // boundary — 47, NOT the range's start (42).
    rt.pump(&AppearWallet {
        hash: Hash160::from_stored([0xAB; 20]),
    })
    .expect("the resumed round completes");
    assert_eq!(
        side.step2_starts.lock().unwrap().clone(),
        vec![TIP],
        "the resumed step-2 scan continued from the last finished batch (47), not the range's start"
    );
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some(TIP.to_string().as_str()),
        "the resumed scan reached the tip"
    );
}

// ---- P6-X15 round 2 (X15-R finding 1): a wallet with NO marker yet ----

/// The fixture without its marker: a wallet created or restored mid-run
/// has only `scan_from` (here floor + 1), so its scan starts at 42.
fn unset_fixture(tag: &str) -> (PathBuf, Ledger) {
    let (db_path, ledger) = fixture(tag);
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    db.conn()
        .execute("DELETE FROM settings WHERE key = 'scanned_height'", [])
        .unwrap();
    db.settings_set("scan_from", &(FLOOR + 1).to_string())
        .unwrap();
    assert_eq!(db.settings_get("scanned_height").unwrap(), None);
    (db_path, ledger)
}

fn marker(db_path: &std::path::Path) -> Option<String> {
    rl_store::WalletDb::open(db_path)
        .unwrap()
        .settings_get("scanned_height")
        .unwrap()
}

/// A wallet appears mid-run with no marker, and the FIRST batch of its
/// rescan does not finish: paused, or cut by a peer error. The growth
/// rollback must leave the range's floor (41) on disk. The live side's
/// scan step runs only from a stored marker and the wallet no longer
/// counts as "appeared" next round, so without it nothing scans this
/// wallet again until a restart (round 1 of P6-X15 capped an unset marker
/// like a fork rewind, which leaves it unset). The next round's step 2
/// then scans the whole range from the floor.
#[test]
fn p6_x15_appeared_wallet_without_a_marker_keeps_its_floor_when_the_first_batch_stops() {
    for peer_error in [false, true] {
        let (db_path, ledger) = unset_fixture("x15r-unset");
        let pause = Arc::new(AtomicBool::new(false));
        let _guard = publish_pause(Arc::clone(&pause));
        let side = BatchSide::new(db_path.clone(), pause.clone(), Some(1));
        let side = if peer_error { side.peer_error() } else { side };
        let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
        let mut rt = SpvRuntime::new(
            Chain::Regtest,
            Arc::new(side.clone()),
            None,
            ev_tx,
            Box::new(|| 1_700_000_000u64),
            Some(ledger),
        )
        .with_wallet_db(Some(db_path.clone()))
        .with_watch(WatchSet::default());
        let wallet = AppearWallet {
            hash: Hash160::from_stored([0xAB; 20]),
        };

        let round1 = rt.pump(&wallet);
        assert_eq!(
            round1.is_err(),
            peer_error,
            "peer_error={peer_error}: a pause ends the round cleanly, a peer error fails it: {round1:?}"
        );
        assert_eq!(pause.load(Ordering::SeqCst), !peer_error);
        assert_eq!(
            marker(&db_path).as_deref(),
            Some(FLOOR.to_string().as_str()),
            "peer_error={peer_error}: the appeared wallet's floor is on disk after the stopped first batch"
        );

        pause.store(false, Ordering::SeqCst);
        rt.pump(&wallet).expect("the next round completes");
        assert_eq!(
            side.step2_starts.lock().unwrap().clone(),
            vec![FLOOR + 1, FLOOR + 1 + BATCH],
            "peer_error={peer_error}: step 2 scanned the whole range from the floor"
        );
        assert_eq!(
            marker(&db_path).as_deref(),
            Some(TIP.to_string().as_str()),
            "peer_error={peer_error}: the wallet is scanned to the tip in this run"
        );
    }
}

/// The startup's side of the same finding: a restored wallet (no marker)
/// whose startup scan is paused before its first batch finishes. The phase
/// ends paused and the driver goes to steady state; the resumed scan is
/// the side's step 2, which needs a stored marker. The paused phase stores
/// the range's floor.
#[test]
fn p6_x15_startup_paused_before_its_first_batch_keeps_the_floor() {
    let (db_path, ledger) = unset_fixture("x15r-unset-start");
    let pause = Arc::new(AtomicBool::new(false));
    let _guard = publish_pause(Arc::clone(&pause));
    let side = BatchSide::new(db_path.clone(), pause.clone(), Some(1));
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side.clone()),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    let wallet = AppearWallet {
        hash: Hash160::from_stored([0xAB; 20]),
    };

    rt.startup(&wallet)
        .expect("a paused startup scan is not an error");
    assert!(pause.load(Ordering::SeqCst), "the first batch was paused");
    assert_eq!(
        marker(&db_path).as_deref(),
        Some(FLOOR.to_string().as_str()),
        "the paused scan left the range's floor for the resumed scan"
    );

    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    assert_eq!(
        marker(&db_path).as_deref(),
        Some(TIP.to_string().as_str()),
        "the resumed scan reached the tip in this run"
    );
}

/// P6-X27 (a4F F4): a wallet appears mid-run with a start (42) below the
/// header store's base (44). The round does not scan it (the live side
/// would clamp the start up to its base and the marker would pass the
/// blocks below unscanned): it reports `uncovered_below` and waits, with no
/// marker written. Once the store covers the start, the next round scans
/// the wallet from 42. Before X27 the first round scanned from the
/// uncovered start at once.
#[test]
fn x27_appeared_wallet_below_the_stored_headers_waits_for_coverage() {
    let (db_path, ledger) = unset_fixture("x27-uncovered");
    let pause = Arc::new(AtomicBool::new(false));
    let _guard = publish_pause(Arc::clone(&pause));
    let mut side = BatchSide::new(db_path.clone(), pause, None);
    side.tip_in_head = true;
    side.store_base.store(FLOOR + 3, Ordering::SeqCst);
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(256);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side.clone()),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_watch(WatchSet::default());
    let wallet = AppearWallet {
        hash: Hash160::from_stored([0xAB; 20]),
    };

    rt.pump(&wallet).expect("the uncovered round completes");
    assert!(
        side.calls.lock().unwrap().is_empty(),
        "nothing below the stored headers was scanned"
    );
    assert_eq!(marker(&db_path), None, "no marker over unscanned blocks");
    let mut uncovered = None;
    while let Ok(ev) = ev_rx.try_recv() {
        if let Event::Sync(p) = ev {
            uncovered = uncovered.or(p.uncovered_below);
        }
    }
    // The base comes from the chain dir's store (none here: 0).
    assert!(uncovered.is_some(), "the gap is reported");

    side.store_base.store(0, Ordering::SeqCst);
    rt.pump(&wallet).expect("the covered round completes");
    assert_eq!(
        side.calls.lock().unwrap().first().map(|c| c.0),
        Some(FLOOR + 1),
        "the wallet is scanned from its own start"
    );
    assert_eq!(marker(&db_path).as_deref(), Some(TIP.to_string().as_str()));
}
