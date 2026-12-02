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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, PumpRound, PumpScanBatch, ScanBatch, ScanPhase, SpvError,
    SpvEvent, SpvRuntime, SpvSide, WalletWatch,
};
use rl_core::{Chain, Params, api::Event};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::OutPoint;
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::Ledger;

/// The pause token is process-wide: the tests of this binary run one at a
/// time (P6-X50 added the second and third).
static SERIAL: Mutex<()> = Mutex::new(());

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
            keyed: Default::default(),
            pubkeys: Vec::new(),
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
                events.push({
                    let __x162 = pay(&hash, tag);
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height,
                        block_hash: Hash256::of(&height.to_le_bytes()),
                    }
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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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

// ---------------------------------------------------------------------------
// P6-X50 (a4 fix-check, Fable F1): growth by membership, not length

/// A wallet whose watch carries OUTPOINTS, as the real one does. The window
/// is a chain: the first payment to `chain[i]` adds `chain[i + 1]` and one
/// coin. `spent` are coins whose spends are mined but not yet Final: they
/// are in the set until [`CoinWallet::finalise`] (a `Tip` turned the spends
/// Final — the real set drops such coins).
struct CoinWallet {
    chain: Vec<Hash160>,
    known: AtomicUsize,
    spent: Mutex<Vec<OutPoint>>,
    coins: Mutex<Vec<OutPoint>>,
}

fn coin(tag: u32) -> OutPoint {
    OutPoint {
        txid: pay(&Hash160::from_stored([0xEE; 20]), tag).txid(),
        vout: 0,
    }
}

impl CoinWallet {
    fn new(chain: Vec<Hash160>) -> Self {
        Self {
            chain,
            known: AtomicUsize::new(1),
            spent: Mutex::new(vec![coin(901), coin(902), coin(903)]),
            coins: Mutex::new(Vec::new()),
        }
    }

    fn finalise(&self) {
        self.spent.lock().unwrap().clear();
    }
}

impl WalletWatch for CoinWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let mut outpoints = self.spent.lock().unwrap().clone();
        outpoints.extend(self.coins.lock().unwrap().iter().copied());
        Ok(WatchSet {
            hash160s: self.chain[..self.known.load(Ordering::SeqCst)].to_vec(),
            outpoints,
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        let Some(i) = self.chain.iter().position(|h| h == hash) else {
            return Ok(());
        };
        if i + 1 < self.chain.len() && self.known.load(Ordering::SeqCst) == i + 1 {
            self.known.store(i + 2, Ordering::SeqCst);
            self.coins.lock().unwrap().push(coin(i as u32));
        }
        Ok(())
    }
}

/// One payment a [`FilterSide`] delivered: its height, its payee, and the
/// marker and the growth floor on disk at that moment.
type Delivered = Arc<Mutex<Vec<(u64, Hash160, Option<String>, Option<String>)>>>;

/// A bloom-shaped side in 2-block batches. Like a peer's filter it delivers
/// a payment only to a hash in the watch it scans with; like the live side
/// its steady round's scan step runs from the marker with the watch it was
/// last handed (`scan_batch`'s, or `extend_watch`'s). Batch call number
/// `trip_at` is the user's pause.
struct FilterSide {
    db_path: PathBuf,
    pause: Arc<AtomicBool>,
    trip_at: u32,
    calls: AtomicU32,
    tip: AtomicU64,
    payments: Vec<(u64, Hash160, u32)>,
    last_watch: Mutex<WatchSet>,
    delivered: Delivered,
}

impl FilterSide {
    fn events(&self, watch: &WatchSet, from: u64, to: u64) -> Vec<SpvEvent> {
        let mut events = Vec::new();
        for (height, hash, tag) in &self.payments {
            if (from..=to).contains(height) && watch.hash160s.contains(hash) {
                self.delivered.lock().unwrap().push((
                    *height,
                    *hash,
                    marker(&self.db_path),
                    growth_floor(&self.db_path),
                ));
                events.push({
                    let __x162 = pay(hash, *tag);
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height: *height,
                        block_hash: Hash256::of(&height.to_le_bytes()),
                    }
                });
            }
        }
        events
    }
}

