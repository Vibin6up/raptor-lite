//! P3-B4-3 acceptance: the event stream and the cached snapshot (rows
//! 492/497, PLAN §4.7).
//!
//! The runtime is driven against a scripted [`SpvSide`] fake (every call
//! counted) and B1's real SQLite ledger in a temp dir; every API event
//! flows through the shared [`EventBus`] that `with_bus` attaches.
//!
//! - `events_arrive_in_order` — the scripted sequence yields the API
//!   stream in order: `Tip` → `Sync`, one `BalanceChanged` per ledger
//!   fact before its `TxChanged`, `PeersChanged` on a new connection.
//! - `reorg_yields_txchanged_back_to_pending` — a reorg rolls the mined
//!   txs back to Pending and yields one `TxChanged` per rolled-back tx
//!   (height cleared, ledger agrees).
//! - `snapshot_is_cached_without_io` — `snapshot` returns the state the
//!   runtime last emitted: no side calls on the call (counted), and the
//!   values survive deletion of the wallet DB file.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::{Event, PeerSummary, SyncPhase, SyncProgress, TxStatus, TxSummary};
use rl_core::events::EventBus;
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
    WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::{Ledger, TxStatus as LedgerTxStatus};
use tokio::sync::broadcast;

// ---------------------------------------------------------------------------
// fakes

/// A scripted SPV side: `pump` drains the queued events; every method
/// call is counted so the tests can prove the snapshot performs no I/O.
#[derive(Clone)]
struct ScriptedSide {
    calls: Arc<AtomicUsize>,
    pending: Arc<Mutex<Vec<SpvEvent>>>,
}

