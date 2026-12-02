//! P3-B4-2 acceptance: the SPV runtime wiring (PLAN §5.2, §5.8, §5.9).
//!
//! Fakes stand in for the SPV side, the wallet gap window and the
//! broadcaster; the ledger is B1's real SQLite ledger in a temp dir.
//!
//! - `startup_runs_phases_in_plan_order` — the §5.2 sequence
//!   (headers → SML `tip−8` → sporks → ChainLock/live → scan → mempool →
//!   steady), scan start from the newest checkpoint while no wallet txs.
//! - `watchset_grows_on_new_used_address` — a used address extends the gap
//!   window and the grown set reaches the side via `extend_watch` (spec 13,
//!   A4).
//! - `spv_events_reach_the_ledger` — each [`rl_core::spv::SpvEvent`] maps to
//!   the right `LedgerEvent` (`status_of` walk: Unverified → Pending →
//!   Instant → Confirmed → rolled back to Pending on reorg; the conflict
//!   tx → Conflicted) and the API stream carries the `Tip`/`Sync`/
//!   `BalanceChanged` facts.
//! - `own_txs_drop_after_48h` — an unconfirmed own tx unseen for
//!   48 h drops to `Dropped`; a relay restarts the clock, and mining
//!   settles the tx out of the rebroadcast set first. (The per-connection
//!   rebroadcast this test used to drive was the dead `on_new_peer` seam,
//!   removed by P6-W13; the 10-min `spv_rebroadcast_if_due` timer replaces
//!   it and is pinned by the driver tests.)

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rl_core::api::{Core, CoreConfig, CreateWallet, Event, SecretString, SyncPhase};
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, OWN_DROP_SECS, ScanPhase, SpvError, SpvEvent, SpvRuntime,
    SpvSide, WalletWatch, WatchElement,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};
use tokio::sync::broadcast;

use crate::core_guard::CoreOnly;

// ---------------------------------------------------------------------------
// fakes

/// Records every SPV-side call (order, arguments) so the tests can assert
/// the §5.2 phase order and the scan range without a peer.
#[derive(Clone)]
struct RecorderSide {
    inner: Arc<Mutex<SideState>>,
}

#[derive(Default)]
struct SideState {
    calls: Vec<&'static str>,
    sml_tip: Option<u64>,
    scan_start: Option<u64>,
    scan_watch: Option<WatchSet>,
    extend_calls: usize,
    last_extend: Option<WatchSet>,
}

impl RecorderSide {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SideState::default())),
        }
    }
}

