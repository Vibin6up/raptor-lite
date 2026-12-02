//! P3-B4-9 acceptance: `spv_startup` runs the PLAN §5.2 sequence against
//! the process slot without deadlocking and without stalling
//! `Core::snapshot`.
//!
//! Regression shape (pre-fix): `spv_startup` held the process-wide slot
//! mutex through `startup`, while the production `RuntimeWatch::watch`
//! re-enters `with_runtime` for every `watch()` call — the non-reentrant
//! lock deadlocked on the first use and would have blocked the CLI's
//! snapshot poll (`Core::snapshot`) for the whole startup. This test
//! drives `spv_startup` on its own thread (the CLI shape — `LiveNet`
//! blocks a runtime of its own, so it must stay out of the CLI's tokio
//! context) against a fake side and asserts:
//!
//! - it completes within the deadline (a deadlock trips it),
//! - `Core::snapshot` keeps returning while the sequence runs,
//! - the runtime is put back in the slot: a second call is an immediate
//!   no-op `Ok`, and the snapshot reports steady state.
//!
//! No wallet is needed: an empty watch set skips the scan/mempool phases,
//! but `RuntimeWatch::watch` is still called once — exactly the
//! re-entry that deadlocked before the fix.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, PumpRound, PumpScanBatch, ScanBatch, ScanPhase, SpvError,
    SpvEvent, SpvRuntime, SpvSide, WalletWatch,
};
use rl_core::{
    Address, Chain, Params,
    api::{Core, CoreConfig, CoreWarning, Event, SyncPhase, SyncProgress},
    set_spv_side, spv_startup,
};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::{ForkVerdict, ForkVote, PeerForkVote, fold_fork_votes};
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};

/// A trivial side: tip 42 (default; overridable), SML to tip − 8,
/// spork-free, one chainlock at height 40 (default; overridable), live.
/// `headers` sleeps 1.5 s so the snapshot poll below is guaranteed to
/// tick while the sequence runs. `forked_at` (P3-B4-10) is what a side
/// reports after it followed a peer-agreed reorg across a restart —
/// `None` in every pre-existing test. P3-H4 fields: `agreed` (the
/// header-phase exit's agreement flag — `true` by default: an agreed
/// tip) and `peers` (the count `headers` reported, default 3).
/// P3-H7 fields: `scanned` (the scan phase's reported tip, default 42 —
/// identical to the pre-P3-H7 hardcode) and `withheld` (the withheld
/// payments the scan reported, empty by default: no pre-existing test
/// exercises a non-empty list).
#[derive(Clone)]
struct FakeSide {
    headers_calls: Arc<Mutex<u32>>,
    forked_at: Option<u64>,
    tip: u64,
    pow_verified_through: u64,
    /// The tip's hash (`headers()` reports it; defaults keep the pre-P4-A4-F1
    /// constant for every existing test).
    tip_hash: Hash256,
    chainlocked: Option<u64>,
    agreed: bool,
    peers: usize,
    scanned: u64,
    withheld: Vec<(Hash256, u64)>,
    /// P5-FX-017b (Fable 017 D2) knobs — the defaults keep every
    /// pre-existing test on its current path: `sml` fails this many
    /// times before recovering (0 = never; `u32::MAX` = never recovers),
    /// `scan_events` ride the scan phase, `pump_events` every steady
    /// pump.
    sml_failures_left: Arc<AtomicU32>,
    scan_events: Vec<SpvEvent>,
    pump_events: Vec<SpvEvent>,
    /// P5-FX-020c (Fable 020 item 5) hooks — every default keeps the
    /// pre-existing behaviour exactly: scripted `headers()` tips (one
    /// per call; the empty queue falls back to `self.tip`), scripted
    /// scan outages (the next N `scan_batch` calls fail), and a
    /// two-batch split of the scan range (`scan_split`).
    header_tips: Arc<Mutex<VecDeque<u64>>>,
    scan_outages_left: Arc<AtomicI32>,
    scan_split: Option<u64>,
}

impl Default for FakeSide {
    fn default() -> Self {
        Self {
            headers_calls: Arc::new(Mutex::new(0)),
            forked_at: None,
            tip: 42,
            pow_verified_through: 42,
            tip_hash: Hash256::of(&[7u8; 32]),
            chainlocked: Some(40),
            agreed: true,
            peers: 3,
            scanned: 42,
            withheld: Vec::new(),
            sml_failures_left: Arc::new(AtomicU32::new(0)),
            scan_events: Vec::new(),
            pump_events: Vec::new(),
            header_tips: Arc::new(Mutex::new(VecDeque::new())),
            scan_outages_left: Arc::new(AtomicI32::new(0)),
            scan_split: None,
        }
    }
}

impl SpvSide for FakeSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        *self.headers_calls.lock().unwrap() += 1;
        std::thread::sleep(Duration::from_millis(1500));
        // P5-FX-020c: scripted store tips — a restart advances the
        // store, so each call pops the next announced tip (the default
        // empty queue keeps `self.tip` exactly as before).
        let tip = self
            .header_tips
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(self.tip);
        Ok(HeaderPhase {
            tip,
            hash: self.tip_hash,
            pow_verified_through: tip.min(self.pow_verified_through),
            forked_at: self.forked_at,
            peers: self.peers,
            agreed: self.agreed,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        // P5-FX-017b knob: scripted outage (0 = never fails, the default).
        if self.sml_failures_left.fetch_sub(1, Ordering::Relaxed) > 0 {
            return Err(SpvError::Phase {
                phase: "sml",
                message: "scripted SML outage (P5-FX-017b)".to_owned(),
            });
        }
        Ok(tip - 8)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: self.chainlocked,
            live: self.chainlocked.is_some(),
        })
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.scanned,
            events: self.scan_events.clone(),
            withheld: self.withheld.clone(),
        })
    }

    // P5-FX-020c (Fable 020 item 5): scripted batch shape. The defaults
    // (`scan_split: None`, `scan_outages_left: 0`) delegate to `scan`
    // — one batch, exactly the trait default's behaviour. A split
    // gives two real batches (so per-batch progress and the two-batch
    // ETA rate are exercised); an outage fails the first call(s).
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        if self.scan_outages_left.fetch_sub(1, Ordering::Relaxed) > 0 {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "scripted scan outage (P5-FX-020c)".to_owned(),
            });
        }
        if let Some(split) = self.scan_split
            && start <= split
        {
            return Ok(ScanBatch {
                scanned: split,
                events: Vec::new(),
                withheld: Vec::new(),
                done: false,
            });
        }
        let ph = self.scan(watch, start)?;
        Ok(ScanBatch {
            scanned: ph.scanned,
            events: ph.events,
            withheld: ph.withheld,
            done: true,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase {
            events: Vec::<SpvEvent>::new(),
        })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        self.pump_events.clone()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// Fresh temp data dir for this process (never reused across runs).
fn data_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-core-spv-startup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn spv_startup_reaches_steady_without_deadlocking_or_stalling_snapshots() {
    let dir = data_dir();
    let core: Arc<Core> = Arc::new(
        Core::start(CoreConfig {
            data_dir: dir,
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        })
        .expect("core starts on a fresh data dir"),
    );
    let side = FakeSide::default();
    set_spv_side(Arc::new(side.clone())).expect("spv side wires");

    // Snapshot poll (the CLI loop shape) on its own thread: it must keep
    // returning while the sequence runs (pre-fix the slot lock was held
    // through `startup`, so a poll would sit behind the startup's own
    // re-entry deadlock).
    let poll_stop = Arc::new(AtomicBool::new(false));
    let poll_count = Arc::new(AtomicU32::new(0));
    let (poll_core, poll_count_t, poll_stop_t) =
        (Arc::clone(&core), poll_count.clone(), poll_stop.clone());
    let poller = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !poll_stop_t.load(Ordering::SeqCst) && Instant::now() < deadline {
            poll_core.snapshot();
            poll_count_t.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    // The startup driver on its own thread; the main thread waits on the
    // channel with a deadline so a deadlock fails the test instead of
    // hanging the suite.
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let driver = std::thread::spawn(move || {
        let res = spv_startup();
        let _ = tx.send(res.map_err(|e| e.to_string()));
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            panic!("spv_startup failed: {e}");
        }
        Err(_) => {
            panic!("spv_startup did not finish in 30 s — slot-lock deadlock regression?");
        }
    }
    driver.join().expect("the startup driver thread ends");
    assert_eq!(
        *side.headers_calls.lock().unwrap(),
        1,
        "the headers phase ran exactly once"
    );

    // The runtime is back in the slot: a second call is a no-op (already
    // started), and the snapshot reports steady state. P6-V42 (finding 070
    // item 6): counted, not timed: the sequence's headers phase still ran
    // exactly once (a rerun calls it again); the call's time is printed.
    let fast = Instant::now();
    spv_startup().expect("second spv_startup is a no-op Ok");
    eprintln!("second spv_startup took {:?}", fast.elapsed());
    assert_eq!(
        *side.headers_calls.lock().unwrap(),
        1,
        "the second call must not rerun the sequence"
    );

    poll_stop.store(true, Ordering::SeqCst);
    poller.join().expect("the poller thread ends");
    assert!(
        poll_count.load(Ordering::SeqCst) > 1,
        "the snapshot poll must tick while startup runs"
    );
    let snap = core.snapshot();
    assert_eq!(
        snap.sync.phase,
        SyncPhase::SteadyState,
        "steady state after startup: {snap:?}"
    );
    assert_eq!(snap.sync.height, 42);
    // Startup must publish the tip itself (P3-B4-9): the side reports
    // phases, not `SpvEvent::Tip`, so without this emission the snapshot's
    // tip fields would sit at their zero defaults for the whole run.
    assert_eq!(snap.tip_height, 42);
    assert_eq!(snap.tip_hash, Hash256::of(&[7u8; 32]));
    assert!(
        !snap.tip_chainlocked,
        "chainlock is at 40, the tip is at 42"
    );

    // Last handle in: consume it for the async shutdown.
    let core = match Arc::try_unwrap(core) {
        Ok(c) => c,
        Err(_) => panic!("the poller still holds a handle after join"),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.shutdown());
}

// ---------------------------------------------------------------------------
// P3-B4-10: fork-vote folding + reorg across restarts (fake side)
// ---------------------------------------------------------------------------

/// A wallet with no addresses: the scan phase is skipped (a warning) and
/// startup runs headers → SML → sporks → chainlock → mempool.
#[derive(Clone)]
struct EmptyWallet;

impl WalletWatch for EmptyWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet::default())
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
}