impl ScriptedSide {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            pending: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn queue(&self, evs: Vec<SpvEvent>) {
        self.pending.lock().unwrap().extend(evs);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn bump(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

/// A wallet with no watched addresses (the tests book their own UTXOs):
/// an empty watch set means the round's growth path never runs.
#[derive(Clone)]
struct NoWallet;

impl WalletWatch for NoWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet::default())
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
}

impl SpvSide for ScriptedSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.bump();
        Ok(HeaderPhase {
            tip: 0,
            hash: Hash256::ZERO,
            pow_verified_through: 0,
            forked_at: None,
            peers: 0,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        self.bump();
        Ok(tip)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        self.bump();
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        self.bump();
        Ok(ClPhase::default())
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        self.bump();
        Ok(ScanPhase {
            scanned: 0,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        self.bump();
        Ok(MempoolPhase::default())
    }

    fn pump(&self) -> Vec<SpvEvent> {
        self.bump();
        self.pending.lock().unwrap().drain(..).collect()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        self.bump();
        Ok(())
    }

    /// P6-W13: the scripted side's one handshaken peer — the
    /// `events_arrive_in_order` test publishes it at its tail (the dead
    /// `on_new_peer` seam's `PeersChanged` came from a counter increment;
    /// now the side's facts ARE the count).
    fn peer_facts(&self) -> (u32, u32) {
        self.bump();
        (1, 0)
    }
}

// ---------------------------------------------------------------------------
// helpers

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-b43-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn p2pkh_script(h: &Hash160) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// A synthetic funding tx paying `value` sats to the watched P2PKH; a
/// distinct `tag` keeps each txid different.
fn fund_tx(h: &Hash160, value: u64, tag: u8) -> RawTx {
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
            value,
            script: p2pkh_script(h),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A fresh B1 ledger in a temp dir with `h` recorded as a watched address
/// (the `addresses` row is what makes our txs relevant to it).
fn make_ledger(tag: &str, h: &Hash160) -> (std::path::PathBuf, Ledger) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ledger = Ledger::create(&path, Params::REGTEST).unwrap();
    let addr = Address::p2pkh(*h).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address)\
             VALUES (0, 0, 0, ?1)",
            rusqlite::params![addr],
        )
        .unwrap();
    (dir, ledger)
}

/// Read a tx status back through a second connection (the runtime owns
/// the first ledger once constructed).
fn status_is(path: &std::path::Path, txid: &Txid, want: LedgerTxStatus) {
    let l = Ledger::open(path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    assert_eq!(l.status_of(txid).unwrap().unwrap(), want);
}

fn clock_fixed(v: u64) -> Box<dyn Fn() -> u64 + Send> {
    Box::new(move || v)
}

/// One projected event shape — the ordering assertions compare these.
#[derive(Debug, PartialEq)]
enum Kind {
    Tip(u32, bool),
    Sync(SyncPhase, u32),
    BalanceChanged,
    Tx(Txid, TxStatus, Option<u32>),
    Peers(u32),
    Warning,
    Consolidation,
}

fn kind(e: &Event) -> Kind {
    match e {
        Event::Tip {
            height,
            chainlocked,
            ..
        } => Kind::Tip(*height, *chainlocked),
        Event::Sync(p) => Kind::Sync(p.phase, p.height),
        Event::BalanceChanged(_) => Kind::BalanceChanged,
        Event::TxChanged(s) => Kind::Tx(s.txid, s.status, s.height),
        Event::PeersChanged(p) => Kind::Peers(p.connected),
        Event::Warning(_) => Kind::Warning,
        Event::Consolidation(_) => Kind::Consolidation,
    }
}

fn drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

// ---------------------------------------------------------------------------
// (a) events arrive in order

#[tokio::test]
async fn events_arrive_in_order() {
    let h = Hash160::of(&[3u8; 20]);
    let (_dir, ledger) = make_ledger("order", &h);
    let side = Arc::new(ScriptedSide::new());
    let (tx, _rx0) = broadcast::channel::<Event>(64);
    let bus = Arc::new(EventBus::new(64));
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    )
    .with_bus(bus.clone());
    let mut rx = bus.subscribe();

    let tx1 = fund_tx(&h, 1_000, 1);
    let t1 = tx1.txid();
    let tx2 = fund_tx(&h, 2_000, 2);
    let t2 = tx2.txid();
    let h10 = Hash256::of(&[10u8; 32]);
    let h11 = Hash256::of(&[11u8; 32]);

    // tip 10, chainlocked
    side.queue(vec![SpvEvent::Tip {
        height: 10,
        hash: h10,
        pow_verified_through: 10,
        chainlocked_height: Some(10),
        agreed: true,
    }]);
    rt.pump(&NoWallet).unwrap();
    // tx1 relayed by one peer (Unverified), then a second (Pending)
    side.queue(vec![{
        let __x162 = tx1.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 1,
        }
    }]);
    rt.pump(&NoWallet).unwrap();
    side.queue(vec![{
        let __x162 = tx1.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    }]);
    rt.pump(&NoWallet).unwrap();
    // tx2 relayed once (Unverified)
    side.queue(vec![{
        let __x162 = tx2.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 1,
        }
    }]);
    rt.pump(&NoWallet).unwrap();
    // tx1 mined at the tip
    side.queue(vec![{
        let __x162 = tx1;
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 10,
            block_hash: h10,
        }
    }]);
    rt.pump(&NoWallet).unwrap();
    // tip 11, live (no ChainLock)
    side.queue(vec![SpvEvent::Tip {
        height: 11,
        hash: h11,
        pow_verified_through: 11,
        chainlocked_height: None,
        agreed: true,
    }]);
    rt.pump(&NoWallet).unwrap();

    // P5-FX-011: the steady round publishes the side's peer facts. The
    // dead `on_new_peer` seam used to increment a counter and emit its
    // own PeersChanged here (P6-W13 removed it — the steady round is
    // now the only publisher): the scripted side's one handshaken peer
    // publishes once, change-only.
    rt.publish_peers();

    let got: Vec<Kind> = drain(&mut rx).iter().map(kind).collect();

    assert_eq!(
        got,
        vec![
            // each ledger fact (incl. the per-tip balance re-check) emits
            // a BalanceChanged before the API events that follow
            Kind::BalanceChanged,
            Kind::Tip(10, true),
            Kind::Sync(SyncPhase::SteadyState, 10),
            Kind::BalanceChanged,
            Kind::Tx(t1, TxStatus::Unverified, None),
            Kind::BalanceChanged,
            Kind::Tx(t1, TxStatus::Unconfirmed, None),
            Kind::BalanceChanged,
            Kind::Tx(t2, TxStatus::Unverified, None),
            Kind::BalanceChanged,
            Kind::Tx(t1, TxStatus::Confirmed, Some(10)),
            Kind::BalanceChanged,
            Kind::Tip(11, false),
            Kind::Sync(SyncPhase::SteadyState, 11),
            Kind::Peers(1),
        ],
        "the API stream carries every runtime fact, in order"
    );
}

