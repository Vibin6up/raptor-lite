//! P4-B1-F5 (decisions 2-5): hidden-tx confirmation from full blocks.
//!
//! No merkleblock carries a v3 tx of type 6-10 (Core `merkleblock.cpp`
//! 37-53), so an own future never reaches `Mined` through the scan; 48 h
//! after peers stop relaying it, `tick()` drops it and frees its inputs —
//! the balance goes too high and the next send picks spent coins. The fix
//! is an async pass beside `on_new_peer`: plan the unfetched heights
//! (decision 2's cursor), fetch each block, prove it against the stored
//! header (F4's `verify_full_block`), and confirm the waiting txs it
//! contains (decision 3).
//!
//! These unit tests drive that pass with a fake fetcher (decision 5):
//! - the own tx is `Mined` at the stored hash and its inputs stay spent;
//! - `tick` at +49 h keeps a hidden tx with unfetched heights;
//! - a bad root is ignored (the height stays unfetched for retry);
//! - an incoming tx is `Mined`;
//! - a restart finds one 100 blocks back (session-start floor);
//! - a normal tx makes no fetch;
//! - each height is fetched once per session.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::Event;
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, HiddenFetchError, MempoolPhase, ScanPhase, SpvError,
    SpvEvent, SpvRuntime, SpvSide,
};
use rl_core::{Chain, Params};
use rl_primitives::block::{Block, BlockHeader};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root_mutated;
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_wallet::ledger::{Ledger, TxStatus};
use rusqlite::OptionalExtension;
use tokio::sync::broadcast;

/// A 2021-style mocktime, far below this host's wall clock.
const T0: u32 = 1_614_369_600;

// ── fakes / fixtures ───────────────────────────────────────────────────────

/// A side that is never exercised: the tests feed `on_event` directly.
struct Side;

impl SpvSide for Side {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 0,
            hash: Hash256::ZERO,
            pow_verified_through: 0,
            forked_at: None,
            peers: 0,
            agreed: false,
        })
    }
    fn sml(&self, _tip: u64) -> Result<u64, SpvError> {
        Ok(0)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: None,
            live: false,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: 0,
            events: Vec::new(),
            withheld: Vec::new(),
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

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rl-hidden-catchup-{tag}-{}-{ts}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A minimal coinbase (no inputs, one output) — the txid is a merkle leaf
/// like any other; nothing here is consensus-checked (F4 proves the root).
fn coinbase(value: u64) -> RawTx {
    RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            script: vec![0x51],
            value,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn p2pkh(h: &Hash160) -> Vec<u8> {
    [0x76, 0xa9, 0x14]
        .into_iter()
        .chain(h.as_bytes().to_vec())
        .chain([0x88, 0xac])
        .collect()
}

/// A plain v2 payment to a p2pkh hash (relevant to a ledger that knows the
/// address).
fn pay_tx(h: &Hash160, value: u64) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([7; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            script: p2pkh(h),
            value,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A v3 type-7 "future" tx spending `fund`'s outpoint 0 to `h` — the shape
/// filtered blocks leave out (Core `merkleblock.cpp` 37-53). The payload is
/// a well-formed `FutureTx` (the ledger decodes its triggers on `Mined`).
fn future_tx(h: &Hash160, fund: &RawTx, value: u64, maturity: i32, lock_time: i32) -> RawTx {
    let payload = FutureTx {
        version: 1,
        maturity,
        lock_time,
        lock_output_index: 0,
        fee: 0,
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: Vec::new(),
        external_txid: Txid::ZERO,
        external_confirmations: 0,
        inputs_hash: Hash256::ZERO,
    };
    let mut e = Encoder::new();
    payload.encode(&mut e).unwrap();
    RawTx {
        version: 3,
        tx_type: 7,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: fund.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            script: p2pkh(h),
            value,
        }],
        nlocktime: 0,
        extra_payload: e.finish(),
    }
}

/// Headers at `base..=base+len(times)` where block `i` carries the
/// coinbase plus `extra[i]`, the stored merkle root being the TRUE root of
/// those txids — so F4's `verify_full_block` passes for honest blocks.
/// Returns the per-height hashes and the full blocks in the same order.
fn make_chain(
    tag: &str,
    base: u64,
    times: &[u32],
    extra: &[Vec<RawTx>],
) -> (PathBuf, Vec<Hash256>, Vec<Block>) {
    let dir = temp_dir(tag);
    let mut store = Store::open_cold(&dir, base).unwrap();
    let mut prev = Hash256::ZERO;
    let mut hashes = Vec::new();
    let mut blocks = Vec::new();
    for (i, t) in times.iter().enumerate() {
        let txs = std::iter::once(coinbase(1_000))
            .chain(extra[i].iter().cloned())
            .collect::<Vec<_>>();
        let txids: Vec<Hash256> = txs.iter().map(|tx| tx.txid()).collect();
        let (root, _mutated) = merkle_root_mutated(&txids);
        let h = BlockHeader {
            version: 0,
            prev_block: prev,
            merkle_root: root,
            time: *t,
            bits: 0,
            nonce: 0,
        };
        store.append(&h).unwrap();
        let block = Block {
            header: h,
            transactions: txs,
        };
        prev = h.hash();
        hashes.push(prev);
        blocks.push(block);
    }
    store.dat.flush().unwrap();
    drop(store);
    (dir, hashes, blocks)
}

fn new_ledger(tag: &str, h: &Hash160) -> (PathBuf, Ledger) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ledger = Ledger::create(&path, Params::REGTEST).unwrap();
    let addr = rl_core::Address::p2pkh(*h).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
            rusqlite::params![addr],
        )
        .unwrap();
    (path, ledger)
}