/// A one-address wallet: its non-empty watch set makes the scan phase
/// run (P3-H7's resume-point test needs a real scan pass, not the
/// empty-watch skip).
#[derive(Clone)]
struct WatchedWallet(Hash160);

impl WalletWatch for WatchedWallet {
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

fn p2pkh_script(h: &Hash160) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// A synthetic payment paying 1 RTM to the P2PKH `payee`; `tag` keeps the
/// prev-out txid distinct.
fn pay_tx(payee: &Hash160, tag: u8) -> RawTx {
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
            value: 100_000_000,
            script: p2pkh_script(payee),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A [`ForkVote`] helper for the F18 fold tests below.
fn fv(v: PeerForkVote, subnet: u64, height: u64) -> ForkVote {
    ForkVote {
        vote: v,
        subnet,
        peer_height: height,
    }
}

#[test]
fn fold_fork_votes_disagreement_keeps_our_chain() {
    // One fork voter plus one extending peer: the quorum ("at least 2
    // /16s above the last verified ChainLock") is unmet — keep ours.
    let v = fold_fork_votes(
        &[
            fv(PeerForkVote::Fork(5), 0x0a00, 100),
            fv(PeerForkVote::Extends, 0x1400, 101),
        ],
        None,
        Chain::Mainnet,
    );
    assert!(matches!(v, ForkVerdict::Refused(_)), "{v:?}");
    // Two fork votes at different heights, one serving peer each: the
    // most-work fork (the 3-fork's peer announces the higher tip) fails
    // its own quorum — keep ours.
    let v = fold_fork_votes(
        &[
            fv(PeerForkVote::Fork(5), 0x0a00, 90),
            fv(PeerForkVote::Fork(3), 0x1400, 91),
        ],
        None,
        Chain::Mainnet,
    );
    assert!(matches!(v, ForkVerdict::Refused(_)), "{v:?}");
    // A lone fork vote (the other probe failed): "at least 2" unmet.
    let v = fold_fork_votes(
        &[
            fv(PeerForkVote::Fork(5), 0x0a00, 100),
            fv(PeerForkVote::Unknown, 0x1400, 0),
        ],
        None,
        Chain::Mainnet,
    );
    assert!(matches!(v, ForkVerdict::Refused(_)), "{v:?}");
    // Work-majority quorum met: two peers in DIFFERENT /16s serve the
    // fork (failed probes cast no vote against it) — follow.
    assert_eq!(
        fold_fork_votes(
            &[
                fv(PeerForkVote::Fork(5), 0x0a00, 100),
                fv(PeerForkVote::Fork(5), 0x1400, 101),
                fv(PeerForkVote::Unknown, 0x1e00, 0)
            ],
            None,
            Chain::Mainnet
        ),
        ForkVerdict::Follow(5)
    );
    // …but two peers in the SAME /16 are one /16 on mainnet.
    assert!(
        matches!(
            fold_fork_votes(
                &[
                    fv(PeerForkVote::Fork(5), 0x0a00, 100),
                    fv(PeerForkVote::Fork(5), 0x0a00, 101)
                ],
                None,
                Chain::Mainnet
            ),
            ForkVerdict::Refused(_)
        ),
        "same /16 twice is one /16"
    );
    // No fork reported — none.
    assert_eq!(
        fold_fork_votes(
            &[
                fv(PeerForkVote::Extends, 0x0a00, 100),
                fv(PeerForkVote::Extends, 0x1400, 101),
                fv(PeerForkVote::Unknown, 0x1e00, 0)
            ],
            None,
            Chain::Mainnet
        ),
        ForkVerdict::None
    );
}

#[test]
fn fold_fork_votes_never_past_a_chainlock() {
    // A quorate fork BELOW the stored ChainLock height is refused —
    // nothing below a ChainLock ever reorgs.
    let v = fold_fork_votes(
        &[
            fv(PeerForkVote::Fork(5), 0x0a00, 100),
            fv(PeerForkVote::Fork(5), 0x1400, 101),
        ],
        Some(8),
        Chain::Mainnet,
    );
    assert!(matches!(v, ForkVerdict::Refused(_)), "{v:?}");
    // A fork AT the ChainLock height keeps the locked block — allowed.
    assert_eq!(
        fold_fork_votes(
            &[
                fv(PeerForkVote::Fork(8), 0x0a00, 100),
                fv(PeerForkVote::Fork(8), 0x1400, 101)
            ],
            Some(8),
            Chain::Mainnet
        ),
        ForkVerdict::Follow(8)
    );
    // Above the ChainLock — follow.
    assert_eq!(
        fold_fork_votes(
            &[
                fv(PeerForkVote::Fork(9), 0x0a00, 100),
                fv(PeerForkVote::Fork(9), 0x1400, 101)
            ],
            Some(8),
            Chain::Mainnet
        ),
        ForkVerdict::Follow(9)
    );
}

#[test]
fn startup_follows_a_forked_side_rolling_the_ledger_back() {
    // A fresh wallet whose previous process had scanned to 41 and holds a
    // mined tx at height 41 — the shape of a restart after the node
    // invalidated blocks 31..=41 (fork at 30).
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-b410-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("wallet.sqlite");
    let ledger_path = dir.join("ledger.sqlite");
    Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    let db = rl_store::WalletDb::create(&db_path).unwrap();
    db.settings_set("scanned_height", "41").unwrap();
    drop(db);

    let payee = Hash160::from_stored([0x11; 20]);
    let ledger = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    let tx = pay_tx(&payee, 0xAA);
    {
        let mut l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        let addr = Address::p2pkh(payee).display(&Params::REGTEST);
        l.db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address)\
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr],
            )
            .unwrap();
        l.apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height: 41,
            block_hash: Hash256::of(&[0xBB; 32]),
        })
        .unwrap();
    }
    let txid = tx.txid();

    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(FakeSide {
            forked_at: Some(30),
            ..Default::default()
        }),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    rt.startup(&EmptyWallet).unwrap();

    // The rolled-back row is Pending again (was Mined at 41).
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(l.status_of(&txid).unwrap().unwrap(), TxStatus::Pending);

    // The scan resume point is capped at the fork: scanned_height 41 → 30,
    // so the Scan phase resumes at 31 and re-scans the invalidated range.
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("30")
    );

    // The rollback (TxChanged) was emitted BEFORE the tip arrived.
    let mut seen_rolled = false;
    let mut got_tip = false;
    while let Ok(ev) = ev_rx.try_recv() {
        match &ev {
            Event::TxChanged(s) => {
                assert!(seen_rolled || !got_tip, "TxChanged after the Tip");
                seen_rolled = true;
                use rl_core::api::TxStatus as ApiTxStatus;
                // Ledger Pending → api Unconfirmed (P3-B4-10 rollback).
                assert_eq!(s.status, ApiTxStatus::Unconfirmed);
            }
            Event::Tip { height, .. } => {
                got_tip = true;
                assert_eq!(*height, 42);
            }
            _ => {}
        }
    }
    assert!(seen_rolled, "no TxChanged for the rolled-back tx");
    assert!(got_tip, "no Tip after the reorg");
}