impl SpvSide for RecorderSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.inner.lock().unwrap().calls.push("headers");
        Ok(HeaderPhase {
            tip: 100,
            hash: Hash256::of(&[1u8; 32]),
            pow_verified_through: 100,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        let mut s = self.inner.lock().unwrap();
        s.calls.push("sml");
        s.sml_tip = Some(tip);
        Ok(tip - 8)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        self.inner.lock().unwrap().calls.push("sporks");
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        self.inner.lock().unwrap().calls.push("chainlock");
        Ok(ClPhase {
            chainlocked_height: Some(100),
            live: true,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let mut s = self.inner.lock().unwrap();
        s.calls.push("scan");
        s.scan_start = Some(start);
        s.scan_watch = Some(watch.clone());
        Ok(ScanPhase {
            scanned: 100,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        self.inner.lock().unwrap().calls.push("mempool");
        Ok(MempoolPhase::default())
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        let mut s = self.inner.lock().unwrap();
        s.extend_calls += 1;
        s.last_extend = Some(watch.clone());
        Ok(())
    }
}

/// Fake wallet gap window: `watch()` hands out the current hash160s,
/// `mark_used` appends one (simulating the spec-13 window growth).
#[derive(Clone)]
struct FakeWallet {
    inner: Arc<Mutex<Vec<Hash160>>>,
}

impl FakeWallet {
    fn with(hs: Vec<Hash160>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(hs)),
        }
    }

    fn current(&self) -> Vec<Hash160> {
        self.inner.lock().unwrap().clone()
    }
}

impl WalletWatch for FakeWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: self.inner.lock().unwrap().clone(),
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    /// The window grows by one address per use: `0x40 + index` fills the
    /// 20 bytes, so the test can predict the element exactly.
    fn mark_used(&self, _internal: bool, index: u32) -> Result<(), SpvError> {
        let mut ws = self.inner.lock().unwrap();
        ws.push(Hash160::of(&[0x40u8 + index as u8; 20]));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// helpers

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-b42-{tag}-{}-{ts}", std::process::id()));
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
fn make_ledger(tag: &str, h: &Hash160) -> (PathBuf, Ledger) {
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

/// Read a tx status back through a second connection (the runtime owns the
/// first ledger once constructed).
fn status_is(path: &Path, txid: &Txid, want: TxStatus) {
    let l = Ledger::open(path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    assert_eq!(l.status_of(txid).unwrap().unwrap(), want);
}

fn clock_fixed(v: u64) -> Box<dyn Fn() -> u64 + Send> {
    Box::new(move || v)
}

// ---------------------------------------------------------------------------
// (a) startup order

#[test]
fn startup_runs_phases_in_plan_order() {
    let h1 = Hash160::of(&[7u8; 20]);
    let side = Arc::new(RecorderSide::new());
    let wallet = FakeWallet::with(vec![h1]);
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(Chain::Regtest, side.clone(), None, tx, clock_fixed(0), None);

    rt.startup(&wallet).unwrap();

    // Mirrors `SpvRuntime::scan_start`: no wallet txs ⇒ the newest
    // checkpoint, clamped to height 1.
    #[allow(clippy::unnecessary_min_or_max)]
    // the runtime matches both chains; this test is regtest-only
    let expected_start = rl_spv::params::REGTEST.newest_checkpoint_height.max(1);
    let s = side.inner.lock().unwrap();
    assert_eq!(
        s.calls,
        vec!["headers", "sml", "sporks", "chainlock", "scan", "mempool"],
        "the §5.2 sequence runs in order"
    );
    assert_eq!(s.sml_tip, Some(100), "SML runs from the synced tip");
    assert_eq!(
        s.scan_start,
        Some(expected_start),
        "no wallet txs ⇒ scan from the checkpoint"
    );
    assert_eq!(s.scan_watch.as_ref().map(WatchSet::len), Some(1));
    assert_eq!(s.extend_calls, 0, "no growth during a clean startup");
    drop(s);

    assert!(rt.is_started(), "reaches steady state");
    assert_eq!(rt.sml_last(), 92, "SML verifies down to tip − 8");
    assert!(rt.chainlock_live(), "best ChainLock is in the live window");
    assert_eq!(rt.tip().height, 100);
    assert_eq!(rt.tip().chainlocked_height, Some(100));
    assert_eq!(rt.watch().hash160s, wallet.current());
}

// ---------------------------------------------------------------------------
// (b) watch-set growth

#[test]
fn watchset_grows_on_new_used_address() {
    let h1 = Hash160::of(&[7u8; 20]);
    let side = Arc::new(RecorderSide::new());
    let wallet = FakeWallet::with(vec![h1]);
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(Chain::Regtest, side.clone(), None, tx, clock_fixed(0), None);
    rt.startup(&wallet).unwrap();
    assert_eq!(side.inner.lock().unwrap().extend_calls, 0);

    let added = rt.mark_address_used(&wallet, false, 5).unwrap();
    let h2 = Hash160::of(&[0x45u8; 20]);
    assert_eq!(
        added,
        vec![WatchElement::Hash160(h2)],
        "only the new element is reported"
    );

    let s = side.inner.lock().unwrap();
    assert_eq!(s.extend_calls, 1, "the grown set reaches the SPV side once");
    assert_eq!(s.last_extend.as_ref().unwrap().hash160s, vec![h1, h2]);
    drop(s);
    assert_eq!(
        rt.watch().hash160s,
        vec![h1, h2],
        "the runtime's watch set grew"
    );
}

// ---------------------------------------------------------------------------
// (c) SPV events → ledger facts

#[test]
fn spv_events_reach_the_ledger() {
    let h = Hash160::of(&[7u8; 20]);
    let (dir, ledger) = make_ledger("events", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, mut rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    );

    let tx1 = fund_tx(&h, 1_000, 1);
    let t1 = tx1.txid();
    let tx2 = fund_tx(&h, 2_000, 2);
    let t2 = tx2.txid();

    // tip 100, ChainLock'd
    rt.on_event(SpvEvent::Tip {
        height: 100,
        hash: Hash256::of(&[1u8; 32]),
        pow_verified_through: 100,
        chainlocked_height: Some(100),
        agreed: true,
    })
    .unwrap();
    // relayed by one peer, then a second ⇒ Unverified → Pending
    rt.on_event({
        let __x162 = tx1.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 1,
        }
    })
    .unwrap();
    status_is(&path, &t1, TxStatus::Unverified);
    rt.on_event({
        let __x162 = tx1.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();
    status_is(&path, &t1, TxStatus::Pending);
    // instant-locked while pending ⇒ Instant; mined by the scan ⇒ Confirmed
    rt.on_event(SpvEvent::Locked { txid: t1 }).unwrap();
    status_is(&path, &t1, TxStatus::Instant);
    rt.on_event({
        let __x162 = tx1;
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 101,
            block_hash: Hash256::of(&[2u8; 32]),
        }
    })
    .unwrap();
    status_is(&path, &t1, TxStatus::Confirmed);
    // a second tx of ours loses to a rival ⇒ Conflicted
    rt.on_event({
        let __x162 = tx2.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();
    status_is(&path, &t2, TxStatus::Pending);
    rt.on_event(SpvEvent::Conflict { txid: t2, by: t1 })
        .unwrap();
    status_is(&path, &t2, TxStatus::Conflicted);
    // a reorg above height 100 rolls tx1 back to Pending; the new tip
    // settles it (tx1 stays Pending until re-scanned/re-mined)
    rt.on_event(SpvEvent::Reorg { fork_height: 100 }).unwrap();
    status_is(&path, &t1, TxStatus::Pending);
    rt.on_event(SpvEvent::Tip {
        height: 101,
        hash: Hash256::of(&[3u8; 32]),
        pow_verified_through: 101,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();
    status_is(&path, &t1, TxStatus::Pending);
    status_is(&path, &t2, TxStatus::Conflicted);
    assert_eq!(rt.tip().height, 101);

    // The API stream carried the same facts: tips with the right flags,
    // sync progress, and one balance movement per ledger fact applied.
    let evs = {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut out = Vec::new();
        runtime.block_on(async {
            while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                out.push(ev);
            }
        });
        out
    };
    let tips: Vec<_> = evs
        .iter()
        .filter(|e| matches!(e, Event::Tip { .. }))
        .collect();
    assert!(tips.iter().any(|e| matches!(
        e,
        Event::Tip {
            height: 100,
            chainlocked: true,
            ..
        }
    )));
    assert!(tips.iter().any(|e| matches!(
        e,
        Event::Tip {
            height: 101,
            chainlocked: false,
            ..
        }
    )));
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Sync(p) if p.phase == SyncPhase::SteadyState))
    );
    let balances = evs
        .iter()
        .filter(|e| matches!(e, Event::BalanceChanged(_)))
        .count();
    assert!(
        balances >= 9,
        "each applied ledger fact moves the balance once: got {balances}"
    );
}

// ---------------------------------------------------------------------------
// (d) 48 h drop

#[test]
fn own_txs_drop_after_48h() {
    const T0: u64 = 1_000_000;
    let h = Hash160::of(&[7u8; 20]);
    let (dir, ledger) = make_ledger("drop", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let clock = Arc::new(AtomicU64::new(T0));
    let clock_for_rt = clock.clone();
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        Box::new(move || clock_for_rt.load(Ordering::SeqCst)),
        Some(ledger),
    );

    // a relay restarts the 48 h drop clock …
    let tx1 = fund_tx(&h, 1_000, 1);
    let t1 = tx1.txid();
    rt.register_own(&tx1).unwrap();
    status_is(&path, &t1, TxStatus::Pending);
    assert!(rt.own().is_tracked(t1));
    rt.on_event({
        let __x162 = tx1.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 1,
        }
    })
    .unwrap();
    // … and mining settles the tx before it can run out: it leaves the
    // rebroadcast set. (The per-connection rebroadcast this test used to
    // drive — "every new connection re-sends every unmined own tx" — was
    // the dead `on_new_peer` seam, removed by P6-W13: the 10-min
    // `spv_rebroadcast_if_due` timer replaces it and is pinned by the
    // driver tests.)
    rt.on_event({
        let __x162 = tx1;
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 50,
            block_hash: Hash256::of(&[9u8; 32]),
        }
    })
    .unwrap();
    status_is(&path, &t1, TxStatus::Confirmed);
    assert!(
        !rt.own().is_tracked(t1),
        "a mined own tx leaves the rebroadcast set"
    );

    // an unconfirmed own tx unseen for 48 h is dropped (terminal)
    let tx2 = fund_tx(&h, 2_000, 2);
    let t2 = tx2.txid();
    rt.register_own(&tx2).unwrap();
    status_is(&path, &t2, TxStatus::Pending);
    clock.store(T0 + OWN_DROP_SECS + 1, Ordering::SeqCst);
    let dropped = rt.tick().unwrap();
    assert_eq!(dropped, vec![t2]);
    status_is(&path, &t2, TxStatus::Dropped);
    assert!(rt.own().is_empty());
}

// ---------------------------------------------------------------------------
// (d2) P6-X01 (closing-review finding 103): record before the broadcast,
// announce after it, undo when the network did not take it.

fn status_on_disk(path: &Path, txid: &Txid) -> Option<TxStatus> {
    Ledger::open(path, Params::REGTEST)
        .expect("ledger open")
        .status_of(txid)
        .expect("status_of")
}

#[test]
fn p6_x01_record_announce_and_undo_on_the_runtime() {
    let h = Hash160::of(&[8u8; 20]);
    let (dir, ledger) = make_ledger("x01-record", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, mut rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    );
    let events = |rx: &mut broadcast::Receiver<Event>| {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            out.push(e);
        }
        out
    };

    // The record: on disk and in the registry at once, with no event (the
    // send is not announced before its broadcast returned).
    let tx1 = fund_tx(&h, 1_000, 1);
    let t1 = tx1.txid();
    assert!(rt.record_own(&tx1).unwrap(), "a new record");
    assert_eq!(status_on_disk(&path, &t1), Some(TxStatus::Pending));
    assert!(rt.own().is_tracked(t1));
    assert!(
        events(&mut rx).is_empty(),
        "the record alone emits no event"
    );
    assert!(!rt.record_own(&tx1).unwrap(), "known the second time");

    // The broadcast returned: the balance and the row are announced.
    rt.announce_own(&tx1).unwrap();
    let evs = events(&mut rx);
    assert!(
        matches!(evs.first(), Some(Event::BalanceChanged(_))),
        "{evs:?}"
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::TxChanged(s) if s.txid == t1)),
        "{evs:?}"
    );

    // The network did not take it: no row, not in the rebroadcast set, and
    // no TxChanged was ever emitted for it. A later announce (a queued
    // replay) does not bring it back.
    let tx2 = fund_tx(&h, 2_000, 2);
    let t2 = tx2.txid();
    assert!(rt.record_own(&tx2).unwrap());
    rt.undo_own(t2).unwrap();
    assert_eq!(status_on_disk(&path, &t2), None, "the record is undone");
    assert!(!rt.own().is_tracked(t2));
    rt.announce_own(&tx2).unwrap();
    assert_eq!(status_on_disk(&path, &t2), None);
    assert!(!rt.own().is_tracked(t2));
    assert!(
        !events(&mut rx)
            .iter()
            .any(|e| matches!(e, Event::TxChanged(s) if s.txid == t2)),
        "an undone send never reaches Activity"
    );

    // A peer relayed it: the network knows the tx, so the undo keeps it.
    let tx3 = fund_tx(&h, 3_000, 3);
    let t3 = tx3.txid();
    assert!(rt.record_own(&tx3).unwrap());
    rt.on_event({
        let __x162 = tx3.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 1,
        }
    })
    .unwrap();
    rt.undo_own(t3).unwrap();
    assert_eq!(status_on_disk(&path, &t3), Some(TxStatus::Pending));
    assert!(rt.own().is_tracked(t3), "it stays in the rebroadcast set");
}