impl SpvSide for FilterSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let tip = self.tip.load(Ordering::SeqCst);
        Ok(HeaderPhase {
            tip,
            hash: Hash256::of(&[tip as u8; 32]),
            pow_verified_through: tip,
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
            scanned: self.tip.load(Ordering::SeqCst),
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
        *self.last_watch.lock().unwrap() = watch.clone();
        let tip = self.tip.load(Ordering::SeqCst);
        let end = (start + 1).min(tip);
        Ok(ScanBatch {
            scanned: end,
            events: self.events(watch, start, end),
            withheld: Vec::new(),
            done: end >= tip,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn pump_round(&self) -> PumpRound {
        let tip = self.tip.load(Ordering::SeqCst);
        let from = marker(&self.db_path)
            .and_then(|s| s.parse::<u64>().ok())
            .expect("a resume point")
            + 1;
        if rl_spv::scan::scanner::scan_paused() || from > tip {
            return PumpRound::default();
        }
        let watch = self.last_watch.lock().unwrap().clone();
        PumpRound {
            scan: vec![PumpScanBatch {
                events: self.events(&watch, from, tip),
                resume: tip,
                scanned: tip,
                withheld: Vec::new(),
            }],
            ..PumpRound::default()
        }
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        *self.last_watch.lock().unwrap() = watch.clone();
        Ok(())
    }
}

/// The shared opening: the startup scan grows the window in batch 2 (`a`
/// at 44 adds `b` and a coin; floor 41 stored), is paused at batch 3
/// (marker 45), and then a `Tip` turns three spends Final — the three
/// spent coins leave the WALLET's set, while the runtime's copy keeps
/// them. From here the wallet's set is the shorter one, whatever it gains.
fn paused_then_finalised(
    tag: &str,
    tip_after: u64,
    payments: Vec<(u64, Hash160, u32)>,
    chain: Vec<Hash160>,
) -> (
    PathBuf,
    SpvRuntime,
    CoinWallet,
    Arc<FilterSide>,
    Arc<AtomicBool>,
) {
    let (db_path, ledger) = fixture(tag);
    let pause = Arc::new(AtomicBool::new(false));
    rl_spv::scan::scanner::set_scan_pause(Some(Arc::clone(&pause)));
    let side = Arc::new(FilterSide {
        db_path: db_path.clone(),
        pause: pause.clone(),
        trip_at: 3,
        calls: AtomicU32::new(0),
        tip: AtomicU64::new(TIP),
        payments,
        last_watch: Mutex::new(WatchSet::default()),
        delivered: Arc::new(Mutex::new(Vec::new())),
    });
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    let wallet = CoinWallet::new(chain);
    rt.startup(&wallet)
        .expect("a paused startup scan is not an error");
    assert!(pause.load(Ordering::SeqCst), "batch 3 was paused");
    assert_eq!(marker(&db_path).as_deref(), Some("45"));
    assert_eq!(growth_floor(&db_path).as_deref(), Some("41"));
    assert_eq!(
        rt.watch().len(),
        2 + 3 + 1,
        "a, b, three spent coins, a's coin"
    );

    wallet.finalise();
    assert_eq!(wallet.watch().unwrap().len(), 2 + 1);
    side.tip.store(tip_after, Ordering::SeqCst);
    (db_path, rt, wallet, side, pause)
}

/// P6-X50, the verifier's sequence: pause after a growing batch, three
/// spent coins go Final (the wallet's set drops them), resume. The round's
/// scan step (46..=51, the old window) finds a payment to `b` at 48; its
/// mark adds `c` and one coin — a gain of 2 against a loss of 3, so the
/// wallet's set is still the SHORTER one. `c` is paid at 50, above the
/// pause point, and only the grown window holds it. The growth must be
/// seen (membership): the grown set goes to the side, the marker is rolled
/// back to the round's floor, the round's range is scanned again and the
/// payment to `c` is delivered; nothing is owed at the end. Before P6-X50
/// (length test): no growth seen, marker at the tip, no floor, payment
/// never asked for.
#[test]
fn x50_resume_after_final_spends_sees_growth_in_the_scan_step() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Hash160::from_stored([0xA1; 20]);
    let b = Hash160::from_stored([0xB2; 20]);
    let c = Hash160::from_stored([0xC3; 20]);
    let (db_path, mut rt, wallet, side, pause) = paused_then_finalised(
        "x50-step2",
        51,
        vec![(44, a, 1), (48, b, 2), (50, c, 3)],
        vec![a, b, c],
    );

    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    rt.pump(&wallet).expect("a second round");

    let wallet_len = wallet.watch().unwrap().len();
    assert_eq!(wallet_len, 3 + 2, "a, b, c and two coins: shorter than 6");
    let to_c: Vec<_> = side
        .delivered
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, h, ..)| *h == c)
        .cloned()
        .collect();
    assert!(
        !to_c.is_empty(),
        "the payment at 50 to the address only the grown window holds is delivered"
    );
    // What is on disk when it is delivered (P6-X69): the marker stayed at
    // the tip (no rollback, no second scan of the range) and the round's
    // floor (45), below the payment, is stored: a cut here resumes the
    // re-check from the floor, so the payment is still owed and found.
    assert_eq!(
        (to_c[0].2.as_deref(), to_c[0].3.as_deref()),
        (Some("51"), Some("45")),
        "the marker stays at the tip and the floor covers the payment: {to_c:?}"
    );
    assert!(rt.watch().hash160s.contains(&c), "the runtime adopted it");
    assert_eq!(rt.watch().len(), wallet_len, "and dropped the Final coins");
    assert_eq!(marker(&db_path).as_deref(), Some("51"));
    assert_eq!(growth_floor(&db_path), None, "emptied after the rescan");
}