/// The decision-5 fake fetcher: serves prebuilt blocks by hash and counts
/// calls (the "each height is fetched once" assertion).
struct FakeFetcher {
    blocks: HashMap<Hash256, Result<Block, String>>,
    calls: Mutex<HashMap<Hash256, u32>>,
}

impl FakeFetcher {
    fn new(blocks: &[(&Block, &Hash256)]) -> Self {
        Self {
            blocks: blocks
                .iter()
                .map(|(b, h)| (**h, Ok((**b).clone())))
                .collect(),
            calls: Mutex::new(HashMap::new()),
        }
    }
    /// Give `hash`'s block an extra tx — its merkle root then no longer
    /// matches the stored header (the bad-root case, decision 3).
    fn corrupt_root(&mut self, hash: Hash256, extra: RawTx) {
        if let Some(Ok(b)) = self.blocks.get_mut(&hash) {
            b.transactions.push(extra);
        }
    }
    fn calls(&self, hash: Hash256) -> u32 {
        *self.calls.lock().unwrap().get(&hash).unwrap_or(&0)
    }
}

impl HiddenBlockFetcher for FakeFetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        *self.calls.lock().unwrap().entry(hash).or_insert(0) += 1;
        let entry = self.blocks.get(&hash).cloned();
        Box::pin(async move {
            match entry {
                Some(Ok(b)) => Ok(b),
                _ => Err(HiddenFetchError {
                    endpoint: format!("fake:{hash}"),
                    reason: "the fake has no such block (silent peer)".into(),
                }),
            }
        })
    }
}

fn tip(height: u64, hash: Hash256) -> SpvEvent {
    SpvEvent::Tip {
        height,
        hash,
        pow_verified_through: height,
        chainlocked_height: None,
    }
}