// ---------------------------------------------------------------------------
// (b) reorg ⇒ TxChanged back to Pending

#[test]
fn reorg_yields_txchanged_back_to_pending() {
    let h = Hash160::of(&[4u8; 20]);
    let (dir, ledger) = make_ledger("reorg", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(ScriptedSide::new());
    let (tx, _rx0) = broadcast::channel::<Event>(64);
    let bus = Arc::new(EventBus::new(64));
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    )
    .with_bus(bus.clone());
    let mut rx = bus.subscribe();

    let tx1 = fund_tx(&h, 1_000, 1);
    let t1 = tx1.txid();
    let tx2 = fund_tx(&h, 2_000, 2);
    let t2 = tx2.txid();

    rt.on_event(SpvEvent::Tip {
        height: 100,
        hash: Hash256::of(&[100u8; 32]),
        pow_verified_through: 100,
        chainlocked_height: Some(100),
        agreed: true,
    })
    .unwrap();
    rt.on_event({
        let __x162 = tx1.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();
    rt.on_event({
        let __x162 = tx1;
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 101,
            block_hash: Hash256::of(&[101u8; 32]),
        }
    })
    .unwrap();
    rt.on_event({
        let __x162 = tx2.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();
    rt.on_event({
        let __x162 = tx2;
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 102,
            block_hash: Hash256::of(&[102u8; 32]),
        }
    })
    .unwrap();

    // Both mined; the reorg down to 100 drops both back to Pending.
    rt.on_event(SpvEvent::Reorg { fork_height: 100 }).unwrap();

    let kinds: Vec<Kind> = drain(&mut rx).iter().map(kind).collect();
    assert_eq!(
        &kinds[kinds.len() - 3..],
        &[
            Kind::BalanceChanged,
            Kind::Tx(t1, TxStatus::Unconfirmed, None),
            Kind::Tx(t2, TxStatus::Unconfirmed, None),
        ],
        "reorg: the balance update first, then one TxChanged per \
         rolled-back tx (mining-height order, heights cleared)"
    );

    // The ledger agrees: both rolled back to Pending.
    status_is(&path, &t1, LedgerTxStatus::Pending);
    status_is(&path, &t2, LedgerTxStatus::Pending);
}

// ---------------------------------------------------------------------------
// (c) snapshot is a cache — no I/O on the call

#[test]
fn snapshot_is_cached_without_io() {
    let h = Hash160::of(&[5u8; 20]);
    let (dir, ledger) = make_ledger("snapshot", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(ScriptedSide::new());
    let (tx, _rx0) = broadcast::channel::<Event>(64);
    let bus = Arc::new(EventBus::new(64));
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    )
    .with_bus(bus.clone());

    let h5 = Hash256::of(&[5u8; 32]);
    // tip 5 chainlocked + one pending incoming tx (1000 sats)
    rt.on_event(SpvEvent::Tip {
        height: 5,
        hash: h5,
        pow_verified_through: 5,
        chainlocked_height: Some(5),
        agreed: true,
    })
    .unwrap();
    let tx1 = fund_tx(&h, 1_000, 1);
    rt.on_event({
        let __x162 = tx1;
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();

    let snap = bus.snapshot();
    assert_eq!(snap.tip_height, 5);
    assert_eq!(snap.tip_hash, h5);
    assert!(snap.tip_chainlocked);
    assert_eq!(
        snap.sync,
        SyncProgress {
            phase: SyncPhase::SteadyState,
            height: 5,
            target_height: 5,
            peers: 0,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }
    );
    assert_eq!(snap.balances.unconfirmed_sats, 1_000);
    assert_eq!(
        snap.peers,
        PeerSummary {
            connected: 0,
            limit: 0,
            distinct_subnets: 0,
        }
    );

    // The cached value: repeated reads add no side or DB calls.
    let before = side.calls();
    for _ in 0..3 {
        let again = bus.snapshot();
        assert_eq!(again.tip_height, 5);
    }
    assert_eq!(side.calls(), before, "snapshot must not call the SPV side");

    // And it survives the wallet DB file going away: no read on the call.
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    assert!(
        !path.exists(),
        "the wallet DB file must be gone for this check to mean something"
    );
    let orphaned = bus.snapshot();
    assert_eq!(orphaned.tip_height, 5);
    assert_eq!(orphaned.balances.unconfirmed_sats, 1_000);
}

// ---------------------------------------------------------------------------
// unit checks on the bus itself

#[cfg(test)]
mod bus {
    use super::*;
    use rl_core::api::Balances;

    #[test]
    fn snapshot_folds_every_event_variant() {
        let bus = EventBus::new(8);
        let h = Hash256::of(&[9u8; 32]);

        let snap = bus.snapshot();
        assert_eq!(snap.tip_height, 0);
        assert_eq!(snap.sync.phase, SyncPhase::Idle);

        bus.emit(Event::Tip {
            height: 42,
            hash: h,
            chainlocked: true,
            agreed: true,
        });
        bus.emit(Event::Sync(SyncProgress {
            phase: SyncPhase::Headers,
            height: 7,
            target_height: 42,
            peers: 3,
            eta_secs: Some(90),
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }));
        bus.emit(Event::BalanceChanged(Balances {
            confirmed_sats: 11,
            unconfirmed_sats: 22,
            future_locked_sats: 33,
            maturing_sats: 0,
        }));
        bus.emit(Event::PeersChanged(PeerSummary {
            connected: 4,
            limit: 8,
            distinct_subnets: 2,
        }));
        // TxChanged and Warning carry no snapshot field — the cache keeps
        // the last state for each.
        bus.emit(Event::TxChanged(TxSummary {
            txid: Txid::from_stored([1u8; 32]),
            height: Some(42),
            timestamp: 1,
            status: TxStatus::Confirmed,
            net_sats: 1,
            label: None,
            instant_locked: false,
            consolidation: false,
            issue: None,
            reward: None,
            kind: Default::default(),
        }));
        bus.emit(Event::Warning(rl_core::api::CoreWarning::LowPeers(1)));

        let s = bus.snapshot();
        assert_eq!(s.tip_height, 42);
        assert_eq!(s.tip_hash, h);
        assert!(s.tip_chainlocked);
        assert_eq!(s.sync.phase, SyncPhase::Headers);
        assert_eq!(s.sync.height, 7);
        assert_eq!(s.sync.target_height, 42);
        assert_eq!(s.sync.peers, 3);
        assert_eq!(s.sync.eta_secs, Some(90));
        assert_eq!(s.balances.confirmed_sats, 11);
        assert_eq!(s.balances.unconfirmed_sats, 22);
        assert_eq!(s.balances.future_locked_sats, 33);
        assert_eq!(s.peers.connected, 4);
        assert_eq!(s.peers.limit, 8);
        assert_eq!(s.peers.distinct_subnets, 2);
    }

    #[test]
    fn cache_updates_even_without_a_listener() {
        let bus = EventBus::new(2);
        // No subscriber at all: the send fails, the cache must not.
        bus.emit(Event::Tip {
            height: 3,
            hash: Hash256::of(&[3u8; 32]),
            chainlocked: false,
            agreed: true,
        });
        assert_eq!(bus.snapshot().tip_height, 3);
    }
}