// ---------------------------------------------------------------------------
// P3-H4 (Fable F16): an unagreed tip must not advance Final by depth
// ---------------------------------------------------------------------------

/// P3-H4 setup: a fresh wallet holding a tx mined at height 10, then
/// `startup` against a side reporting the UNAGREED tip — height 15
/// (the row sits at exactly depth 6), PoW frontier audited to 15, one
/// peer handshaked, `agreed: false` (the mainnet no-progress exit's
/// shape). `chainlocked` pins the ChainLock pin (none or at the row's
/// height). Returns the ledger path, the events emitted, and the mined
/// tx's txid.
fn unagreed_run(tag: &str, chainlocked: Option<u64>) -> (PathBuf, Vec<Event>, Txid) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-p3h4-{tag}-{ts}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ledger_path = dir.join("ledger.sqlite");
    Ledger::create(&ledger_path, Params::REGTEST).unwrap();

    let payee = Hash160::from_stored([0x22; 20]);
    let tx = pay_tx(&payee, 0x42);
    {
        let mut l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        let addr = Address::p2pkh(payee).display(&Params::REGTEST);
        l.db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address)\
                 VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr],
            )
            .unwrap();
        l.apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height: 10,
            block_hash: Hash256::of(&[0xCC; 32]),
        })
        .unwrap();
    }
    let txid = tx.txid();

    let side = FakeSide {
        tip: 15,
        pow_verified_through: 15,
        chainlocked,
        agreed: false,
        peers: 1,
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(&ledger_path, Params::REGTEST).unwrap()),
    );
    rt.startup(&EmptyWallet).unwrap();

    let mut events = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        events.push(ev);
    }
    (ledger_path, events, txid)
}

/// P3-H4 (Fable F16): a `!agreed` tip at depth 6 leaves the row
/// Confirmed. The run's audit verified the PoW frontier to the tip
/// (15 covers the row's 6th confirmation), but no peers agreed on the
/// tip — startup passes the ledger the `pow_verified_through` it already
/// held (0: a fresh wallet), not the new one. Without the gate the row
/// would go Final; with it, it stays Confirmed until an agreed tip
/// arrives.
#[test]
fn unagreed_tip_at_depth_six_leaves_the_row_confirmed() {
    let (ledger_path, events, txid) = unagreed_run("conf", None);

    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&txid).unwrap().unwrap(),
        TxStatus::Confirmed,
        "an unagreed tip must not finalize by depth"
    );

    // And the pause was announced, with the peer count.
    let warned = events.iter().any(|ev| match ev {
        Event::Warning(CoreWarning::Message(m)) => {
            m.contains("tip not confirmed by peer agreement (1 peer)")
                && m.contains("Final by depth paused")
        }
        _ => false,
    });
    assert!(
        warned,
        "no unagreed-tip warning in the emitted events: {events:?}"
    );
}

/// P3-H4 companion: the gate pauses Final by depth ONLY — a ChainLock
/// at the row's height still finalizes it under an unagreed tip (the
/// pin path is unchanged; over-gating that would break live-mode
/// wallets).
#[test]
fn unagreed_tip_still_finalizes_through_a_chainlock() {
    let (ledger_path, _, txid) = unagreed_run("cl", Some(10));

    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&txid).unwrap().unwrap(),
        TxStatus::Final,
        "a ChainLock at the row's height finalizes it even under an unagreed tip"
    );
}

/// P3-H7 (Fable F20): a payment both peers withheld is not forgotten.
/// The side reports it in `ScanPhase.withheld`; startup persists the
/// resume point BELOW the withheld height (so the next `scan_start` —
/// `scanned_height + 1` — starts at the payment's height and re-asks
/// it) instead of the reported tip, and names the payment with exactly
/// one warning.
#[test]
fn startup_withheld_payment_caps_the_persisted_resume_point() {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-p3h7-{ts}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("wallet.sqlite");
    let ledger_path = dir.join("ledger.sqlite");
    let db = rl_store::WalletDb::create(&db_path).unwrap();
    drop(db);
    let ledger = Ledger::create(&ledger_path, Params::REGTEST).unwrap();

    let payee = Hash160::from_stored([0x22; 20]);
    let withheld_txid = Hash256::of(&[0x77; 32]);
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(FakeSide {
            scanned: 42,
            withheld: vec![(withheld_txid, 37)],
            ..Default::default()
        }),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    rt.startup(&WatchedWallet(payee)).unwrap();

    // The side scanned to 42, but the payment withheld at 37 caps the
    // persisted resume point at 36 — the next `scan_start` is 37, so
    // the range that held the payment is re-asked.
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("36"),
        "the resume point caps below the withheld height, not the tip"
    );

    // Exactly one warning names the withheld payment.
    let mut warned = 0;
    while let Ok(ev) = ev_rx.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = &ev {
            assert!(
                m.contains(&format!("payment {withheld_txid} at height 37"))
                    && m.contains("was withheld by peers"),
                "the warning names the payment: {m}"
            );
            warned += 1;
        }
    }
    assert_eq!(warned, 1, "exactly one warning per withheld txid");
}

// ---------------------------------------------------------------------------
// P4-A4-F1: a same-chain tip is never a reorg — plain `sync` keeps the ledger
// ---------------------------------------------------------------------------

use rl_primitives::block::{BlockHash, BlockHeader};
use rl_spv::store::Store;

/// Synthetic header (A4-2's shape): the nonce drives both the merkle root
/// and the nonce field, so distinct nonces give distinct hashes; the prev
/// link is what the store verifies.
fn synth_header(prev: BlockHash, nonce: u64) -> BlockHeader {
    BlockHeader {
        version: 4,
        prev_block: prev,
        merkle_root: Hash256::of(&nonce.to_le_bytes()),
        time: 1_700_000_000,
        bits: 0x2000_1fff,
        nonce: (nonce % 0x100_000_000) as u32,
    }
}

/// Append `n` headers linked from `from` (nonces from `start_nonce`);
/// returns their hashes.
fn build_chain(store: &mut Store, from: BlockHash, n: usize, start_nonce: u64) -> Vec<BlockHash> {
    let mut hs = Vec::with_capacity(n);
    let mut cur = from;
    for i in 0..n {
        let h = synth_header(cur, start_nonce.wrapping_add(i as u64));
        store.append(&h).expect("append links");
        hs.push(h.hash());
        cur = h.hash();
    }
    hs
}

/// P4-A4-F1 scenario: a header store holding blocks 0..=42 (base record 0),
/// a wallet whose PREVIOUS process scanned to 42 and holds a payment mined
/// at 41, and block 42's hash (the current tip). Returns the data dir, the
/// header-store dir, the tip hash, the mined payment's txid, and the ledger
/// path.
fn a4f1_setup(tag: &str) -> (PathBuf, PathBuf, BlockHash, Txid, PathBuf) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-a4f1-{tag}-{ts}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chain_dir = dir.join("headers");
    std::fs::create_dir_all(&chain_dir).unwrap();
    let tip_hash = {
        let mut store = Store::open_cold(&chain_dir, 0).expect("store opens cold");
        let hs = build_chain(&mut store, BlockHash::ZERO, 43, 100);
        store.close().expect("chain flushes");
        *hs.last().expect("43 blocks built")
    };

    let ledger_path = dir.join("ledger.sqlite");
    Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    let db_path = dir.join("wallet.sqlite");
    {
        let db = rl_store::WalletDb::create(&db_path).unwrap();
        db.settings_set("scanned_height", "42").unwrap();
    }

    let payee = Hash160::from_stored([0x51; 20]);
    let tx = pay_tx(&payee, 0x51);
    {
        let mut l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        let addr = Address::p2pkh(payee).display(&Params::REGTEST);
        l.db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr],
            )
            .unwrap();
        l.apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height: 41,
            block_hash: Hash256::of(&[0x51; 32]),
        })
        .unwrap();
    }
    let txid = tx.txid();
    (dir, chain_dir, tip_hash, txid, ledger_path)
}