/// `transactions` row for `txid`: (status, height, block_hash).
fn tx_row(l: &Ledger, txid: &Txid) -> (TxStatus, Option<u64>, Option<Hash256>) {
    let status = l.status_of(txid).unwrap().unwrap();
    let (height, bh): (Option<i64>, Option<Vec<u8>>) = l
        .db()
        .conn()
        .query_row(
            "SELECT height, block_hash FROM transactions WHERE txid = ?1",
            rusqlite::params![txid.as_bytes().to_vec()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let bh = bh.and_then(|b| {
        let mut arr = [0u8; 32];
        if b.len() == 32 {
            arr.copy_from_slice(&b);
            Some(Hash256::from_stored(arr))
        } else {
            None
        }
    });
    (status, height.map(|h| h as u64), bh)
}

/// The `spent_by_txid` of our funding utxo (None = the input is free again).
fn spent_by(l: &Ledger, funding: &RawTx) -> Option<Txid> {
    let b: Option<Vec<u8>> = l
        .db()
        .conn()
        .query_row(
            "SELECT spent_by_txid FROM utxos WHERE txid = ?1 AND vout = 0",
            rusqlite::params![funding.txid().as_bytes().to_vec()],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    b.and_then(|v| {
        let mut arr = [0u8; 32];
        if v.len() == 32 {
            arr.copy_from_slice(&v);
            Some(Txid::from_stored(arr))
        } else {
            None
        }
    })
}

// ── the tests (decision 5) ─────────────────────────────────────────────────

#[test]
fn an_own_hidden_tx_is_mined_at_the_stored_hash_and_its_inputs_stay_spent() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hc-own-w", &h160);
    let funding = pay_tx(&h160, 1_000_000);
    let future = future_tx(&h160, &funding, 900_000, 3, -1);
    // Chain 0..=3; the hidden tx sits in block 3.
    let (dir, hashes, blocks) = make_chain(
        "hc-own",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![future.clone()]],
    );
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    // Funding confirmed at height 1 (the scan path — a normal tx).
    rt.on_event(SpvEvent::ScanTx {
        tx: funding.clone(),
        height: 1,
        block_hash: hashes[1],
    })
    .unwrap();
    rt.on_event(tip(2, hashes[2])).unwrap();

    // Our future broadcast at tip 2: Unverified + hidden_start = 2.
    rt.register_own(&future).unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    // Decision 2: the range runs from the first-sight tip (2) to the tip
    // (3), each stored header fetched at most once per session.
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(2, hashes[2]), (3, hashes[3])],
        "one cursor, from first sight to the tip"
    );

    let fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(fake.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 1, "exactly the one waiting tx it contains");

    // Mined at the STORED header's height and hash (decision 3).
    let (status, height, bh) = {
        let l = rt.ledger().unwrap();
        tx_row(l, &future.txid())
    };
    assert_eq!(status, TxStatus::Confirmed, "the own future is Mined");
    assert_eq!(height, Some(3), "at the stored height");
    assert_eq!(bh, Some(hashes[3]), "at the stored block hash");

    // Its inputs stay spent — the money-path guarantee (F5 body).
    let l = rt.ledger().unwrap();
    assert_eq!(
        spent_by(l, &funding),
        Some(future.txid()),
        "the funding input stays marked spent after the confirm"
    );
    // The rebroadcast registry dropped it (mined), and a re-plan finds
    // nothing left to fetch.
    assert!(
        !rt.own().is_tracked(future.txid()),
        "mined own tx leaves the registry"
    );
    assert!(
        rt.plan_hidden_catchup().unwrap().heights.is_empty(),
        "no waiting tx → no fetch"
    );
}