// ---------------------------------------------------------------------------
// (d3) P6-X26: the rebroadcast registry follows the ledger.

/// The undo of a checked-out runtime's send lands on the db alone: the row
/// goes, the runtime's registry entry stays behind (what `spv_undo_own` did
/// before P6-X26).
fn undo_behind_the_registry(path: &Path, txid: Txid) {
    Ledger::open(path, Params::REGTEST)
        .expect("ledger open")
        .apply(&LedgerEvent::OwnBroadcastUndone { txid })
        .expect("undo applies");
    assert_eq!(status_on_disk(path, &txid), None, "the row is gone");
}

/// P6-X26 (a1F F1): a retry of an undone send builds the SAME txid (nlocktime
/// 0, the reused change address). With a registry entry left behind,
/// `record_own` read the tx as known and wrote nothing: the retry went out
/// with no row and no hold on its inputs. The row decides now. Red on
/// 467e7d1b: the second record returns `false` and writes no row.
#[test]
fn p6_x26_record_writes_a_missing_row_even_when_the_registry_holds_the_tx() {
    let h = Hash160::of(&[11u8; 20]);
    let (dir, ledger) = make_ledger("x26-record", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    );
    let tx1 = fund_tx(&h, 1_000, 1);
    let t1 = tx1.txid();
    assert!(rt.record_own(&tx1).unwrap(), "a new record");
    undo_behind_the_registry(&path, t1);
    assert!(rt.own().is_tracked(t1), "the leftover registry entry");

    assert!(
        rt.record_own(&tx1).unwrap(),
        "a missing row makes it a new record (a failed broadcast undoes it)"
    );
    assert_eq!(status_on_disk(&path, &t1), Some(TxStatus::Pending));
    assert!(rt.own().is_tracked(t1));
    assert!(!rt.record_own(&tx1).unwrap(), "known once its row is there");
}