/// Start the P4-A4-F1 scenario: a fresh process (a fresh runtime with the
/// persisted wallet attached) runs the startup sequence at tip 42 — the
/// side reports the same tip the previous process left. Returns the
/// runtime, the event receiver (startup events drained), the chain dir,
/// the ledger path, the wallet-db path, and the payment's txid.
fn a4f1_started(
    tag: &str,
) -> (
    SpvRuntime,
    tokio::sync::broadcast::Receiver<Event>,
    PathBuf,
    PathBuf,
    PathBuf,
    Txid,
) {
    let (dir, chain_dir, tip_hash, txid, ledger_path) = a4f1_setup(tag);
    let db_path = dir.join("wallet.sqlite");
    let side = Arc::new(FakeSide {
        tip: 42,
        pow_verified_through: 42,
        tip_hash,
        ..Default::default()
    });
    let (ev_tx, ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(&ledger_path, Params::REGTEST).unwrap()),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(chain_dir.clone());
    rt.startup(&EmptyWallet).unwrap();
    let mut rx = ev_rx;
    while let Ok(_ev) = rx.try_recv() {}
    (rt, rx, chain_dir, ledger_path, db_path, txid)
}

/// Assert the no-reorg invariants after a pump round: the confirmed row
/// stayed Confirmed, the persisted scan resume point is uncapped, and no
/// `TxChanged` was emitted (the reorg path is the only thing that rolls a
/// row back through an event).
fn a4f1_assert_no_reorg(
    ev_rx: &mut tokio::sync::broadcast::Receiver<Event>,
    ledger_path: &Path,
    db_path: &Path,
    txid: &Txid,
    scanned: &str,
) {
    let mut rolled = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, Event::TxChanged(_)) {
            rolled = true;
        }
    }
    assert!(!rolled, "a same-chain tip must not roll any row back");
    let l = Ledger::open(ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(txid).unwrap().unwrap(),
        TxStatus::Confirmed,
        "the confirmed row survives the plain sync"
    );
    drop(l);
    let db = rl_store::WalletDb::open(db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some(scanned),
        "no reorg → the scan resume point is not capped"
    );
}

/// P4-A4-F1: after startup (which applies its tip through `apply_ledger`
/// directly, NOT the `Tip` arm), the next plain-sync rounds must not roll
/// the ledger back: neither the extension the walk places on the
/// startup-filled window, nor the same-tip the pump re-emits. Pre-fix the
/// empty `tip_window` made `ancestry_fork` fall through to the store's
/// base — a reorg at 0 on the first pump round: every confirmed row back
/// to Pending, `scanned_height` capped at 0 (the e2e_assets repro).
#[test]
fn plain_sync_keeps_the_started_up_ledger() {
    let (mut rt, mut ev_rx, chain_dir, ledger_path, db_path, txid) = a4f1_started("sync");

    // Restart shape: the row at 41 is Confirmed, the resume point is 42,
    // the tip is 42.
    a4f1_assert_no_reorg(&mut ev_rx, &ledger_path, &db_path, &txid, "42");

    // Plain sync round 1: one block (43) was mined since the last sync —
    // a plain EXTENSION. The ancestry walk must meet the stored chain's
    // ancestry at 42 through the window startup filled, and must not fall
    // through to the store's base. (Remove the startup rebuild AND the
    // empty-window guard and this round reorgs at 0 — the next assertion
    // below turns red.)
    let h43 = {
        let mut store = Store::open(&chain_dir).expect("store reopens");
        let hs = build_chain(&mut store, rt.tip().hash, 1, 900);
        store.close().expect("extension flushes");
        hs[0]
    };
    rt.on_event(SpvEvent::Tip {
        height: 43,
        hash: h43,
        pow_verified_through: 43,
        chainlocked_height: Some(40),
        agreed: true,
    })
    .expect("the extension tip applies");
    assert_eq!(rt.tip().height, 43, "the tip extended");
    a4f1_assert_no_reorg(&mut ev_rx, &ledger_path, &db_path, &txid, "42");

    // Plain sync round 2: the tip is unchanged — the steady pump re-emits
    // it. A tip whose (height, hash) equals ours is the same chain: never
    // a reorg, no walk at all.
    rt.on_event(SpvEvent::Tip {
        height: 43,
        hash: h43,
        pow_verified_through: 43,
        chainlocked_height: Some(40),
        agreed: true,
    })
    .expect("the same-tip event applies");
    a4f1_assert_no_reorg(&mut ev_rx, &ledger_path, &db_path, &txid, "42");
}

/// P4-A4-F1: a same-tip event that carries a CATCHED-UP ChainLock (higher
/// `chainlocked_height`, same height/hash) updates the lock pin — in the
/// ledger's chain context and in the tip — without reorging.
#[test]
fn same_tip_with_a_newer_chainlock_updates_the_lock_without_reorging() {
    let (mut rt, mut ev_rx, _chain_dir, ledger_path, db_path, txid) = a4f1_started("cl");

    // Startup pinned the lock at 40 (the side's default).
    assert_eq!(
        rt.tip().chainlocked_height,
        Some(40),
        "the startup pin is at 40"
    );
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.chain().chainlocked_height,
        Some(40),
        "the ledger context holds the 40 pin"
    );
    drop(l);

    // The pump's next tip: same height and hash, the quorum caught up to
    // the tip.
    rt.on_event(SpvEvent::Tip {
        height: 42,
        hash: rt.tip().hash,
        pow_verified_through: 42,
        chainlocked_height: Some(42),
        agreed: true,
    })
    .expect("the tip with the newer chainlock applies");
    assert_eq!(
        rt.tip().chainlocked_height,
        Some(42),
        "the lock pin advanced to the tip"
    );
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.chain().chainlocked_height,
        Some(42),
        "the ledger context advanced with it"
    );
    drop(l);
    // P5-A3-F1: a tip may now emit `TxChanged` for a row it flips
    // Confirmed → Final — this catch-up lock does exactly that (the test
    // below says so too). Only a ROLL-BACK — a row back at
    // `Unconfirmed`, the reorg's signature — fails this test.
    let mut rolled = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(&ev, Event::TxChanged(s) if s.status == rl_core::api::TxStatus::Unconfirmed) {
            rolled = true;
        }
    }
    assert!(!rolled, "a same-tip event must not roll any row back");
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_ne!(
        l.status_of(&txid).unwrap().unwrap(),
        TxStatus::Pending,
        "the confirmed row is not rolled back (it may go Final: the catch-up \
         lock covers it)"
    );
    drop(l);
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("42"),
        "no reorg → the scan resume point is not capped"
    );
}

// ---------------------------------------------------------------------------
// P4-A4-F2: a fork found mid-round is rescanned in the same round
// ---------------------------------------------------------------------------

/// A scripted side emulating `LiveSide`'s three-step pump: step 1
/// delivers the canned events (a fork round reports `Reorg` before
/// `Tip`, P3-B4-10 order), step 2 scans from the persisted resume point
/// (`resume + 1`), step 3 is an empty mempool step. `scan` counts every
/// call — the runtime's mid-round rescan (P4-A4-F2) shows up there too,
/// so a no-fork round can assert "scans exactly once". Branch txs are
/// reported only once the side has found the fork (before it, the old
/// chain still holds the tip).
#[derive(Clone)]
struct ForkSide {
    /// The tip `headers()` reports during startup (the old chain's tip).
    old_tip: u64,
    old_tip_hash: Hash256,
    /// Step 1's events, as `pump` delivers them: a fork round is
    /// `Reorg` + `Tip`; a no-fork round is `Tip` only.
    step1: Vec<SpvEvent>,
    /// Wallet txs the new branch carries: (tx, height, confirming block
    /// hash).
    branch_txs: Vec<(RawTx, u64, Hash256)>,
    /// The scan target once the fork is known: the new tip's height.
    new_tip: u64,
    /// The scan resume point step 2 starts from (the persisted
    /// `scanned_height` the fork invalidates).
    resume: u64,
    /// Every scan call — step 2's own included; the runtime's rescan is
    /// one on top.
    scan_calls: Arc<AtomicU32>,
    /// The last scan's start height (the rescan must leave `fork + 1`).
    last_start: Arc<Mutex<Option<u64>>>,
    /// Set when `pump` runs step 1 — from then on `scan` reports the
    /// branch txs (the old chain held the tip until the fork).
    forked: Arc<AtomicBool>,
}