/// A tiny block_on for the fake's already-resolved future.
fn block_on<F: Future + std::marker::Unpin>(fut: F) -> F::Output {
    use std::task::{Context, Poll, Wake, Waker};
    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }
    let waker = Waker::from(Arc::new(Noop));
    let mut cx = Context::from_waker(&waker);
    let mut poll = std::pin::pin!(fut);
    loop {
        match poll.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[test]
fn tick_at_49h_keeps_a_hidden_tx_with_unfetched_heights() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hc-keep-w", &h160);
    let future = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, _blocks) = make_chain(
        "hc-keep",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![]],
    );
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir);

    rt.on_event(tip(2, hashes[2])).unwrap();
    rt.register_own(&future).unwrap(); // Unverified, hidden_start = 2
    rt.on_event(tip(3, hashes[3])).unwrap();

    // The fetcher is silent (no blocks served): the heights stay
    // unfetched. 49 h later the 48 h drop window is open — the tx must
    // survive because its heights are unfetched (decision 4).
    assert_eq!(
        rt.plan_hidden_catchup().unwrap().heights,
        vec![(2, hashes[2]), (3, hashes[3])]
    );
    clock.store(49 * 3600, Ordering::Relaxed);
    let dropped = rt.tick().unwrap();
    assert!(
        dropped.is_empty(),
        "unfetched heights protect the tx from the drop"
    );
    let l = rt.ledger().unwrap();
    let (status, _, _) = tx_row(l, &future.txid());
    assert_eq!(status, TxStatus::Pending, "still unmined, not Dropped");
    // And it stays protected on later ticks too (not a one-shot guard).
    assert!(rt.tick().unwrap().is_empty());
}

#[test]
fn a_bad_root_is_ignored_and_the_height_stays_for_retry() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hc-badroot-w", &h160);
    let future = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hc-badroot",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![future.clone()]],
    );
    // Corrupt block 3's root (an extra tx): verify_full_block must reject
    // it — a failed check never confirms, the height retries.
    let mut fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    fake.corrupt_root(hashes[3], pay_tx(&h160, 500));
    let fake = Arc::new(fake);

    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_hidden_fetcher(Some(fake.clone()));

    rt.on_event(tip(2, hashes[2])).unwrap();
    rt.register_own(&future).unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(plan.heights, vec![(2, hashes[2]), (3, hashes[3])]);
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(fake.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 0, "a root that fails the proof confirms nothing");

    let l = rt.ledger().unwrap();
    let (status, height, _) = tx_row(l, &future.txid());
    assert_eq!(status, TxStatus::Pending, "the bad block changed nothing");
    assert_eq!(height, None);

    // Height 2 was proven (it holds no waiting tx but a valid root): it is
    // fetched once and not re-planned; height 3 stays for retry.
    assert_eq!(fake.calls(hashes[2]), 1);
    let again = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        again.heights,
        vec![(3, hashes[3])],
        "only the unproven height remains"
    );

    // A repaired peer serving the honest block then confirms it.
    let fake2 = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let b3 = block_on(fake2.fetch(hashes[3])).unwrap();
    let confirmed = rt
        .apply_hidden_catchup(&[(3, hashes[3], Some(b3))])
        .unwrap();
    assert_eq!(confirmed, 1);
    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &future.txid());
    assert_eq!(status, TxStatus::Confirmed);
    assert_eq!((height, bh), (Some(3), Some(hashes[3])));
}

#[test]
fn an_incoming_hidden_tx_is_mined() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hc-in-w", &h160);
    // Someone else's future pays us: it is NOT ours (no register_own) — a
    // peer relay (2 peers ⇒ Pending) is what puts it in the ledger.
    let incoming = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hc-in",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![incoming.clone()]],
    );
    let fake = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_hidden_fetcher(Some(fake.clone()));

    rt.on_event(tip(2, hashes[2])).unwrap();
    rt.on_event(SpvEvent::Seen {
        tx: incoming.clone(),
        peers: 2,
    })
    .unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(plan.heights, vec![(2, hashes[2]), (3, hashes[3])]);
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(fake.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 1, "the incoming hidden tx is confirmed");

    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(status, TxStatus::Confirmed, "incoming → Mined");
    assert_eq!((height, bh), (Some(3), Some(hashes[3])));
}