/// P6-X26 (a1F F1): the 48 h sweep meets an entry whose row is gone. `on_drop`
/// answered `UnknownTx` and the `?` left before `own.drop`: every later tick
/// failed at that id, and the ids after it were never dropped. Now the entry
/// just leaves the registry, and one bad id never stops the rest of the due
/// list. Red on 467e7d1b: the first `tick` errs.
#[test]
fn p6_x26_tick_skips_a_rowless_entry_and_drops_the_rest() {
    const T0: u64 = 1_000_000;
    let h = Hash160::of(&[12u8; 20]);
    let (dir, ledger) = make_ledger("x26-tick", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let clock = Arc::new(AtomicU64::new(T0));
    let clock_for_rt = clock.clone();
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        Box::new(move || clock_for_rt.load(Ordering::SeqCst)),
        Some(ledger),
    );

    // One undone send left in the registry among three live ones.
    let gone = fund_tx(&h, 1_000, 1);
    let live = [
        fund_tx(&h, 2_000, 2),
        fund_tx(&h, 3_000, 3),
        fund_tx(&h, 4_000, 4),
    ];
    rt.register_own(&gone).unwrap();
    for t in &live {
        rt.register_own(t).unwrap();
    }
    undo_behind_the_registry(&path, gone.txid());
    clock.store(T0 + OWN_DROP_SECS + 1, Ordering::SeqCst);
    let mut dropped = rt.tick().expect("a row-less entry is no error");
    dropped.sort_by_key(|id| *id.as_bytes());
    let mut want: Vec<Txid> = live.iter().map(RawTx::txid).collect();
    want.sort_by_key(|id| *id.as_bytes());
    assert_eq!(dropped, want, "every live send is dropped");
    for t in &live {
        status_is(&path, &t.txid(), TxStatus::Dropped);
    }
    assert!(rt.own().is_empty(), "the row-less entry left the registry");

    // A row the ledger refuses to drop (already Dropped on disk) is reported,
    // but only after the rest of the due list ran.
    let t1 = T0 + OWN_DROP_SECS + 1;
    let bad = fund_tx(&h, 5_000, 5);
    let next = fund_tx(&h, 6_000, 6);
    rt.register_own(&bad).unwrap();
    rt.register_own(&next).unwrap();
    Ledger::open(&path, Params::REGTEST)
        .expect("ledger open")
        .apply(&LedgerEvent::Dropped { txid: bad.txid() })
        .expect("drop applies");
    clock.store(t1 + OWN_DROP_SECS + 1, Ordering::SeqCst);
    assert!(rt.tick().is_err(), "the refused id is reported");
    status_is(&path, &next.txid(), TxStatus::Dropped);
    assert!(
        !rt.own().is_tracked(next.txid()),
        "the next id was still dropped"
    );
}