impl SpvSide for ForkSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.old_tip,
            hash: self.old_tip_hash,
            pow_verified_through: self.old_tip,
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

    fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_start.lock().unwrap() = Some(start);
        let forked = self.forked.load(Ordering::SeqCst);
        let events = self
            .branch_txs
            .iter()
            .filter(|(_, h, _)| forked && *h >= start && *h <= self.new_tip)
            .map(|(tx, h, bh)| {
                let __x162 = tx.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: *h,
                    block_hash: *bh,
                }
            })
            .collect();
        let scanned = if forked { self.new_tip } else { self.old_tip };
        Ok(ScanPhase {
            scanned,
            events,
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        // Step 1: the header-phase events (a fork round reports `Reorg`
        // before `Tip`).
        self.forked.store(true, Ordering::SeqCst);
        let mut events = self.step1.clone();
        // Step 2: scan from the persisted resume point — in a fork round
        // that is the PRE-CAP point: the runtime only learns about the
        // fork when this call returns, so the range above the fork the
        // scan skipped is P4-A4-F2's gap.
        if let Ok(ph) = self.scan(&WatchSet::default(), self.resume.saturating_add(1)) {
            events.extend(ph.events);
        }
        // Step 3: the empty mempool step.
        events
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// P4-A4-F2 scenario: a header store holding blocks 0..=42 (base record
/// 0), a wallet whose PREVIOUS process scanned to 42 and holds a payment
/// mined at 41, plus the block hashes 40 (the fork point) and 42 (the
/// current tip). Returns the data dir, the header-store dir, h40, h42,
/// the mined payment's txid, the ledger path, the wallet-db path, and
/// the old-chain payee.
fn a4f2_setup(
    tag: &str,
) -> (
    PathBuf,
    PathBuf,
    Hash256,
    Hash256,
    Txid,
    PathBuf,
    PathBuf,
    Hash160,
) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-a4f2-{tag}-{ts}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chain_dir = dir.join("headers");
    std::fs::create_dir_all(&chain_dir).unwrap();
    let (h40, h42) = {
        let mut store = Store::open_cold(&chain_dir, 0).expect("store opens cold");
        let hs = build_chain(&mut store, BlockHash::ZERO, 43, 100);
        store.close().expect("chain flushes");
        (hs[40], hs[42])
    };

    let ledger_path = dir.join("ledger.sqlite");
    Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    let db_path = dir.join("wallet.sqlite");
    {
        let db = rl_store::WalletDb::create(&db_path).unwrap();
        db.settings_set("scanned_height", "42").unwrap();
    }

    let payee = Hash160::from_stored([0x51; 20]);
    let tx = pay_tx(&payee, 0x51);
    {
        let mut l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        let addr = Address::p2pkh(payee).display(&Params::REGTEST);
        l.db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr],
            )
            .unwrap();
        l.apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height: 41,
            block_hash: Hash256::of(&[0x51; 32]),
        })
        .unwrap();
    }
    let txid = tx.txid();
    (dir, chain_dir, h40, h42, txid, ledger_path, db_path, payee)
}

/// P4-A4-F2: the side finds a real fork in the pump's step 1 and the new
/// branch carries a wallet tx at a height the side's own scan step (step
/// 2) never visits — it left from the pre-cap point before the runtime
/// saw the `Reorg` and capped the resume point. The runtime must run the
/// scan step once more from the capped frontier in the SAME round: a
/// plain `sync` (startup + one pump) has no next round to pick the range
/// up, while `--follow` would heal on the next 5 s tick.
#[test]
fn fork_found_mid_round_is_rescanned_in_the_same_round() {
    let (_dir, chain_dir, h40, h42, a_txid, ledger_path, db_path, _payee_a) = a4f2_setup("fork");

    // The side's step 1 will follow the fork: the old tail truncates
    // below 41 and the new branch runs 41..=44. Precompute its hashes so
    // the side can be built before the store switches — the switch
    // happens AFTER startup, the real sequence (a started process finds
    // the fork in its next pump).
    let (n42, n44) = {
        let mut cur = h40;
        let mut hs = Vec::new();
        for i in 0..4u64 {
            let h = synth_header(cur, 900 + i);
            hs.push(h.hash());
            cur = h.hash();
        }
        (hs[1], hs[3])
    };

    // Wallet tx B rides the new branch at 42 — inside (40, 42], the
    // range above the fork the pre-cap scan never sees.
    let payee_b = Hash160::from_stored([0x52; 20]);
    let b_tx = pay_tx(&payee_b, 0x52);
    let b_txid = b_tx.txid();
    {
        let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        let addr = Address::p2pkh(payee_b).display(&Params::REGTEST);
        l.db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr],
            )
            .unwrap();
    }

    let side = Arc::new(ForkSide {
        old_tip: 42,
        old_tip_hash: h42,
        step1: vec![
            SpvEvent::Reorg { fork_height: 40 },
            SpvEvent::Tip {
                height: 44,
                hash: n44,
                pow_verified_through: 44,
                chainlocked_height: Some(40),
                agreed: true,
            },
        ],
        branch_txs: vec![(b_tx, 42, n42)],
        new_tip: 44,
        resume: 42,
        scan_calls: Arc::new(AtomicU32::new(0)),
        last_start: Arc::new(Mutex::new(None)),
        forked: Arc::new(AtomicBool::new(false)),
    });
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(&ledger_path, Params::REGTEST).unwrap()),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(chain_dir.clone());
    rt.startup(&WatchedWallet(payee_b))
        .expect("startup reaches steady state");
    while let Ok(_ev) = ev_rx.try_recv() {} // startup noise
    side.scan_calls.store(0, Ordering::SeqCst); // count the round's scans only

    // The side's step 1 follows the fork (what `net.headers()` does
    // inside `LiveSide::pump`): truncate the old tail, append the branch.
    // Then ONE round.
    {
        let mut store = Store::open(&chain_dir).expect("store reopens");
        store.truncate_below(41).expect("the old tail truncates");
        let hs = build_chain(&mut store, h40, 4, 900);
        assert_eq!(hs[1], n42, "the branch matches the precomputed hashes");
        assert_eq!(hs[3], n44, "the branch tip matches the precomputed hash");
        store.close().expect("the branch flushes");
    }
    rt.pump(&WatchedWallet(payee_b))
        .expect("the fork round completes");

    // The scan step ran three times: the side's own step 2 (from the
    // pre-cap point 43 — blind to the branch range), the runtime's rescan
    // from the capped frontier 41, and the re-check of that range for the
    // coin it booked (P6-X98: its floor is stored before the booking; a
    // wallet that watches its coins got that re-check at the round's end
    // already). Dropping the rescan fails this and the booking below (the
    // card's mutation).
    assert_eq!(
        side.scan_calls.load(Ordering::SeqCst),
        3,
        "one round converges: the fork range is rescanned in the same round"
    );
    assert_eq!(
        *side.last_start.lock().unwrap(),
        Some(41),
        "the rescan leaves the capped frontier (fork + 1)"
    );

    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&b_txid).unwrap(),
        Some(TxStatus::Confirmed),
        "the branch tx is booked from the new branch after ONE round"
    );
    assert_eq!(
        l.status_of(&a_txid).unwrap(),
        Some(TxStatus::Pending),
        "the orphaned row rolls back to Pending"
    );
    drop(l);
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("44"),
        "the resume point reaches the new tip"
    );
    assert_eq!(rt.tip().height, 44, "the tip is the new branch's");
}

/// P4-A4-F2 guard: a round with no fork must not trigger the rescan —
/// the scan step runs exactly once (the side's own step 2), no row rolls
/// back, and the confirmed payment survives the extension.
#[test]
fn a_round_with_no_fork_scans_exactly_once() {
    let (_dir, chain_dir, _h40, h42, a_txid, ledger_path, db_path, payee_a) = a4f2_setup("nofork");

    // An ordinary extension: block 43 on top of the stored tip
    // (precomputed; the store catches up after startup, like F1's
    // extension round).
    let h43 = synth_header(h42, 900).hash();

    let side = Arc::new(ForkSide {
        old_tip: 42,
        old_tip_hash: h42,
        step1: vec![SpvEvent::Tip {
            height: 43,
            hash: h43,
            pow_verified_through: 43,
            chainlocked_height: Some(40),
            agreed: true,
        }],
        branch_txs: Vec::new(),
        new_tip: 43,
        resume: 42,
        scan_calls: Arc::new(AtomicU32::new(0)),
        last_start: Arc::new(Mutex::new(None)),
        forked: Arc::new(AtomicBool::new(false)),
    });
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(&ledger_path, Params::REGTEST).unwrap()),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(chain_dir.clone());
    rt.startup(&WatchedWallet(payee_a))
        .expect("startup reaches steady state");
    while let Ok(_ev) = ev_rx.try_recv() {} // startup noise
    side.scan_calls.store(0, Ordering::SeqCst);

    {
        let mut store = Store::open(&chain_dir).expect("store reopens");
        let hs = build_chain(&mut store, h42, 1, 900);
        assert_eq!(hs[0], h43, "the extension matches the precomputed hash");
        store.close().expect("the extension flushes");
    }
    rt.pump(&WatchedWallet(payee_a))
        .expect("the extension round completes");

    assert_eq!(
        side.scan_calls.load(Ordering::SeqCst),
        1,
        "a no-fork round scans exactly once — the rescan is fork-gated"
    );
    let mut rolled = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, Event::TxChanged(_)) {
            rolled = true;
        }
    }
    assert!(!rolled, "an extension must not roll any row back");
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&a_txid).unwrap(),
        Some(TxStatus::Confirmed),
        "the confirmed row survives the extension"
    );
}

