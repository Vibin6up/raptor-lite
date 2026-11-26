//! P6-X52a (X34 review L-C2): a scan PAUSED while a growth re-check is
//! held below the stored headers.
//!
//! Its own test binary, like `growth_pause.rs`: the scan pause token is
//! process-wide (`rl_spv::scan::scanner::set_scan_pause`), so a pause held
//! here would also stop the scans of every other test in the same process.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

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
/// read synced until Resume. The state ends only with Resume AND coverage:
/// then the re-check runs from the floor and the floor is settled.
#[test]
fn x52a_pause_during_a_recheck_hold_keeps_the_incomplete_state() {
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "rl-x52a-recheck-pause-{}-{}",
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

    let pause = Arc::new(AtomicBool::new(true));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let base = Arc::new(AtomicU64::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let side = BaseSide {
        base: base.clone(),
        starts: starts.clone(),
    };
    let (ev_tx, mut rx) = broadcast::channel::<Event>(256);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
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

    // Resume plus coverage: the re-check runs from the floor.
    base.store(0, Ordering::SeqCst);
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