// ---------------------------------------------------------------------------
// (d) mark_address_used takes the runtime lock once (P6-G09, finding 058)

/// `spv_mark_address_used` must hold the slot mutex exactly ONCE. On the
/// unfixed code it called `SpvRuntime::mark_address_used(&RuntimeWatch, ..)`
/// inside `with_runtime`, and `RuntimeWatch::mark_used`/`watch` re-entered
/// `with_runtime` on the same thread: a deadlock on the non-reentrant slot
/// that would freeze the GUI (there was no caller yet; the address list and
/// consolidation cards are the first).
///
/// The mark runs on a spawned thread; a 5 s `recv_timeout` bounds the wait.
/// Unfixed, the thread parks on the lock and this fails on the timeout
/// (run alone on main for the red — with `--nocapture` and a `timeout`
/// wrapper: the parked thread keeps the slot, so Core's teardown also
/// hangs on it and the process never exits). Fixed, the Ok carries the
/// grown elements. A real
/// regtest Core in a temp dir with a fresh wallet (no imported keys, no
/// ledger utxos): the mark at external index `gap + 1` (51) grows the
/// external window 0..50 → 0..101, internal stays 0..50 — 101 + 50 = 151
/// hash160s, all "added" against the lazy-built runtime's empty watch.
#[tokio::test]
async fn spv_mark_address_used_takes_the_runtime_lock_once() {
    let dir = temp_dir("markused");
    let cfg = CoreConfig {
        data_dir: dir,
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));

    // RecorderSide's `extend_watch` records the call and returns Ok — the
    // no-op side the mark grows through.
    let side = Arc::new(RecorderSide::new());
    rl_core::set_spv_side(side.clone()).unwrap_or_else(|e| panic!("set_spv_side: {e}"));

    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        // What `LiveDriver::mark_address_used` wraps.
        let res = rl_core::spv_mark_address_used(false, 51);
        let _ = tx.send(res);
    });
    let added = rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|e| {
            panic!(
                "spv_mark_address_used did not return within 5 s \
                 (slot re-entry deadlock?): {e:?}"
            )
        })
        .unwrap_or_else(|e| panic!("spv_mark_address_used failed: {e}"));
    assert_eq!(
        added.len(),
        151,
        "the caller gets every element the growth added"
    );
    assert!(
        added
            .iter()
            .all(|el| matches!(el, WatchElement::Hash160(_))),
        "a fresh wallet's growth is hashes only"
    );
    let s = side.inner.lock().unwrap();
    assert_eq!(s.extend_calls, 1, "the grown set reaches the SPV side once");
    assert_eq!(
        s.last_extend.as_ref().unwrap().hash160s.len(),
        151,
        "the side receives the grown set"
    );
    drop(s);
    handle.join().unwrap();
    core.stop();
}