// ---------------------------------------------------------------------------
// P4F-13 (Fable F017): a steady round grows the watch set and rescans the
// round's range until the window stops growing
// ---------------------------------------------------------------------------

/// Scripted side for the growth tests: the round's scan step delivers the
/// queued round events as one batch that moves the marker to the tip (the
/// live side's shape; P6-X69: the growth re-check covers what the marker
/// passed); every `scan` returns the fixed scan events (the same payments
/// on every pass — it is the wallet that decides whether they grow the
/// window again) and records the (watch, start) per call; `extend_watch`
/// records the grown set it was handed.
#[derive(Clone)]
struct GrowSide {
    round_events: Arc<Mutex<Vec<SpvEvent>>>,
    scan_events: Arc<Mutex<Vec<SpvEvent>>>,
    scanned: u64,
    scan_calls: Arc<AtomicU32>,
    scan_starts: Arc<Mutex<Vec<u64>>>,
    scan_watches: Arc<Mutex<Vec<WatchSet>>>,
    extend_watches: Arc<Mutex<Vec<WatchSet>>>,
}

impl GrowSide {
    fn new(round_events: Vec<SpvEvent>, scan_events: Vec<SpvEvent>) -> Self {
        Self {
            round_events: Arc::new(Mutex::new(round_events)),
            scan_events: Arc::new(Mutex::new(scan_events)),
            scanned: 44,
            scan_calls: Arc::new(AtomicU32::new(0)),
            scan_starts: Arc::new(Mutex::new(Vec::new())),
            scan_watches: Arc::new(Mutex::new(Vec::new())),
            extend_watches: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl SpvSide for GrowSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 44,
            hash: Hash256::of(&[9u8; 32]),
            pow_verified_through: 44,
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

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        self.scan_starts.lock().unwrap().push(start);
        self.scan_watches.lock().unwrap().push(watch.clone());
        Ok(ScanPhase {
            scanned: self.scanned,
            events: self.scan_events.lock().unwrap().clone(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn pump_round(&self) -> PumpRound {
        let events: Vec<SpvEvent> = self.round_events.lock().unwrap().drain(..).collect();
        if events.is_empty() {
            return PumpRound::default();
        }
        PumpRound {
            scan: vec![PumpScanBatch {
                events,
                resume: self.scanned,
                scanned: self.scanned,
                withheld: Vec::new(),
            }],
            ..PumpRound::default()
        }
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        self.extend_watches.lock().unwrap().push(watch.clone());
        Ok(())
    }
}

/// A gap window over a fixed address list: paying the window's LAST
/// address extends the window by one (the real gap policy's edge
/// behaviour); paying anything inside the window grows nothing.
#[derive(Clone)]
struct EdgeWallet {
    addrs: Vec<Hash160>,
    window: Arc<Mutex<usize>>,
}

impl WalletWatch for EdgeWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let n = *self.window.lock().unwrap();
        Ok(WatchSet {
            hash160s: self.addrs[..n].to_vec(),
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        let mut n = self.window.lock().unwrap();
        if self.addrs.get(n.saturating_sub(1)) == Some(hash) {
            *n = (*n + 1).min(self.addrs.len());
        }
        Ok(())
    }
}

/// A window that can never reach a fixed point: every time its watched
/// address is paid, one new address enters the window — the shape a
/// run-away wallet would take, so the pass cap must end the round
/// (P6-F011: with a warning and the progress kept — no longer an error).
#[derive(Clone)]
struct UnboundedWallet {
    inner: Arc<Mutex<Vec<Hash160>>>,
}

impl WalletWatch for UnboundedWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: self.inner.lock().unwrap().clone(),
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        let mut v = self.inner.lock().unwrap();
        if v.contains(hash) {
            let len = v.len();
            v.push(Hash160::from_stored([len as u8; 20]));
        }
        Ok(())
    }
}

/// Fresh wallet db with a persisted resume point (the previous process
/// scanned to 41: this round's floor is 42) plus a real ledger.
fn grow_fixture(tag: &str) -> (PathBuf, Ledger) {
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
    db.settings_set("scanned_height", "41").unwrap();
    drop(db);
    let ledger = Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    (db_path, ledger)
}

/// P4F-13 (Fable F017): the round's payment pays the window's last
/// address; the wallet grows, the grown set is handed to the side
/// (`extend_watch`) and the round's range is checked again pass by pass
/// with the wider set until the window stops growing — three passes
/// here. P6-X69: by the re-check, in the same round, with the resume
/// point left at the tip (before: the marker went back to the round's
/// floor and the range was scanned again as a first scan).
#[test]
fn pump_round_grows_the_watch_set_and_rescans_until_stable() {
    let (db_path, ledger) = grow_fixture("p4f13-grow");
    let a = Hash160::from_stored([0x21; 20]);
    let b = Hash160::from_stored([0x22; 20]);
    let c = Hash160::from_stored([0x23; 20]);
    let d = Hash160::from_stored([0x24; 20]);
    let pay = |h: Hash160, height: u64| {
        let __x162 = pay_tx(&h, h.as_bytes()[0]);
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height,
            block_hash: Hash256::of(&[height as u8; 32]),
        }
    };
    let wallet = EdgeWallet {
        addrs: vec![a, b, c, d],
        window: Arc::new(Mutex::new(1)),
    };
    // The round delivers the payment to `a` (the window's only
    // address); every growth rescan re-delivers the `b`/`c` payments
    // the side holds for the range.
    let side = GrowSide::new(vec![pay(a, 43)], vec![pay(b, 43), pay(c, 44)]);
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
    // The watch a startup leaves behind: the window's first address
    // only (the fixture wallet's pre-growth state).
    .with_watch(WatchSet {
        hash160s: vec![a],
        keyed: Default::default(),
        ..Default::default()
    });

    rt.pump(&wallet).expect("the growth round completes");

    assert_eq!(
        side.scan_calls.load(Ordering::SeqCst),
        3,
        "one rescan pass per further growth, none after the fixed point"
    );
    assert_eq!(
        *side.scan_starts.lock().unwrap(),
        vec![42, 42, 42],
        "every pass re-covers the round's range from its floor"
    );
    let watches: Vec<Vec<Hash160>> = side
        .scan_watches
        .lock()
        .unwrap()
        .iter()
        .map(|w| w.hash160s.clone())
        .collect();
    assert_eq!(
        watches[0],
        vec![a, b],
        "pass 0 rescans with the first grown set"
    );
    assert_eq!(watches[1], vec![a, b, c], "pass 1 rescans with the second");
    assert_eq!(
        watches[2],
        vec![a, b, c, d],
        "pass 2 rescans with the final"
    );
    let ext: Vec<Vec<Hash160>> = side
        .extend_watches
        .lock()
        .unwrap()
        .iter()
        .map(|w| w.hash160s.clone())
        .collect();
    assert_eq!(
        ext,
        vec![vec![a, b], vec![a, b, c], vec![a, b, c, d]],
        "each grown set is handed to the side as it appears"
    );
    assert_eq!(
        wallet.watch().unwrap().hash160s,
        vec![a, b, c, d],
        "the window grew to the full list"
    );
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("44"),
        "the resume point stays at the tip"
    );
    assert_eq!(
        db.settings_get("scan_growth_floor")
            .unwrap()
            .filter(|s| !s.is_empty()),
        None,
        "the re-check finished: nothing is owed"
    );
}

/// P4F-13 (Fable F017): a wallet whose window never stops growing
/// cannot spin the round forever — the re-check is bounded by the pass
/// cap. P6-F011 (fable 011, the owner, 11-18): the progress is KEPT — the
/// resume point stays at the tip and the round does not fail. P6-X69:
/// the passes are the re-check's, its floor stays stored (the next round
/// goes on). Review r1 C9: the cap is said once, with the "still
/// growing" warning (a one-shot caller would otherwise wait on `Scanning`
/// without a word); a later round that reaches the cap again adds none.
#[test]
fn pump_round_growth_is_bounded_by_the_pass_cap() {
    let (db_path, ledger) = grow_fixture("p4f13-cap");
    let x = Hash160::from_stored([0x31; 20]);
    let wallet = UnboundedWallet {
        inner: Arc::new(Mutex::new(vec![x])),
    };
    let pay = || {
        let __x162 = pay_tx(&x, 0x31);
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 43,
            block_hash: Hash256::of(&[0xBB; 32]),
        }
    };
    let side = GrowSide::new(vec![pay()], vec![pay()]);
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side.clone()),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    // The watch a startup leaves behind: the window's first address
    // only (the fixture wallet's pre-growth state).
    .with_watch(WatchSet {
        hash160s: vec![x],
        keyed: Default::default(),
        ..Default::default()
    });

    rt.pump(&wallet)
        .expect("the round completes at the pass cap");
    let mut warnings = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = ev {
            warnings.push(m);
        }
    }
    assert_eq!(warnings.len(), 1, "one warning at the cap: {warnings:?}");
    assert!(
        warnings[0].contains("still growing after 8 passes"),
        "{warnings:?}"
    );
    assert_eq!(
        side.scan_calls.load(Ordering::SeqCst),
        8,
        "the re-check spends exactly the pass cap (SCAN_GROWTH_MAX_PASSES)"
    );
    // The next round reaches the cap again and does not repeat it.
    rt.pump(&wallet).expect("the next round completes too");
    assert_eq!(side.scan_calls.load(Ordering::SeqCst), 16);
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(
            !matches!(ev, Event::Warning(CoreWarning::Message(_))),
            "the cap is said once: {ev:?}"
        );
    }
    let db = rl_store::WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("44"),
        "progress kept: the resume point sits at the tip"
    );
    assert_eq!(
        db.settings_get("scan_growth_floor").unwrap().as_deref(),
        Some("41"),
        "the floor stays stored: the next round goes on with the re-check"
    );
}