#[test]
fn a_restart_finds_one_100_blocks_back() {
    let h160 = Hash160::from_stored([9; 20]);
    let incoming = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let times: Vec<u32> = (0..=105).map(|i| T0 + i).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); 106];
    extra[5] = vec![incoming.clone()]; // mined 100 blocks before the restart tip
    let (dir, hashes, blocks) = make_chain("hc-restart", 0, &times, &extra);

    // Session A: the tx is relayed at tip 5 and the process dies before
    // any confirm (the row persists as Pending).
    let (_path, ledger_a) = new_ledger("hc-restart-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt_a = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_a),
    )
    .with_chain_dir(dir.clone());
    rt_a.on_event(tip(5, hashes[5])).unwrap();
    rt_a.on_event(SpvEvent::Seen {
        tx: incoming.clone(),
        peers: 2,
    })
    .unwrap();
    drop(rt_a);

    // Session B: a fresh process (no hidden_start — the first-sight tips
    // are gone) opens the same ledger and chain dir; the floor is
    // max(birthday, tip − 1440) (decision 2) → the tx 100 blocks back is
    // in range.
    let ledger_b = Ledger::open(&_path, Params::REGTEST).unwrap();
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let c = Arc::clone(&clock);
    let mut rt_b = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_b),
    )
    .with_chain_dir(dir.clone())
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));
    rt_b.on_event(tip(105, hashes[105])).unwrap();

    let plan = rt_b.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights.len(),
        106,
        "the session-start floor covers the 48 h window (here: the whole short chain)"
    );
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, Some(blocks[*h as usize].clone())))
        .collect();
    let confirmed = rt_b.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 1);

    let l = rt_b.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(
        status,
        TxStatus::Confirmed,
        "the restart found the 100-blocks-old tx"
    );
    assert_eq!(
        (height, bh),
        (Some(5), Some(hashes[5])),
        "at its stored height and hash"
    );
}

#[test]
fn a_normal_tx_makes_no_fetch() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hc-normal-w", &h160);
    let normal_own = pay_tx(&h160, 500_000);
    let normal_in = pay_tx(&h160, 300_000);
    let (dir, hashes, blocks) = make_chain(
        "hc-normal",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![]],
    );
    let fake = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_hidden_fetcher(Some(fake.clone()));

    rt.on_event(tip(2, hashes[2])).unwrap();
    rt.register_own(&normal_own).unwrap();
    rt.on_event(SpvEvent::Seen {
        tx: normal_in.clone(),
        peers: 2,
    })
    .unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert!(
        plan.heights.is_empty(),
        "normal txs (visible in every merkleblock) never cause a fetch"
    );
    assert_eq!(fake.calls(hashes[2]), 0);
    assert_eq!(fake.calls(hashes[3]), 0);
}

#[test]
fn each_height_is_fetched_once_per_session() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hc-once-w", &h160);
    let funding = pay_tx(&h160, 2_000_000);
    let own_hidden = future_tx(&h160, &funding, 900_000, 3, -1);
    let in_hidden = future_tx(&h160, &pay_tx(&h160, 1_000_000), 700_000, 5, -1);
    let (dir, hashes, blocks) = make_chain(
        "hc-once",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[
            vec![],
            vec![],
            vec![in_hidden.clone()],
            vec![own_hidden.clone()],
        ],
    );
    let fake = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_hidden_fetcher(Some(fake.clone()));

    // Both waiting txs were first sighted at tip 2 — ONE shared cursor.
    rt.on_event(tip(2, hashes[2])).unwrap();
    rt.register_own(&own_hidden).unwrap();
    rt.on_event(SpvEvent::Seen {
        tx: in_hidden.clone(),
        peers: 2,
    })
    .unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(plan.heights, vec![(2, hashes[2]), (3, hashes[3])]);
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(fake.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        confirmed, 2,
        "both waiting txs confirmed from the two blocks"
    );

    // A second plan (tip unchanged) fetches nothing new.
    assert!(rt.plan_hidden_catchup().unwrap().heights.is_empty());
    assert_eq!(fake.calls(hashes[2]), 1, "height 2 fetched exactly once");
    assert_eq!(fake.calls(hashes[3]), 1, "height 3 fetched exactly once");

    let l = rt.ledger().unwrap();
    assert_eq!(tx_row(l, &own_hidden.txid()).0, TxStatus::Confirmed);
    assert_eq!(tx_row(l, &in_hidden.txid()).0, TxStatus::Confirmed);
}