// ---------------------------------------------------------------------------
// (e) P6-X79: a send that lost a double spend

/// Our send over `coins` (vout 0 each): pays `value` to a stranger and, with
/// `change`, that much to `change_to`.
fn x79_spend(coins: &[&RawTx], value: u64, change: Option<(u64, &Hash160)>) -> RawTx {
    let mut outputs = vec![TxOut {
        value,
        script: p2pkh_script(&Hash160::of(&[0x55u8; 20])),
    }];
    if let Some((v, h)) = change {
        outputs.push(TxOut {
            value: v,
            script: p2pkh_script(h),
        });
    }
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: coins
            .iter()
            .map(|c| TxIn {
                prev_out: OutPoint {
                    txid: c.txid(),
                    vout: 0,
                },
                script_sig: Vec::new(),
                sequence: 0xffff_ffff,
            })
            .collect(),
        outputs,
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// The coin `(txid, 0)`'s spender, read through a second connection.
fn x79_spent_by(path: &Path, txid: Txid) -> Option<Txid> {
    Ledger::open(path, Params::REGTEST)
        .expect("ledger open")
        .utxos()
        .expect("utxos")
        .into_iter()
        .find(|v| v.txid == txid && v.vout == 0)
        .expect("coin row")
        .spent_by
        .map(|(t, _)| t)
}

fn x79_drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

/// P6-X79 item 1, a regtest double spend on the runtime: our send T spends
/// coins A and B; a competing T' spending A only is mined by the scan. T is
/// Conflicted by that one `Mined` apply, B is free at once, T leaves the
/// rebroadcast registry (never re-sent, nothing for the 48 h drop) and the
/// stream shows T's new state. Red before P6-X79: T stayed Pending and
/// tracked, B held by T, no `TxChanged` for T.
#[test]
fn p6_x79_a_mined_double_spend_settles_the_lost_send_at_once() {
    const T0: u64 = 1_000_000;
    let h = Hash160::of(&[0x79u8; 20]);
    let (dir, ledger) = make_ledger("x79-lost", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, mut rx) = broadcast::channel::<Event>(256);
    let clock = Arc::new(AtomicU64::new(T0));
    let clock_for_rt = clock.clone();
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        Box::new(move || clock_for_rt.load(Ordering::SeqCst)),
        Some(ledger),
    );
    rt.on_event(SpvEvent::Tip {
        height: 100,
        hash: Hash256::of(&[1u8; 32]),
        pow_verified_through: 100,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();
    let a = fund_tx(&h, 5_000, 0x71);
    let b = fund_tx(&h, 3_000, 0x72);
    for coin in [&a, &b] {
        rt.on_event({
            let __x162 = coin.clone();
            SpvEvent::ScanTx {
                txid: __x162.txid(),
                tx: __x162,
                height: 100,
                block_hash: Hash256::of(&[1u8; 32]),
            }
        })
        .unwrap();
    }
    let t = x79_spend(&[&a, &b], 7_900, None);
    rt.register_own(&t).unwrap();
    assert!(rt.own().is_tracked(t.txid()));
    assert_eq!(x79_spent_by(&path, b.txid()), Some(t.txid()));
    x79_drain(&mut rx);

    // The other spend of A lands in a block.
    let rival = x79_spend(&[&a], 4_900, None);
    rt.on_event({
        let __x162 = rival.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 101,
            block_hash: Hash256::of(&[2u8; 32]),
        }
    })
    .unwrap();

    status_is(&path, &t.txid(), TxStatus::Conflicted);
    status_is(&path, &rival.txid(), TxStatus::Confirmed);
    assert_eq!(x79_spent_by(&path, a.txid()), Some(rival.txid()));
    assert_eq!(x79_spent_by(&path, b.txid()), None, "B is free at once");
    assert!(
        !rt.own().is_tracked(t.txid()),
        "a lost send leaves the rebroadcast registry"
    );
    let evs = x79_drain(&mut rx);
    assert!(
        evs.iter().any(|e| matches!(
            e,
            Event::TxChanged(s)
                if s.txid == t.txid() && s.status == rl_core::api::TxStatus::Conflicted
        )),
        "the stream shows the lost send's new state: {evs:?}"
    );

    // 48 h on: nothing to drop, no error.
    clock.store(T0 + OWN_DROP_SECS + 1, Ordering::SeqCst);
    assert_eq!(rt.tick().expect("no refused drop"), Vec::<Txid>::new());
    status_is(&path, &t.txid(), TxStatus::Conflicted);
}

/// P6-X79: a send already Conflicted on disk that the registry still holds
/// (written behind the runtime) is a settled entry: the 48 h sweep takes it
/// out of the registry without an error, and the sends due beside it still
/// drop. Red before P6-X79: the ledger refused its drop and the sweep
/// reported that error on every tick.
#[test]
fn p6_x79_tick_settles_a_conflicted_entry_quietly() {
    const T0: u64 = 1_000_000;
    let h = Hash160::of(&[0x7au8; 20]);
    let (dir, ledger) = make_ledger("x79-tick", &h);
    let path = dir.join("wallet.sqlite");
    let side = Arc::new(RecorderSide::new());
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let clock = Arc::new(AtomicU64::new(T0));
    let clock_for_rt = clock.clone();
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        Box::new(move || clock_for_rt.load(Ordering::SeqCst)),
        Some(ledger),
    );
    let lost = fund_tx(&h, 1_000, 0x73);
    let live = fund_tx(&h, 2_000, 0x74);
    rt.register_own(&lost).unwrap();
    rt.register_own(&live).unwrap();
    Ledger::open(&path, Params::REGTEST)
        .expect("ledger open")
        .apply(&LedgerEvent::Conflict {
            txid: lost.txid(),
            by: live.txid(),
        })
        .expect("conflict applies");
    clock.store(T0 + OWN_DROP_SECS + 1, Ordering::SeqCst);
    let dropped = rt.tick().expect("a Conflicted entry is no error");
    assert_eq!(dropped, vec![live.txid()]);
    status_is(&path, &lost.txid(), TxStatus::Conflicted);
    status_is(&path, &live.txid(), TxStatus::Dropped);
    assert!(rt.own().is_empty(), "both entries left the registry");
}