// ---------------------------------------------------------------------------
// P5-FX-017b (Fable 017 item 4, the owner's D2): the scan no longer waits for
// SML, sporks or ChainLock. The required chain is headers → scan → mempool →
// steady; the best-effort finality chain (SML → sporks → ChainLock) runs
// after headers, a failure skips to the scan, and the steady round retries
// it (P5-FX-017c adds the backoff).
// ---------------------------------------------------------------------------

/// A fresh dir + created ledger for one P5-FX-017b test run; `payee` gets
/// an `addresses` row up front (a restored-wallet payee without one is
/// dropped by the ledger's `relevant_on` — `unagreed_run`'s shape).
fn fx017b_fixture(tag: &str, payee: &Hash160) -> (PathBuf, PathBuf) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-p5fx017b-{tag}-{ts}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ledger_path = dir.join("ledger.sqlite");
    let ledger = Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    let addr = Address::p2pkh(*payee).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) \
             VALUES (0, 0, 0, ?1)",
            rusqlite::params![addr],
        )
        .unwrap();
    drop(ledger);
    (dir, ledger_path)
}

/// P5-FX-017b: `sml()` is down forever — the required chain still runs:
/// the scan delivers the payment, the row books (it is NOT Instant),
/// exactly one `FinalityUnavailable` warning leaves, and `cl_live` stays
/// false while the finality chain is down.
#[test]
fn finality_outage_does_not_block_the_scan() {
    let payee = Hash160::from_stored([0x33; 20]);
    let (_dir, ledger_path) = fx017b_fixture("scan", &payee);

    let tx = pay_tx(&payee, 0x51);
    let txid = tx.txid();
    let block_hash = Hash256::of(&[0x55; 32]);

    let sml_failures = Arc::new(AtomicU32::new(u32::MAX)); // never recovers
    let side = FakeSide {
        sml_failures_left: Arc::clone(&sml_failures),
        scan_events: vec![{
            let __x162 = tx;
            SpvEvent::ScanTx {
                txid: __x162.txid(),
                tx: __x162,
                height: 37,
                block_hash,
            }
        }],
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(&ledger_path, Params::REGTEST).unwrap()),
    );
    rt.startup(&WatchedWallet(payee)).unwrap();

    // The payment applied even though SML never recovered (height 37,
    // tip 42, depth 6: Confirmed — and never Instant).
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&txid).unwrap().unwrap(),
        TxStatus::Confirmed,
        "a scan-delivered payment books while SML is down (not Instant)"
    );

    let mut events = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        events.push(ev);
    }
    let fin = events
        .iter()
        .filter(|ev| matches!(ev, Event::Warning(CoreWarning::FinalityUnavailable { .. })))
        .count();
    assert_eq!(
        fin, 1,
        "exactly one FinalityUnavailable warning per outage: {events:?}"
    );
    assert!(
        !rt.chainlock_live(),
        "cl_live stays false while the finality chain is down"
    );
}

/// P5-FX-017b: `sml()` keeps failing — the first failure (at startup)
/// warns once; each steady round retries the chain and stays silent.
/// Across 3 failed retries exactly one warning leaves.
#[test]
fn finality_warning_emitted_once_across_failed_retries() {
    let side = FakeSide {
        sml_failures_left: Arc::new(AtomicU32::new(u32::MAX)),
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        None,
    );
    rt.startup(&EmptyWallet).unwrap(); // retry 1 (the first failure) → warning
    rt.pump(&EmptyWallet).unwrap(); // retry 2 → silent
    rt.pump(&EmptyWallet).unwrap(); // retry 3 → silent

    let mut events = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        events.push(ev);
    }
    let fin = events
        .iter()
        .filter(|ev| matches!(ev, Event::Warning(CoreWarning::FinalityUnavailable { .. })))
        .count();
    assert_eq!(fin, 1, "one warning per outage, not per retry: {events:?}");
    assert!(
        !rt.chainlock_live(),
        "cl_live stays false across the failed retries"
    );
}

/// P5-FX-017b: `sml()` fails at startup and the first steady retry, then
/// recovers — the ChainLock state resumes (the pin comes back, `cl_live`
/// true), a lock the side re-delivers is honoured again (Pending →
/// Instant; while the chain was down the same lock was ignored), and the
/// warning clears: no second `FinalityUnavailable` leaves.
#[test]
fn finality_recovery_resumes_chainlock_and_clears_the_warning() {
    let payee = Hash160::from_stored([0x44; 20]);
    let (_dir, ledger_path) = fx017b_fixture("recovery", &payee);

    let tx = pay_tx(&payee, 0x52);
    let txid = tx.txid();
    // Every steady pump re-delivers the same facts: two `Seen`s (the
    // second confirms the row) and the quorum lock.
    let pump_events = vec![
        {
            let __x162 = tx.clone();
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 1,
            }
        },
        {
            let __x162 = tx;
            SpvEvent::Seen {
                txid: __x162.txid(),
                tx: __x162,
                peers: 2,
            }
        },
        SpvEvent::Locked { txid },
    ];

    // Fails on startup and the first steady retry, then recovers.
    let sml_failures = Arc::new(AtomicU32::new(2));
    let side = FakeSide {
        sml_failures_left: Arc::clone(&sml_failures),
        pump_events,
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(&ledger_path, Params::REGTEST).unwrap()),
    );
    rt.startup(&WatchedWallet(payee)).unwrap(); // sml failure #1 → warning #1

    // Outage round: the lock is IGNORED — an unverifiable lock isn't a
    // lock; the row stays Pending and counts confirmations.
    rt.pump(&WatchedWallet(payee)).unwrap(); // sml failure #2 → silent
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&txid).unwrap().unwrap(),
        TxStatus::Pending,
        "while the finality chain is down the lock is ignored: the row stays Pending"
    );

    // Recovery round: sml/sporks/chainlock succeed — the pin comes back
    // and the re-delivered lock is honoured again.
    rt.pump(&WatchedWallet(payee)).unwrap();
    assert!(
        rt.chainlock_live(),
        "the ChainLock state resumes when the chain recovers"
    );
    assert_eq!(
        rt.tip().chainlocked_height.unwrap(),
        40,
        "the recovered pin is the side's ChainLock height"
    );
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&txid).unwrap().unwrap(),
        TxStatus::Instant,
        "after recovery the re-delivered lock promotes the row to Instant"
    );

    let mut events = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        events.push(ev);
    }
    let fin = events
        .iter()
        .filter(|ev| matches!(ev, Event::Warning(CoreWarning::FinalityUnavailable { .. })))
        .count();
    assert_eq!(
        fin, 1,
        "the warning clears on recovery — no second FinalityUnavailable: {events:?}"
    );
}

