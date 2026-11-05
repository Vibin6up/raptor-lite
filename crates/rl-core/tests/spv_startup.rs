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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
    WalletWatch,
};
use rl_core::{
    Address, Chain, Params,
    api::{Core, CoreConfig, CoreWarning, Event, SyncPhase},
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
        }
    }
}

impl SpvSide for FakeSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        *self.headers_calls.lock().unwrap() += 1;
        std::thread::sleep(Duration::from_millis(1500));
        Ok(HeaderPhase {
            tip: self.tip,
            hash: self.tip_hash,
            pow_verified_through: self.pow_verified_through,
            forked_at: self.forked_at,
            peers: self.peers,
            agreed: self.agreed,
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
            chainlocked_height: self.chainlocked,
            live: self.chainlocked.is_some(),
        })
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.scanned,
            events: Vec::<SpvEvent>::new(),
            withheld: self.withheld.clone(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase {
            events: Vec::<SpvEvent>::new(),
        })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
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

    // The runtime is back in the slot: a second call is an immediate
    // no-op (already started), and the snapshot reports steady state.
    let fast = Instant::now();
    spv_startup().expect("second spv_startup is a no-op Ok");
    assert!(
        fast.elapsed() < Duration::from_millis(500),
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
    let mut rolled = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, Event::TxChanged(_)) {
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