/// P6-X50, the same opening with the growth inside the RE-CHECK: `b` was
/// paid at 42 (the narrow batch 1 missed it), and its mark adds `c` and a
/// coin while the wallet's set is the shorter one. `c` was paid at 43 (in
/// the re-check's range) and at 46 (above the pause point). The re-check
/// must see the growth, run another pass and deliver 43 with the floor
/// still set and the marker unmoved; the scan step then delivers 46 with
/// the grown window. Before P6-X50: one pass, floor cleared, both missed.
#[test]
fn x50_resume_after_final_spends_sees_growth_in_the_recheck() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = Hash160::from_stored([0xA1; 20]);
    let b = Hash160::from_stored([0xB2; 20]);
    let c = Hash160::from_stored([0xC3; 20]);
    let (db_path, mut rt, wallet, side, pause) = paused_then_finalised(
        "x50-recheck",
        TIP,
        vec![(44, a, 1), (42, b, 2), (43, c, 3), (46, c, 4)],
        vec![a, b, c],
    );

    pause.store(false, Ordering::SeqCst);
    rt.pump(&wallet).expect("the resumed round completes");
    rt.pump(&wallet).expect("a second round");

    let to_c: Vec<_> = side
        .delivered
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, h, ..)| *h == c)
        .cloned()
        .collect();
    let at = |height: u64| to_c.iter().find(|(h, ..)| *h == height);
    let in_range = at(43).unwrap_or_else(|| panic!("the payment at 43 is delivered: {to_c:?}"));
    assert_eq!(
        (in_range.2.as_deref(), in_range.3.as_deref()),
        (Some("45"), Some("41")),
        "by the re-check: marker unmoved, floor still set"
    );
    assert!(
        at(46).is_some(),
        "the payment above the pause point is delivered: {to_c:?}"
    );
    assert!(rt.watch().hash160s.contains(&c));
    assert_eq!(marker(&db_path).as_deref(), Some("47"));
    assert_eq!(
        growth_floor(&db_path),
        None,
        "cleared after a pass that gained nothing"
    );
}