// ---------------------------------------------------------------------------
// P5-FX-028a-F1: `Event::Tip` carries the pass/round agreement
// ---------------------------------------------------------------------------

/// P5-FX-028a-F1 (P5-FX-028a-R finding 1; the reviewer probe, comment
/// 2065, adapted to the new contract): an unagreed startup run emits the
/// "tip not confirmed by peer agreement" warning and then a `Tip` whose
/// `agreed` is `false` — so a drain tracking "the last `Tip`'s
/// `agreed`" (what `sync --json`'s `tip_agreed` now derives) ends up
/// `false`. Before the fix the `Tip` carried no agreement at all and
/// the drain's flag defaulted to `true` regardless.
#[test]
fn tip_event_reports_the_unagreed_startup() {
    let (_ledger_path, events, _txid) = unagreed_run("f1-unagreed-tip", None);

    let mut saw_warning = false;
    let mut tip_agreed: Option<bool> = None;
    for ev in &events {
        match ev {
            Event::Tip { agreed, .. } => tip_agreed = Some(*agreed),
            Event::Warning(CoreWarning::Message(m))
                if m.contains("tip not confirmed by peer agreement") =>
            {
                saw_warning = true
            }
            _ => {}
        }
    }
    assert!(
        saw_warning,
        "the unagreed-tip warning is still emitted: {events:?}"
    );
    assert_eq!(
        tip_agreed,
        Some(false),
        "the last Tip of an unagreed startup run must report agreed: false"
    );
}

/// P5-FX-028a-F1: an agreed startup run emits a `Tip` whose `agreed` is
/// `true` — the pass's agreement rides the event, so `tip_agreed`
/// reports `true` for a run with peers in agreement.
#[test]
fn tip_event_reports_the_agreed_startup() {
    let side = FakeSide::default();
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        None,
    );
    rt.startup(&EmptyWallet).unwrap();

    let mut tip_agreed: Option<bool> = None;
    while let Ok(ev) = ev_rx.try_recv() {
        if let Event::Tip { agreed, .. } = ev {
            tip_agreed = Some(agreed);
        }
    }
    assert_eq!(
        tip_agreed,
        Some(true),
        "an agreed startup pass must report agreed: true on the Tip"
    );
}

/// P5-FX-028a-F1 (follow path): when the pump's round finds peers
/// disagreeing on the held tip (no in-force chainlock), the round's
/// `SpvEvent::Tip` carries that round's agreement, so the emitted
/// `Event::Tip` says `agreed: false` and `sync --json` reports
/// `tip_agreed: false` for the round. The stderr line remains for the
/// operator; the ledger keeps the held frontier (Final by depth stays
/// paused — P3-H4, unchanged).
#[test]
fn unagreed_pump_round_emits_an_unagreed_tip_event() {
    let side = FakeSide {
        pump_events: vec![SpvEvent::Tip {
            height: 42,
            hash: Hash256::of(&[7u8; 32]),
            pow_verified_through: 42,
            chainlocked_height: Some(40),
            agreed: false,
        }],
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        None,
    );
    rt.startup(&EmptyWallet).unwrap();
    // Drain the startup traffic (the agreed startup Tip among it).
    while let Ok(_ev) = ev_rx.try_recv() {}
    rt.pump(&EmptyWallet).unwrap();

    let mut tip_agreed: Option<bool> = None;
    while let Ok(ev) = ev_rx.try_recv() {
        if let Event::Tip { agreed, .. } = ev {
            tip_agreed = Some(agreed);
        }
    }
    assert_eq!(
        tip_agreed,
        Some(false),
        "the pump round's Tip must carry the round's own agreement"
    );
}

// ---------------------------------------------------------------------------
// P5-FX-020c (Fable 020 item 5): sync progress reports real numbers
// ---------------------------------------------------------------------------

/// P5-FX-020c (Fable 020 item 5): a scripted two-batch scan (batch 1
/// covers `[1..=20]`, batch 2 `[21..=42]`) — the `Sync` stream carries
/// `0 < height < target` mid-scan (the pre-fix shape was 0/0 then
/// tip/tip, so the pill showed 0 % then 100 % the whole time) and
/// `eta_secs` goes from `None` to `Some` after the second finished
/// batch (a rate needs two batches; before that there is none).
#[test]
fn scan_batches_report_progress_and_two_batch_eta() {
    let side = FakeSide {
        scan_split: Some(20),
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        None,
    );
    rt.startup(&WatchedWallet(Hash160::from_stored([0x11; 20])))
        .unwrap();

    let mut syncs = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        if let Event::Sync(p) = ev {
            syncs.push(p);
        }
    }
    let scanning: Vec<&SyncProgress> = syncs
        .iter()
        .filter(|p| p.phase == SyncPhase::Scanning)
        .collect();
    assert!(
        scanning.len() >= 3,
        "pre-scan marker plus one sync per batch: {scanning:?}"
    );

    // Mid-scan: at least one sync with 0 < height < target (batch 1).
    assert!(
        scanning
            .iter()
            .any(|s| s.height > 0 && s.height < s.target_height),
        "a mid-scan batch must report 0 < height < target: {scanning:?}"
    );
    // The mid-range sync has no rate yet; the finished one does.
    let mid = scanning
        .iter()
        .find(|s| s.height > 0 && s.height < s.target_height)
        .unwrap();
    assert_eq!(
        mid.eta_secs, None,
        "no ETA before two finished batches: {scanning:?}"
    );
    let done = scanning.last().unwrap();
    assert_eq!(done.height, done.target_height);
    assert!(
        done.eta_secs.is_some(),
        "ETA set after two finished batches: {scanning:?}"
    );
}

/// P5-FX-020c (Fable 020 item 5): header sync reports its own tip as it
/// rises — each pass emits the store position before the pass and the
/// pass's result after (the quorum target: an agreed exit means the
/// quorum agreed on exactly this tip). Across passes/restarts the store
/// extends and the emitted heights rise. Attempt 1: a fresh process's
/// pass lands at tip 10 (the announced target) and the scan hits a
/// scripted outage, so startup fails in the scan phase. Attempt 2: a
/// fresh runtime over the same (now-advanced) store passes to 42 and
/// reaches steady state.
#[test]
fn header_pass_reports_rising_tip_across_restarts() {
    let side: Arc<dyn SpvSide> = Arc::new(FakeSide {
        header_tips: Arc::new(Mutex::new(VecDeque::from([10u64, 42]))),
        scan_outages_left: Arc::new(AtomicI32::new(1)),
        ..Default::default()
    });
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let wallet = WatchedWallet(Hash160::from_stored([0x22; 20]));

    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::clone(&side),
        None,
        ev_tx.clone(),
        Box::new(|| 1_700_000_000u64),
        None,
    );
    assert!(
        rt.startup(&wallet).is_err(),
        "attempt 1 must fail in the scripted scan outage"
    );
    let attempt1: Vec<SyncProgress> = {
        let mut v = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let Event::Sync(p) = ev {
                v.push(p);
            }
        }
        v
    };
    let h1: Vec<&SyncProgress> = attempt1
        .iter()
        .filter(|p| p.phase == SyncPhase::Headers)
        .collect();
    for p in &h1 {
        assert_eq!(
            p.height, p.target_height,
            "header sync reports the pass's tip against the quorum target (never 0/0 mid-pass): {h1:?}"
        );
    }
    let pass1 = h1.iter().map(|p| p.height).max().expect("headers emitted");
    assert_eq!(
        pass1, 10,
        "attempt 1's pass lands at its announced tip: {h1:?}"
    );

    // A restart: a fresh runtime over the same (advanced) store.
    drop(rt);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::clone(&side),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        None,
    );
    rt.startup(&wallet).unwrap();
    let attempt2: Vec<SyncProgress> = {
        let mut v = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let Event::Sync(p) = ev {
                v.push(p);
            }
        }
        v
    };
    let h2: Vec<&SyncProgress> = attempt2
        .iter()
        .filter(|p| p.phase == SyncPhase::Headers)
        .collect();
    let pass2 = h2.iter().map(|p| p.height).max().expect("headers emitted");
    assert_eq!(pass2, 42, "attempt 2's pass reaches the new tip: {h2:?}");
    assert!(
        pass2 > pass1,
        "the header height rises across passes ({} → {})",
        pass1,
        pass2
    );
}
