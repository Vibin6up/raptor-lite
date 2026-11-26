//! P6-X19: a scan PAUSED right after the batch that grew the gap window.
//!
//! Its own test binary on purpose: the scan pause token is process-wide
//! (`rl_spv::scan::scanner::set_scan_pause`), so a pause held here would
//! also stop the scans of every other test running in the same process.
//! The kill / error cuts, the fork and the booking assertions live with the
//! runtime (`spv.rs`, `p6_x19_*`); this file covers the pause branch, which
//! ends the phase without an error and resumes through the pump.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// The fixture chain: `scanned_height` 41, tip 47 — three 2-block batches.
const TIP: u64 = 47;
const FLOOR: u64 = 41;

/// A fresh wallet db whose `scanned_height` is the fixture floor + a
/// regtest ledger in its own file.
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

fn marker(db_path: &std::path::Path) -> Option<String> {
    rl_store::WalletDb::open(db_path)
        .unwrap()
        .settings_get("scanned_height")
        .unwrap()
}

/// A wallet whose window grows once: a payment to `a` adds `b`.
struct GrowWallet {
    a: Hash160,
    b: Hash160,
    grown: AtomicBool,
}

impl WalletWatch for GrowWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let mut hash160s = vec![self.a];
        if self.grown.load(Ordering::SeqCst) {
            hash160s.push(self.b);
        }
        Ok(WatchSet {
            hash160s,
            outpoints: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        if *hash == self.a {
            self.grown.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// One `scan_batch` call the [`GrowSide`] served: its start, the marker on
/// disk on entry, the size of the watch it ran with, and whether it
/// delivered the payment to `b`.
type GrowLog = Arc<Mutex<Vec<(u64, Option<String>, usize, bool)>>>;

/// A bloom-shaped side on the fixture chain (floor 41, tip 47) in 2-block
/// batches: 42..=43, 44..=45, 46..=47. `a` is paid at height 44, `b` at
/// height 42 — and like a peer's filter it delivers a payment only to a
/// hash in the watch it was asked with. Call number `trip_at` is the
/// user's pause landing at that batch boundary.
struct GrowSide {
    db_path: PathBuf,
    pause: Arc<AtomicBool>,
    trip_at: u32,
    calls: std::sync::atomic::AtomicU32,
    a: Hash160,
    b: Hash160,
    log: GrowLog,
}

fn pay(h: &Hash160, tag: u32) -> rl_primitives::tx::RawTx {
    let mut script = vec![0x76, 0xa9, 0x14];
    script.extend_from_slice(h.as_bytes());
    script.extend_from_slice(&[0x88, 0xac]);
    rl_primitives::tx::RawTx {
        version: 2,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![rl_primitives::tx::TxOut {
            script,
            value: 100_000,
        }],
        nlocktime: tag,
        extra_payload: Vec::new(),
    }
}

impl SpvSide for GrowSide {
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

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: TIP,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        let cancelled = || SpvError::Phase {
            phase: "scan",
            message: "cancelled by the scan pause".into(),
        };
        if rl_spv::scan::scanner::scan_paused() {
            return Err(cancelled());
        }
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.trip_at {
            self.pause.store(true, Ordering::SeqCst);
            return Err(cancelled());
        }
        let end = (start + 1).min(TIP);
        let mut events = Vec::new();
        let mut gave_b = false;
        for (height, hash, tag) in [(42u64, self.b, 2u32), (44, self.a, 1)] {
            if (start..=end).contains(&height) && watch.hash160s.contains(&hash) {
                gave_b |= hash == self.b;
                events.push(SpvEvent::ScanTx {
                    tx: pay(&hash, tag),
                    height,
                    block_hash: Hash256::of(&height.to_le_bytes()),
                });
            }
        }
        self.log
            .lock()
            .unwrap()
            .push((start, marker(&self.db_path), watch.hash160s.len(), gave_b));
        Ok(ScanBatch {
            scanned: end,
            events,
            withheld: Vec::new(),
            done: end >= TIP,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

fn growth_floor(db_path: &std::path::Path) -> Option<String> {
    rl_store::WalletDb::open(db_path)
        .unwrap()
        .settings_get("scan_growth_floor")
        .unwrap()
        .filter(|s| !s.is_empty())
}

/// The startup scan is PAUSED right after the batch that grew the window
/// (the pause branch skips the pass-end re-cover by design). Batch 1
/// (42..=43) ran with the narrow window, so the payment to `b` at 42 was
/// not delivered; batch 2 (44..=45) pays `a`, which adds `b`; the pause
/// lands at batch 3's boundary. Before P6-X19 the marker (45) and the
/// grown window were all that was stored, and the resumed scan went on
/// from 46: the payment at 42 was never asked for again. Now the growing
/// batch stores the floor (41); it stays through the pause, and the first
/// round after the resume re-checks 42..=45 with the grown window — the
/// marker stays at 45 throughout — then clears the floor.
#[test]
fn p6_x19_pause_after_a_growing_batch_rechecks_on_resume() {
    let (db_path, ledger) = fixture("x19-pause");
    let pause = Arc::new(AtomicBool::new(false));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let a = Hash160::from_stored([0xA1; 20]);
    let b = Hash160::from_stored([0xB2; 20]);
    let log: GrowLog = Arc::new(Mutex::new(Vec::new()));
    let side = GrowSide {
        db_path: db_path.clone(),
        pause: pause.clone(),
        trip_at: 3,
        calls: std::sync::atomic::AtomicU32::new(0),
        a,
        b,
        log: log.clone(),
    };
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    let wallet = GrowWallet {
        a,
        b,
        grown: AtomicBool::new(false),
    };

    rt.startup(&wallet)
        .expect("a paused startup scan is not an error");
    assert!(pause.load(Ordering::SeqCst), "batch 3 was paused");
    assert!(
        wallet.grown.load(Ordering::SeqCst),
        "batch 2 grew the window"
    );
    assert_eq!(
        marker(&db_path).as_deref(),
        Some("45"),
        "the paused scan keeps the growing batch's resume point"
    );
    let served = log.lock().unwrap().len();
    assert_eq!(served, 2, "two batches ran before the pause");

    // A round while still paused: nothing is scanned, nothing is lost.
    rt.pump(&wallet).expect("a paused round");
    assert_eq!(log.lock().unwrap().len(), served, "paused: no batch ran");
    let floor_while_paused = growth_floor(&db_path);
    assert_eq!(marker(&db_path).as_deref(), Some("45"));

    // The resume.
    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    let recheck: Vec<_> = log.lock().unwrap()[served..].to_vec();
    assert_eq!(
        recheck.iter().filter(|(.., gave_b)| *gave_b).count(),
        1,
        "the payment at 42 to the newly covered address is delivered, once: {recheck:?}"
    );
    assert_eq!(
        recheck.first().map(|(start, _, len, _)| (*start, *len)),
        Some((42, 2)),
        "the re-check starts at the floor + 1 with the grown window: {recheck:?}"
    );
    assert!(
        recheck
            .iter()
            .all(|(_, marker, ..)| marker.as_deref() == Some("45")),
        "the marker kept its resume point through the re-check: {recheck:?}"
    );
    assert_eq!(marker(&db_path).as_deref(), Some("45"));
    assert_eq!(
        floor_while_paused.as_deref(),
        Some("41"),
        "the floor stays set while paused"
    );
    assert_eq!(growth_floor(&db_path), None, "the re-check cleared it");

    // A further round owes nothing.
    let served = log.lock().unwrap().len();
    rt.pump(&wallet).expect("a quiet round");
    assert_eq!(log.lock().unwrap().len(), served, "no second re-check");
}