/// P6-X79 item 3 on the runtime: a peer's double-spend report keeps the
/// send's own change out of coin selection while the send stays Pending and
/// tracked (its coins held, the balances unchanged). Red before P6-X79: no
/// such mark existed and the change stayed selectable.
#[test]
fn p6_x79_a_reported_double_spend_keeps_its_change_out_of_selection() {
    let h = Hash160::of(&[0x7bu8; 20]);
    let chg = Hash160::of(&[0x7cu8; 20]);
    let (dir, ledger) = make_ledger("x79-report", &h);
    let path = dir.join("wallet.sqlite");
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address)\
             VALUES (0, 1, 0, ?1)",
            rusqlite::params![Address::p2pkh(chg).display(&Params::REGTEST)],
        )
        .unwrap();
    let side = Arc::new(RecorderSide::new());
    let (tx, _rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        tx,
        clock_fixed(1_000_000),
        Some(ledger),
    );
    rt.on_event(SpvEvent::Tip {
        height: 100,
        hash: Hash256::of(&[1u8; 32]),
        pow_verified_through: 100,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();
    let a = fund_tx(&h, 5_000, 0x75);
    rt.on_event({
        let __x162 = a.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 100,
            block_hash: Hash256::of(&[1u8; 32]),
        }
    })
    .unwrap();
    let t = x79_spend(&[&a], 3_000, Some((1_900, &chg)));
    rt.register_own(&t).unwrap();
    let selectable = |path: &Path| {
        Ledger::open(path, Params::REGTEST)
            .expect("ledger open")
            .selectable_utxos()
            .expect("selectable")
            .iter()
            .any(|v| v.txid == t.txid() && v.vout == 1)
    };
    let available = |path: &Path| {
        Ledger::open(path, Params::REGTEST)
            .expect("ledger open")
            .balances()
            .expect("balances")
            .available
    };
    assert!(selectable(&path), "precondition: the own change is offered");
    assert_eq!(available(&path), 1_900);

    rt.note_conflict_reported(t.txid()).unwrap();

    assert!(
        !selectable(&path),
        "the reported send's change is not offered"
    );
    status_is(&path, &t.txid(), TxStatus::Pending);
    assert!(rt.own().is_tracked(t.txid()), "the send stays tracked");
    assert_eq!(
        x79_spent_by(&path, a.txid()),
        Some(t.txid()),
        "A stays held"
    );
    assert_eq!(available(&path), 1_900, "the balances do not move");
}
