//! P4-B1-F5 (decisions 2-5): hidden-tx confirmation from full blocks.
//!
//! No merkleblock carries a v3 tx of type 6-10 (Core `merkleblock.cpp`
//! 37-53), so an own future never reaches `Mined` through the scan; 48 h
//! after peers stop relaying it, `tick()` drops it and frees its inputs —
//! the balance goes too high and the next send picks spent coins. The fix
//! is an async pass beside `spv_rebroadcast_if_due`: plan the unfetched
//! heights (decision 2's cursor), fetch each block, prove it against
//! the stored header (F4's `verify_full_block`), and confirm the waiting
//! txs it contains (decision 3).
//!
//! These unit tests drive that pass with a fake fetcher (decision 5):
//! - the own tx is `Mined` at the stored hash and its inputs stay spent;
//! - `tick` at +49 h keeps a hidden tx with unfetched heights;
//! - a bad root is ignored (the height stays unfetched for retry);
//! - an incoming tx is `Mined`;
//! - a restart finds one 100 blocks back (range from the stored first sight);
//! - a normal tx makes no fetch;
//! - each height is fetched once per session.
//!
//! P4-B1-F6 (full blocks for short catch-ups) adds the full-block tail of
//! the scan range `(scanned_height, tip]` — frozen at scan start, capped
//! at the 360-block window — to the same one plan, and books any hidden
//! tx it holds that pays a watched hash160 (plain P2PKH or the P2PKH
//! prefix of an asset script) or spends a watched outpoint:
//! - an incoming future 3 blocks back is found and `Mined`;
//! - one beyond the window is not fetched; the one warning names the
//!   unchecked range and `restore --fast` (Electrum);
//! - a hidden tx paying someone else is ignored;
//! - a normal tx in a fetched block is not applied twice;
//! - a height that's in both plans is fetched once;
//! - a block that fails verification is ignored and retried;
//! - a hidden asset payment (P2PKH prefix of an asset script) is found.
//!
//! P4-B1-F8 (full blocks in batches over one connection) makes the
//! catch-up fetch its plan in batches of 16 (one connection per batch):
//! - the batch path books the same events as the one-by-one path (a
//!   19-height tail = two chunks, a payment per chunk);
//! - a corrupt block from the batch path fails `verify_full_block`,
//!   stays unfetched for the next pass, and its batchmates still book.
//!
//! P4-B1-F9 (an own hidden tx looked for from its first sight) bounds a
//! restarted session's range by the row's stored `first_seen` (P4-S2 run 2:
//! 90 min of 20 s syncs re-fetched the oldest ~20 blocks and never reached
//! the own future's block):
//! - a restart plans from the stored first sight (H), not from tip − 1440,
//!   and the first pass books the tx mined at H+3;
//! - a row with no usable first sight keeps planning from the floor.
//!
//! P4-B1-F10 (book as it goes, stop at the sync's deadline) makes the
//! pass book each batch as soon as it verifies and take the sync's
//! deadline (`sync --timeout` bounds the whole sync, including the
//! catch-up):
//! - a deadline that passes after batch 2 of 5 leaves batches 1 and 2
//!   booked and the rest unfetched (still planned for the next pass);
//! - an own hidden tx in batch 2 is Mined after that cut-short pass;
//! - a deadline already past fetches nothing and returns at once.
//!
//! P4-B1-F11 (a cut-short catch-up tail is planned again next session)
//! persists the lowest tail height still unchecked
//! (`catchup_unchecked_from`) in the wallet db, so a deadline-cut or
//! killed pass is planned again next session (floor
//! `min(start − 1, key − 1)`, window cap and gap warning unchanged):
//! - a deadline-cut tail is re-planned by the next session (the
//!   P4-B1-R5 finding's repro, ported unchanged);
//! - a completed pass clears the key, and session 2 doesn't re-fetch
//!   session 1's tail;
//! - a pass killed after the freeze, with no post-pass write, is still
//!   planned again next session.
//!
//! P4F-17 (real-bytes fixtures, finding 035) adds one test against
//! `test-vectors/block/mainnet_type7_block.json`: the captured raw
//! mainnet block (h1466251, read-only `getblock` from the local node)
//! decodes with our codec, proves against the recorded merkle root, and
//! holds exactly one type-7 tx at pos 1 with the node's txid.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{CoreWarning, Event};
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBatchFetch, HiddenBlockFetcher, HiddenFetchError, MempoolPhase,
    ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide, fetch_hidden_blocks, run_hidden_catchup,
};
use rl_core::{Chain, Params};
use rl_primitives::block::{Block, BlockHeader, verify_full_block};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root_mutated;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetTransfer, FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, TxStatus};
use rusqlite::OptionalExtension;
use tokio::sync::broadcast;

/// A 2021-style mocktime, far below this host's wall clock.
const T0: u32 = 1_614_369_600;

// ── fakes / fixtures ───────────────────────────────────────────────────────

/// A side that is never exercised: the tests feed `on_event` directly.
pub(crate) struct Side;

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
    future_tx_script(p2pkh(h), fund, value, maturity, lock_time)
}

/// The v3 type-7 "future" of [`future_tx`] paying a caller-supplied script
/// (e.g. an asset transfer script — its 25-byte P2PKH prefix still pays
/// the address, spec 06).
fn future_tx_script(
    script: Vec<u8>,
    fund: &RawTx,
    value: u64,
    maturity: i32,
    lock_time: i32,
) -> RawTx {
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
        outputs: vec![TxOut { script, value }],
        nlocktime: 0,
        extra_payload: e.finish(),
    }
}

/// Headers at `base..=base+len(times)` where block `i` carries the
/// coinbase plus `extra[i]`, the stored merkle root being the TRUE root of
/// those txids — so F4's `verify_full_block` passes for honest blocks.
/// Returns the per-height hashes and the full blocks in the same order.
pub(crate) fn make_chain(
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
/// calls (the "each height is fetched once" assertion). Since P4-B1-F8 it
/// also counts `fetch_many` batches (the "the plan is chunked in 16s"
/// assertion) and overrides `fetch_many` to loop `fetch` — the default
/// behaviour, plus the count.
struct FakeFetcher {
    blocks: HashMap<Hash256, Result<Block, String>>,
    calls: Mutex<HashMap<Hash256, u32>>,
    /// The size of every `fetch_many` batch, in order.
    batches: Mutex<Vec<usize>>,
    /// P4-B1-F10: scripted per-batch "network latency" — the deadline
    /// tests set it so their deadline passes between two specific
    /// batches.
    pause: Mutex<Option<Duration>>,
}

impl FakeFetcher {
    fn new(blocks: &[(&Block, &Hash256)]) -> Self {
        Self {
            blocks: blocks
                .iter()
                .map(|(b, h)| (**h, Ok((**b).clone())))
                .collect(),
            calls: Mutex::new(HashMap::new()),
            batches: Mutex::new(Vec::new()),
            pause: Mutex::new(None),
        }
    }
    /// Give `fetch_many` a per-batch pause (the deadline tests' scripted
    /// timing).
    fn set_pause(&mut self, d: Duration) {
        *self.pause.lock().unwrap() = Some(d);
    }

    /// Clear the scripted pause behind an `Arc` (a later pass over the
    /// same fetcher must not sleep).
    fn clear_pause(&self) {
        *self.pause.lock().unwrap() = Some(Duration::ZERO);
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
    /// P4-B1-F8: the batch sizes the runtime fed to `fetch_many`
    /// (P6-F014b: the whole plan arrives in ONE call — the 16-block
    /// waves the fake sleeps through are the fetcher's internal group
    /// size, emulated below so the deadline-cut tests keep their shape).
    fn batch_sizes(&self) -> Vec<usize> {
        self.batches.lock().unwrap().clone()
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

    /// P4-B1-F8: the default loop-over-`fetch` behaviour, counted — the
    /// batch path must produce the same results as one-by-one fetches.
    /// Since P4-B1-F10 it also honours the scripted per-batch pause.
    /// P6-F014b: honours the deadline the same way the fetcher does —
    /// once it passes, the not-yet-served hashes fail and what arrived
    /// is returned. The pause is applied per 16-block WAVE (the
    /// fetcher's group size) so a cut lands between groups, as before.
    fn fetch_many<'a>(
        &'a self,
        hashes: &'a [Hash256],
        deadline: Option<Instant>,
    ) -> HiddenBatchFetch<'a> {
        self.batches.lock().unwrap().push(hashes.len());
        // Clone the pause out so no guard lives across the await below.
        let pause = *self.pause.lock().unwrap();
        Box::pin(async move {
            let mut out = Vec::with_capacity(hashes.len());
            for wave in hashes.chunks(16) {
                // A wave that starts AFTER the deadline fails at once
                // (the fetcher checks the deadline before its getdata);
                // a wave that started before it serves all 16, even if
                // the deadline falls mid-wave — the per-batch
                // completion the cut tests pin.
                let expired = matches!(deadline, Some(d) if Instant::now() >= d);
                if expired {
                    for _h in wave {
                        out.push(Err(HiddenFetchError {
                            endpoint: "<deadline>".to_string(),
                            reason: "the sync deadline passed".into(),
                        }));
                    }
                    continue;
                }
                if let Some(p) = pause {
                    std::thread::sleep(p);
                }
                for h in wave {
                    *self.calls.lock().unwrap().entry(*h).or_insert(0) += 1;
                    out.push(match self.blocks.get(h).cloned() {
                        Some(Ok(b)) => Ok(b),
                        _ => Err(HiddenFetchError {
                            endpoint: format!("fake:{h}"),
                            reason: "the fake has no such block (silent peer)".into(),
                        }),
                    });
                }
            }
            out
        })
    }
}

/// A tiny `Arc<FakeFetcher> → Arc<dyn HiddenBlockFetcher>` coercion
/// (the unsized coercion does not survive an intervening `Arc::clone`).
fn arc_dyn(f: Arc<FakeFetcher>) -> Arc<dyn HiddenBlockFetcher> {
    f
}

pub(crate) fn tip(height: u64, hash: Hash256) -> SpvEvent {
    SpvEvent::Tip {
        height,
        hash,
        pow_verified_through: height,
        chainlocked_height: None,
        agreed: true,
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

/// Drain the event channel and return the `Warning` message texts (the
/// F6 over-window warning is asserted through this).
fn warning_texts(rx: &mut broadcast::Receiver<Event>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = ev {
            out.push(m);
        }
    }
    out
}

/// The utxo rows for one outpoint (double-booking is exactly two rows).
fn utxo_count(l: &Ledger, txid: &Txid) -> i64 {
    l.db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM utxos WHERE txid = ?1 AND vout = 0",
            rusqlite::params![txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .unwrap()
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
    rt.on_event({
        let __x162 = funding.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 1,
            block_hash: hashes[1],
        }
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
fn block_on<F: Future>(fut: F) -> F::Output {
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
    rt.on_event({
        let __x162 = incoming.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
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
    rt_a.on_event({
        let __x162 = incoming.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();
    // The relay happened when the tip stood at 5 — pin the row's
    // first_seen to that block's time (the ledger would store wall
    // seconds, outside the test's 2021 mocktime world).
    pin_first_seen(rt_a.ledger().unwrap(), &incoming.txid(), T0 as i64 + 5);
    drop(rt_a);

    // Session B: a fresh process (no hidden_start — the first-sight tips
    // are gone) opens the same ledger and chain dir; the range starts at
    // the row's stored first sight (P4-B1-F9 decision 2) less the
    // 15-minute margin (P4-B1-R6). At this test's 1 s spacing the margin
    // reaches back past the chain's start, so the session floor (0) stands
    // → the tx 100 blocks back is in range.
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
        plan.heights.first().map(|(h, _)| *h),
        Some(0),
        "first sight (5) less the margin reaches the session floor (0)"
    );
    assert_eq!(
        plan.heights.len(),
        106,
        "the floor (0) to the restart tip covers the tx 100 blocks back"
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

/// P6-M5 (the owner's 11-21 Windows test): an own send with no change (it
/// pays only someone else, so it creates no coin of ours) that an older
/// build left Pending: its block was scanned after the spent outpoint had
/// left the watch set, so no filtered block ever delivered it. After a
/// restart the full-block pass fetches from its first sight and books it
/// at its stored height; the spent coin stays spent.
#[test]
fn a_stuck_no_change_send_is_found_after_a_restart() {
    let ours = Hash160::from_stored([9; 20]);
    let theirs = Hash160::from_stored([4; 20]);
    let funding = pay_tx(&ours, 1_000_000);
    let send = RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: funding.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            script: p2pkh(&theirs),
            value: 999_600,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    let times: Vec<u32> = (0..=25).map(|i| T0 + i).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); 26];
    extra[2] = vec![funding.clone()];
    extra[5] = vec![send.clone()];
    let (dir, hashes, blocks) = make_chain("hc-nochange", 0, &times, &extra);

    // Session A (an older build): the funding is booked at height 2, the
    // send is broadcast at tip 4, and the session ends before any block
    // delivers it, so the row persists as Pending.
    let (path, ledger_a) = new_ledger("hc-nochange-w", &ours);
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
    rt_a.on_event({
        let __x162 = funding.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 2,
            block_hash: hashes[2],
        }
    })
    .unwrap();
    rt_a.on_event(tip(4, hashes[4])).unwrap();
    rt_a.register_own(&send).unwrap();
    pin_first_seen(rt_a.ledger().unwrap(), &send.txid(), T0 as i64 + 4);
    assert_eq!(
        utxo_count(rt_a.ledger().unwrap(), &send.txid()),
        0,
        "no change: the send creates no coin of ours"
    );
    drop(rt_a);

    // Session B: a fresh process over the same ledger and chain dir.
    let ledger_b = Ledger::open(&path, Params::REGTEST).unwrap();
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
    rt_b.on_event(tip(25, hashes[25])).unwrap();

    let plan = rt_b.plan_hidden_catchup().unwrap();
    assert!(
        plan.heights.iter().any(|(h, _)| *h == 5),
        "the plan covers the stuck send's block (first sight less the margin)"
    );
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, Some(blocks[*h as usize].clone())))
        .collect();
    let confirmed = rt_b.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 1, "exactly the stuck send");

    let l = rt_b.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &send.txid());
    assert_eq!(status, TxStatus::Confirmed, "the stuck send is Mined");
    assert_eq!(
        (height, bh),
        (Some(5), Some(hashes[5])),
        "at its stored height and hash"
    );
    assert_eq!(
        spent_by(l, &funding),
        Some(send.txid()),
        "the funding coin stays spent by the send"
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
    rt.on_event({
        let __x162 = normal_in.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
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
    rt.on_event({
        let __x162 = in_hidden.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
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

// ── the tests (P4-B1-F6: full blocks for short catch-ups) ───────────────────

#[test]
fn an_incoming_future_three_blocks_back_is_found_and_mined() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hf6-in-w", &h160);
    // The wallet was offline while this future paid it: no `Seen`, no
    // waiting row — the full-block tail of the scan range is the only
    // way in.
    let incoming = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hf6-in",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![incoming.clone()], vec![], vec![]],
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
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    rt.on_event(tip(3, hashes[3])).unwrap();

    // The whole short gap fits the window (360): all three heights.
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])],
        "the full-block tail of (scanned_height, tip]"
    );
    let local = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 1, "the hidden payment the wallet never saw");

    // Booked exactly like a scanned tx: at the stored height and hash.
    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(
        status,
        TxStatus::Confirmed,
        "found by the full-block tail → Mined"
    );
    assert_eq!(
        (height, bh),
        (Some(1), Some(hashes[1])),
        "at the stored height and hash"
    );
    assert_eq!(utxo_count(l, &incoming.txid()), 1, "the coin is bookable");
}

#[test]
fn a_payment_beyond_the_window_is_not_fetched_and_the_warning_names_the_range() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hf6-win-w", &h160);
    let incoming = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hf6-win",
        0,
        &[T0, T0 + 60, T0 + 70, T0 + 80, T0 + 90, T0 + 100],
        &[
            vec![],
            vec![],
            vec![incoming.clone()],
            vec![],
            vec![],
            vec![],
        ],
    );
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut rx = tx.subscribe();
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 5)))
    .with_catchup_window(3)
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    rt.on_event(tip(5, hashes[5])).unwrap();

    // Gap 5 > window 3: only the last three heights are fetched.
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(3, hashes[3]), (4, hashes[4]), (5, hashes[5])],
        "only the last `window` heights of the gap"
    );
    let local = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 0);
    let l = rt.ledger().unwrap();
    assert!(
        l.status_of(&incoming.txid()).unwrap().is_none(),
        "the payment beyond the window is not fetched, not booked"
    );

    // ONE warning, naming the unchecked range and the remedy.
    let warns = warning_texts(&mut rx);
    assert_eq!(warns.len(), 1, "exactly one warning per session: {warns:?}");
    assert!(
        warns[0].contains("1..=2"),
        "names the unchecked range: {warns:?}"
    );
    assert!(warns[0].contains("restore --fast"), "{warns:?}");
    assert!(warns[0].contains("Electrum"), "{warns:?}");
    // A later pass does not warn again.
    let _again = rt.plan_hidden_catchup().unwrap();
    assert!(
        warning_texts(&mut rx).is_empty(),
        "the warning is once per session"
    );
}

#[test]
fn a_hidden_tx_paying_someone_else_is_ignored() {
    let h160 = Hash160::from_stored([9; 20]);
    let other = Hash160::from_stored([7; 20]);
    let (_path, ledger) = new_ledger("hf6-other-w", &h160);
    let theirs = future_tx(&other, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hf6-other",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![theirs.clone()], vec![]],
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
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    rt.on_event(tip(3, hashes[3])).unwrap();
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])]
    );
    let local = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 0, "a hidden tx paying someone else is not ours");
    let l = rt.ledger().unwrap();
    assert!(
        l.status_of(&theirs.txid()).unwrap().is_none(),
        "no row for their tx"
    );
    assert_eq!(utxo_count(l, &theirs.txid()), 0, "nothing booked for us");
}

#[test]
fn a_normal_tx_in_a_fetched_block_is_not_applied_twice() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hf6-normal-w", &h160);
    let normal = pay_tx(&h160, 300_000);
    let (dir, hashes, blocks) = make_chain(
        "hf6-normal",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![normal.clone()], vec![]],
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
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    // The scan books the normal tx first (filtered blocks cover it).
    rt.on_event({
        let __x162 = normal.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 2,
            block_hash: hashes[2],
        }
    })
    .unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    // The full-block tail re-fetches the block holding it…
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])]
    );
    let local = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local.fetch(*hash)).ok()))
        .collect();
    // …but a normal-type tx is skipped, never applied twice.
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        confirmed, 0,
        "a normal tx in a fetched block is not re-booked"
    );

    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &normal.txid());
    assert_eq!(
        (status, height, bh),
        (TxStatus::Confirmed, Some(2), Some(hashes[2])),
        "still exactly the scan's booking"
    );
    assert_eq!(
        utxo_count(l, &normal.txid()),
        1,
        "one utxo row — no double booking"
    );
}

#[test]
fn a_height_in_both_plans_is_fetched_once() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hf6-once-w", &h160);
    let in_hidden = future_tx(&h160, &pay_tx(&h160, 1_000_000), 700_000, 5, -1);
    let (dir, hashes, blocks) = make_chain(
        "hf6-once",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![in_hidden.clone()]],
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
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    // First sighted at tip 2 → F5's range [2..=3]; the full-block tail
    // (0, 3] covers 1..=3 too — heights 2 and 3 sit in BOTH plans.
    rt.on_event(tip(2, hashes[2])).unwrap();
    rt.on_event({
        let __x162 = in_hidden.clone();
        SpvEvent::Seen {
            txid: __x162.txid(),
            tx: __x162,
            peers: 2,
        }
    })
    .unwrap();
    rt.on_event(tip(3, hashes[3])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])],
        "one height, one entry — the two plans share one cursor"
    );
    let local = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(confirmed, 1);

    // Each height fetched exactly once despite both plans naming it.
    assert_eq!(local.calls(hashes[1]), 1);
    assert_eq!(local.calls(hashes[2]), 1);
    assert_eq!(local.calls(hashes[3]), 1);
    // And a second plan fetches nothing new.
    assert!(rt.plan_hidden_catchup().unwrap().heights.is_empty());
}

#[test]
fn a_full_catchup_block_that_fails_verification_is_ignored_and_retried() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hf6-retry-w", &h160);
    let incoming = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hf6-retry",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![incoming.clone()], vec![]],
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
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    rt.on_event(tip(3, hashes[3])).unwrap();
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])]
    );

    // Block 2 arrives with a root that no longer matches the stored
    // header (an extra tx) — verify_full_block rejects it.
    let mut bad = blocks[2].clone();
    bad.transactions.push(pay_tx(&h160, 500));
    let fetched: Vec<(u64, Hash256, Option<Block>)> = vec![
        (1, hashes[1], Some(blocks[1].clone())),
        (2, hashes[2], Some(bad)),
        (3, hashes[3], Some(blocks[3].clone())),
    ];
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        confirmed, 0,
        "a block that fails verify_full_block books nothing"
    );
    let l = rt.ledger().unwrap();
    assert!(
        l.status_of(&incoming.txid()).unwrap().is_none(),
        "the bad block changed nothing"
    );

    // Height 2 stays unfetched: the next plan retries it (1 and 3 proven).
    let again = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        again.heights,
        vec![(2, hashes[2])],
        "the failed height retries"
    );

    // A repaired peer serving the honest block then finds the payment.
    let confirmed = rt
        .apply_hidden_catchup(&[(2, hashes[2], Some(blocks[2].clone()))])
        .unwrap();
    assert_eq!(confirmed, 1);
    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(status, TxStatus::Confirmed);
    assert_eq!((height, bh), (Some(2), Some(hashes[2])));
}

#[test]
fn an_asset_payment_via_the_p2pkh_prefix_is_found() {
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("hf6-asset-w", &h160);
    // An asset transfer script: the 25-byte P2PKH frame pays `h160`, the
    // trailing CAssetTransfer carries the asset metadata (spec 06).
    let transfer = AssetTransfer {
        asset_id: "asset-id".into(),
        is_unique: false,
        unique_id: None,
        amount: 5,
    };
    let spk = Script::p2pkh_asset_transfer(h160, &transfer)
        .unwrap()
        .as_bytes()
        .to_vec();
    let asset_pay = future_tx_script(spk, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hf6-asset",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![asset_pay.clone()], vec![]],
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
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ))));

    rt.on_event(tip(3, hashes[3])).unwrap();
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])]
    );
    let local = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local.fetch(*hash)).ok()))
        .collect();
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        confirmed, 1,
        "the asset payment's P2PKH prefix pays the watched hash160"
    );
    let l = rt.ledger().unwrap();
    assert_eq!(
        l.status_of(&asset_pay.txid()).unwrap(),
        Some(TxStatus::Confirmed),
        "booked at the stored height"
    );
}

// ── P4-B1-F9: the range starts at the stored first sight ──────────────────

/// Pin the row's `first_seen`: the ledger stores wall seconds at insert,
/// while the test chain runs on the 2021 mocktime — on mainnet wall ≈ chain
/// time and the row already carries the first-sight moment.
fn pin_first_seen(l: &Ledger, txid: &Txid, first_seen: i64) {
    l.db()
        .conn()
        .execute(
            "UPDATE transactions SET first_seen = ?1 WHERE txid = ?2",
            rusqlite::params![first_seen, txid.as_bytes().to_vec()],
        )
        .unwrap();
}

#[test]
fn a_restart_plans_from_the_stored_first_sight() {
    // P4-S2 run 2 (mainnet): the own future registered at tip H was mined
    // a few blocks later, but 90 min of `rl-cli sync --timeout 20s` never
    // booked it — every restart replanned from tip − 1440 and each short
    // sync fetched only the oldest ~20 blocks. The range must start at
    // the row's first sight instead.
    let h160 = Hash160::from_stored([9; 20]);
    let funding = pay_tx(&h160, 1_000_000);
    let future = future_tx(&h160, &funding, 900_000, 3, -1);
    const H: u64 = 2000; // session 1's tip (the first sight)
    const TIP: u64 = H + 200; // session 2's tip
    let times: Vec<u32> = (0..=TIP).map(|i| T0 + i as u32).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); (TIP + 1) as usize];
    extra[(H - 1) as usize] = vec![funding.clone()];
    extra[(H + 3) as usize] = vec![future.clone()]; // mined 3 blocks after first sight
    let (dir, hashes, blocks) = make_chain("hc-first-sight", 0, &times, &extra);

    // Session 1: the `cli future` process registers the own tx at tip H
    // and dies before it confirms (the row persists as Unverified).
    let (_path, ledger_a) = new_ledger("hc-first-sight-w", &h160);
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
    rt_a.on_event({
        let __x162 = funding.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: H - 1,
            block_hash: hashes[(H - 1) as usize],
        }
    })
    .unwrap();
    rt_a.on_event(tip(H, hashes[H as usize])).unwrap();
    rt_a.register_own(&future).unwrap();
    pin_first_seen(rt_a.ledger().unwrap(), &future.txid(), T0 as i64 + H as i64);
    drop(rt_a);

    // Session 2: a fresh runtime on the same DB at tip H+200 (the
    // hidden_start tips are gone). The range starts at the first sight
    // less the 15-minute margin (P4-B1-R6): 900 blocks at this test's 1 s
    // spacing, so H − 900 = 1100 — not at tip − 1440 (760 here).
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
    rt_b.on_event(tip(TIP, hashes[TIP as usize])).unwrap();

    let plan = rt_b.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights.first().map(|(h, _)| *h),
        Some(H - 900),
        "the range starts at the stored first sight less the margin, not at tip − 1440 ({})",
        TIP.saturating_sub(1440)
    );
    assert_eq!(plan.heights.len(), (TIP - (H - 900) + 1) as usize);

    // The first pass reaches the block that mined the tx and books it.
    let fetched: Vec<(u64, Hash256, Option<Block>)> = plan
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, Some(blocks[*h as usize].clone())))
        .collect();
    let confirmed = rt_b.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        confirmed, 1,
        "the tx mined at H+3 is found in the first pass"
    );
    let l = rt_b.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &future.txid());
    assert_eq!(status, TxStatus::Confirmed, "booked Mined");
    assert_eq!(
        (height, bh),
        (Some(H + 3), Some(hashes[(H + 3) as usize])),
        "at its stored height and hash"
    );
    assert_eq!(
        spent_by(l, &funding),
        Some(future.txid()),
        "the input stays spent"
    );
}

#[test]
fn a_row_without_a_first_seen_plans_from_the_floor() {
    // A row with no usable first sight (first_seen 0 — the migration
    // default) keeps planning from the session floor: nothing narrows the
    // range.
    let h160 = Hash160::from_stored([9; 20]);
    let future = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    const H: u64 = 2000;
    const TIP: u64 = H + 200;
    let times: Vec<u32> = (0..=TIP).map(|i| T0 + i as u32).collect();
    let extra: Vec<Vec<RawTx>> = vec![Vec::new(); (TIP + 1) as usize];
    let (dir, hashes, _blocks) = make_chain("hc-first-sight-0", 0, &times, &extra);

    let (_path, ledger_a) = new_ledger("hc-first-sight-0-w", &h160);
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
    rt_a.on_event(tip(H, hashes[H as usize])).unwrap();
    rt_a.register_own(&future).unwrap();
    pin_first_seen(rt_a.ledger().unwrap(), &future.txid(), 0);
    drop(rt_a);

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
    .with_chain_dir(dir.clone());
    rt_b.on_event(tip(TIP, hashes[TIP as usize])).unwrap();

    let plan = rt_b.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights.first().map(|(h, _)| *h),
        Some(TIP - 1440),
        "no usable first sight: the session floor stands"
    );
    assert_eq!(plan.heights.len(), 1441);
}

/// P4-B1-R6 repro: the chain's stamps lag the wallet clock. `first_seen`
/// is a wall second stored on the wallet host; if that host runs a few
/// minutes ahead of the dominant miners' clocks, several blocks mined
/// AFTER first sight carry stamps at or below `first_seen`. The range
/// ("newest stored header not newer than first_seen") then starts past
/// the tx's block — even on a perfectly monotone, MTP-valid chain.
#[test]
fn a_tx_mined_while_the_chain_time_lags_first_seen_stays_covered() {
    let h160 = Hash160::from_stored([9; 20]);
    let funding = pay_tx(&h160, 1_000_000);
    let future = future_tx(&h160, &funding, 900_000, 3, -1);
    const H: u64 = 2000; // session 1's tip (the first sight)
    const TIP: u64 = H + 200; // session 2's tip
    // 90 s spacing, monotone: MTP-valid (each stamp > the 11-block median).
    let times: Vec<u32> = (0..=TIP).map(|i| T0 + 90 * i as u32).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); (TIP + 1) as usize];
    extra[(H - 1) as usize] = vec![funding.clone()];
    extra[(H + 3) as usize] = vec![future.clone()]; // tx mined 3 blocks after first sight
    let (dir, hashes, blocks) = make_chain("hc-first-sight-lag", 0, &times, &extra);

    // Session 1 registers the own tx at tip H. The wallet clock ran 450 s
    // ahead of the chain stamps at that moment, so the stored first_seen
    // (wall seconds) is 450 s NEWER than H's stamp.
    let (_path, ledger_a) = new_ledger("hc-first-sight-lag-w", &h160);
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
    rt_a.on_event({
        let __x162 = funding.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: H - 1,
            block_hash: hashes[(H - 1) as usize],
        }
    })
    .unwrap();
    rt_a.on_event(tip(H, hashes[H as usize])).unwrap();
    rt_a.register_own(&future).unwrap();
    pin_first_seen(
        rt_a.ledger().unwrap(),
        &future.txid(),
        T0 as i64 + 90 * H as i64 + 450,
    );
    drop(rt_a);

    // Session 2 at tip H+200.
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
    rt_b.on_event(tip(TIP, hashes[TIP as usize])).unwrap();

    let plan = rt_b.plan_hidden_catchup().unwrap();
    let start = plan.heights.first().map(|(h, _)| *h);
    assert!(
        plan.heights.iter().any(|(h, _)| *h == H + 3),
        "the range must cover the tx's block H+3 (its stamp is <= first_seen); plan starts at {start:?}, which is past it"
    );
}

/// P4-B1-F8 decision 3: the catch-up fetches its plan IN BATCHES of 16
/// (one connection per batch in production). The batch path books the
/// same events as the one-by-one path — here on a 19-height tail (two
/// chunks: 16 + 3), with a payment in each chunk.
#[test]
fn the_batch_path_books_the_same_events_as_the_one_by_one_path() {
    let h160 = Hash160::from_stored([13; 20]);
    let times: Vec<u32> = (0..20).map(|i| T0 + i as u32 * 60).collect();
    // Two incoming hidden payments: one per 16-block chunk.
    let incoming1 = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let incoming2 = future_tx(&h160, &pay_tx(&h160, 2_000_000), 900_000, 3, -1);
    let mut extra: Vec<Vec<RawTx>> = (0..20).map(|_| Vec::new()).collect();
    extra[5].push(incoming1.clone());
    extra[17].push(incoming2.clone());
    let (dir_a, hashes, blocks) = make_chain("hc-batch-a", 0, &times, &extra);
    let (dir_b, _, _) = make_chain("hc-batch-b", 0, &times, &extra);

    // Side A: the one-by-one path (a fetch per height).
    let (_path_a, ledger_a) = new_ledger("hc-batch-a-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let local_a = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    let mut rt_a = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_a),
    )
    .with_chain_dir(dir_a)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 19)));
    rt_a.on_event(tip(19, hashes[19])).unwrap();
    let plan_a = rt_a.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan_a.heights.len(),
        19,
        "the (0, 19] tail — one height more than a batch"
    );
    let fetched_a: Vec<(u64, Hash256, Option<Block>)> = plan_a
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, block_on(local_a.fetch(*hash)).ok()))
        .collect();
    let confirmed_a = rt_a.apply_hidden_catchup(&fetched_a).unwrap();

    // Side B: the batch path (`fetch_hidden_blocks`).
    let (_path_b, ledger_b) = new_ledger("hc-batch-b-w", &h160);
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let fake_b = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let mut rt_b = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_b),
    )
    .with_chain_dir(dir_b)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 19)))
    .with_hidden_fetcher(Some(arc_dyn(fake_b.clone())));
    rt_b.on_event(tip(19, hashes[19])).unwrap();
    let plan_b = rt_b.plan_hidden_catchup().unwrap();
    assert_eq!(plan_a.heights, plan_b.heights, "same plan");
    let fetched_b = block_on(fetch_hidden_blocks(&*fake_b, &plan_b.heights));
    let confirmed_b = rt_b.apply_hidden_catchup(&fetched_b).unwrap();

    // P6-F014b: the runtime hands the WHOLE plan to one fetch_many call
    // (the fetcher groups internally).
    assert_eq!(
        fake_b.batch_sizes(),
        vec![19],
        "one fetch_many for all 19 heights"
    );

    assert_eq!(confirmed_a, confirmed_b, "the same confirmations");
    assert_eq!(confirmed_b, 2, "both incoming payments, one per chunk");
    for (rt, tag) in [(&rt_a, "one-by-one"), (&rt_b, "batch")] {
        let l = rt.ledger().unwrap();
        for (txid, height, bh) in [
            (incoming1.txid(), 5, hashes[5]),
            (incoming2.txid(), 17, hashes[17]),
        ] {
            let (status, h, b) = tx_row(l, &txid);
            assert_eq!(
                (status, h, b),
                (TxStatus::Confirmed, Some(height), Some(bh)),
                "{tag}: {txid}"
            );
            assert_eq!(utxo_count(l, &txid), 1, "{tag}: the coin is bookable");
        }
    }
}

/// P4-B1-F8 mutation guard: a block from the BATCH path that fails
/// `verify_full_block` is rejected — its height stays unfetched for the
/// next pass while its verified batchmates still book. (Skip the check
/// in the batch path and this test fails: the corrupt block would be
/// booked and its height marked fetched.)
#[test]
fn a_corrupt_block_from_the_batch_path_fails_verification_and_retries() {
    let h160 = Hash160::from_stored([14; 20]);
    let (_path, ledger) = new_ledger("hc-batchbad-w", &h160);
    let incoming = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let (dir, hashes, blocks) = make_chain(
        "hc-batchbad",
        0,
        &[T0, T0 + 601, T0 + 700, T0 + 800],
        &[vec![], vec![], vec![], vec![incoming.clone()]],
    );
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    // Height 2's block gains an extra tx paying the watched address:
    // its merkle root then no longer matches the stored header.
    fake.corrupt_root(hashes[2], pay_tx(&h160, 50_000));
    let fake = Arc::new(fake);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 3)))
    .with_hidden_fetcher(Some(arc_dyn(fake.clone())));

    rt.on_event(tip(3, hashes[3])).unwrap();
    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights,
        vec![(1, hashes[1]), (2, hashes[2]), (3, hashes[3])]
    );
    let fetched = block_on(fetch_hidden_blocks(&*fake, &plan.heights));
    assert_eq!(fetched.len(), 3, "all three blocks were SERVED");
    let confirmed = rt.apply_hidden_catchup(&fetched).unwrap();
    assert_eq!(
        confirmed, 1,
        "only the verified block books its payment — the corrupt one is rejected"
    );
    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(
        (status, height, bh),
        (TxStatus::Confirmed, Some(3), Some(hashes[3])),
        "the batchmate payment books at the stored height and hash"
    );
    // Height 2 stayed UNfetched: the next pass plans it again.
    let again = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        again.heights,
        vec![(2, hashes[2])],
        "the failed block is retried on the next pass"
    );
}

/// P4-B1-F10 decisions 2+3 (scripted fetcher): a pass whose deadline
/// passes after batch 2 of 5 stops fetching there — batches 1 and 2 stay
/// BOOKED (their payments are `Mined` at the stored height and hash),
/// the rest stays unfetched (zero fetch calls) and unbooked, and still
/// planned for the next pass.
#[test]
fn a_deadline_after_batch_two_of_five_leaves_batches_one_and_two_booked() {
    let h160 = Hash160::from_stored([15; 20]);
    // 80 heights = five 16-block batches: 1..=16, 17..=32, 33..=48,
    // 49..=64, 65..=80. One incoming hidden payment per batch.
    let times: Vec<u32> = (0..=80).map(|i| T0 + i as u32 * 60).collect();
    let in1 = future_tx(&h160, &pay_tx(&h160, 1_000_000), 900_000, 3, -1);
    let in2 = future_tx(&h160, &pay_tx(&h160, 1_100_000), 900_000, 3, -1);
    let in3 = future_tx(&h160, &pay_tx(&h160, 1_200_000), 900_000, 3, -1);
    let in4 = future_tx(&h160, &pay_tx(&h160, 1_300_000), 900_000, 3, -1);
    let in5 = future_tx(&h160, &pay_tx(&h160, 1_400_000), 900_000, 3, -1);
    let mut extra: Vec<Vec<RawTx>> = (0..=80).map(|_| Vec::new()).collect();
    extra[8].push(in1.clone()); // batch 1
    extra[24].push(in2.clone()); // batch 2
    extra[40].push(in3.clone()); // batch 3
    extra[56].push(in4.clone()); // batch 4
    extra[72].push(in5.clone()); // batch 5
    let (dir, hashes, blocks) = make_chain("hc-dl-cut", 0, &times, &extra);

    let (_path, ledger) = new_ledger("hc-dl-cut-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    // 500 ms per batch: batches 1 and 2 start at ~0 and ~500 ms — both
    // before the 900 ms deadline — batch 3 starts at ~1000 ms, past it.
    fake.set_pause(Duration::from_millis(500));
    let fake = Arc::new(fake);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 80)))
    .with_hidden_fetcher(Some(arc_dyn(fake.clone())));
    rt.on_event(tip(80, hashes[80])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights.len(),
        80,
        "the (0, 80] tail = five 16-block batches"
    );
    let deadline = Instant::now() + Duration::from_millis(900);
    let confirmed = block_on(run_hidden_catchup(
        &*fake,
        &plan.heights,
        Some(deadline),
        |fetched| rt.apply_hidden_catchup(fetched),
    ))
    .unwrap();
    assert_eq!(
        confirmed, 2,
        "exactly the two verified batches' payments — booked as they went"
    );
    assert_eq!(
        fake.batch_sizes(),
        vec![80],
        "one fetch_many; the cut happened inside it (heights past 32 unserved)"
    );
    assert_eq!(
        fake.calls(hashes[32]),
        1,
        "the last height of wave 2 was fetched and booked"
    );
    for h in [33u64, 41, 56, 72, 80] {
        assert_eq!(
            fake.calls(hashes[h as usize]),
            0,
            "height {h} stayed unfetched"
        );
    }

    let l = rt.ledger().unwrap();
    for (txid, height, bh) in [(in1.txid(), 8, hashes[8]), (in2.txid(), 24, hashes[24])] {
        let (status, h, b) = tx_row(l, &txid);
        assert_eq!(
            (status, h, b),
            (TxStatus::Confirmed, Some(height), Some(bh)),
            "{txid}: booked by its batch, not at the end"
        );
        assert_eq!(utxo_count(l, &txid), 1, "{txid}: the coin is bookable");
    }
    for (txid, h) in [(in3.txid(), 40u64), (in4.txid(), 56), (in5.txid(), 72)] {
        assert_eq!(
            l.status_of(&txid).unwrap(),
            None,
            "unfetched batch {h} unbooked"
        );
    }
    let again = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        again.heights.len(),
        48,
        "batches 3-5 stay planned for the next pass"
    );
    assert_eq!(again.heights.first().copied(), Some((33, hashes[33])));
    assert_eq!(again.heights.last().copied(), Some((80, hashes[80])));
}

/// P4-B1-F10 decision 2 — the mutation guard: an own hidden tx in batch 2
/// is `Mined` AFTER the pass is cut short (the deadline passes after
/// batch 2). A pass that applies only at the end would book nothing when
/// cut short, and this test fails: the tx is never booked, its input
/// stays free, and the registry keeps tracking it.
#[test]
fn an_own_hidden_tx_in_batch_two_is_mined_after_the_cut_short_pass() {
    let h160 = Hash160::from_stored([16; 20]);
    let funding = pay_tx(&h160, 1_000_000);
    let future = future_tx(&h160, &funding, 900_000, 3, -1);
    let times: Vec<u32> = (0..=80).map(|i| T0 + i as u32 * 60).collect();
    let mut extra: Vec<Vec<RawTx>> = (0..=80).map(|_| Vec::new()).collect();
    extra[1].push(funding.clone());
    extra[24].push(future.clone()); // batch 2 = heights 17..=32
    let (dir, hashes, blocks) = make_chain("hc-dl-own", 0, &times, &extra);

    let (_path, ledger) = new_ledger("hc-dl-own-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    fake.set_pause(Duration::from_millis(500));
    let fake = Arc::new(fake);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 80)))
    .with_hidden_fetcher(Some(arc_dyn(fake.clone())));
    // Funding confirmed at h1 (the scan path). The own future is first
    // seen at tip 80 (range 80..=80) — but the catch-up tail (0, 80]
    // covers its block at 24 either way (the no-birthday S2 shape).
    rt.on_event({
        let __x162 = funding.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 1,
            block_hash: hashes[1],
        }
    })
    .unwrap();
    rt.on_event(tip(80, hashes[80])).unwrap();
    rt.register_own(&future).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights.len(),
        80,
        "own range ∪ tail = the whole (0, 80]"
    );
    let deadline = Instant::now() + Duration::from_millis(900);
    let confirmed = block_on(run_hidden_catchup(
        &*fake,
        &plan.heights,
        Some(deadline),
        |fetched| rt.apply_hidden_catchup(fetched),
    ))
    .unwrap();
    assert_eq!(confirmed, 1, "exactly the one own tx, booked from batch 2");
    assert_eq!(
        fake.batch_sizes(),
        vec![80],
        "one fetch_many; cut short inside it — heights past 32 unserved"
    );

    // Mined at the STORED height and hash the moment its block landed —
    // no end-of-pass apply to wait for.
    let l = rt.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &future.txid());
    assert_eq!(
        (status, height, bh),
        (TxStatus::Confirmed, Some(24), Some(hashes[24])),
        "the own future is Mined after the cut-short pass"
    );
    assert_eq!(
        spent_by(l, &funding),
        Some(future.txid()),
        "the funding input stays marked spent"
    );
    assert!(
        !rt.own().is_tracked(future.txid()),
        "mined own tx leaves the registry"
    );
}

/// P4-B1-F10 decision 3: a deadline already past fetches NOTHING and
/// returns at once — zero `fetch_many` calls, nothing booked, the whole
/// plan intact for the next pass.
#[test]
fn a_deadline_already_past_fetches_nothing_and_returns_at_once() {
    let h160 = Hash160::from_stored([17; 20]);
    let times: Vec<u32> = (0..=80).map(|i| T0 + i as u32 * 60).collect();
    let extra: Vec<Vec<RawTx>> = (0..=80).map(|_| Vec::new()).collect();
    let (dir, hashes, blocks) = make_chain("hc-dl-past", 0, &times, &extra);

    let (_path, ledger) = new_ledger("hc-dl-past-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let fake = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger),
    )
    .with_chain_dir(dir)
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, 80)))
    .with_hidden_fetcher(Some(arc_dyn(fake.clone())));
    rt.on_event(tip(80, hashes[80])).unwrap();

    let plan = rt.plan_hidden_catchup().unwrap();
    assert_eq!(plan.heights.len(), 80, "five 16-block batches to fetch");
    let past = Instant::now(); // already elapsed by the pass's first check
    let started = Instant::now();
    let confirmed = block_on(run_hidden_catchup(
        &*fake,
        &plan.heights,
        Some(past),
        |fetched| rt.apply_hidden_catchup(fetched),
    ))
    .unwrap();
    assert_eq!(confirmed, 0, "nothing booked");
    assert!(fake.batch_sizes().is_empty(), "not one fetch_many call");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "returned at once, not after a fetch round"
    );
    let again = rt.plan_hidden_catchup().unwrap();
    assert_eq!(
        again.heights.len(),
        80,
        "the whole plan stays for the next pass"
    );
}

/// P4-B1-R5 finding (Claude's 11-05 read): a deadline that cuts session
/// 1's catch-up pass short leaves part of the full-block tail unfetched.
/// `hidden_fetched` is per-process memory, while session 1's scan
/// persists `scanned_height` at the session's tip as it streams (spv.rs
/// Scan phase: `persist_scanned_height` per batch and at the clean-scan
/// end) — so session 2's Scan phase freezes
/// `catchup_range = (scanned_height, tip]`, which starts AFTER the
/// unfetched tail. The tail is never planned again: a hidden payment in
/// it (a type 6-10 tx filtered blocks never carry, F6's case) stays
/// invisible until a rescan. This test expects session 2 to re-plan the
/// orphaned height; it FAILS against the current code.
#[test]
fn a_deadline_cut_tail_is_replanned_by_the_next_session() {
    let h160 = Hash160::from_stored([17; 20]);
    let funding = pay_tx(&h160, 1_000_000);
    // The hidden payment: someone else's future pays us — the shape
    // filtered blocks leave out (Core merkleblock.cpp 37-53).
    let incoming = future_tx(&h160, &funding, 500_000, 3, -1);
    const T1: u64 = 700; // session 1's tip
    const P: u64 = 650; // the payment's height — deep in session 1's tail
    const TIP: u64 = T1 + 40; // session 2's tip (chain moved a little)
    let times: Vec<u32> = (0..=TIP).map(|i| T0 + i as u32).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); (TIP + 1) as usize];
    extra[1] = vec![funding.clone()];
    extra[P as usize] = vec![incoming.clone()];
    let (dir, hashes, blocks) = make_chain("hc-tail-gap", 0, &times, &extra);

    // Session 1: the scan covered (0, T1] and persisted
    // scanned_height = T1 (the Scan phase's clean-scan persist); the
    // Scan phase froze catchup_range = (0, T1]. The sync's deadline
    // cuts the catch-up pass after its first two 16-block batches
    // (80 ms scripted pause per batch, 200 ms deadline): the tail from
    // 49 on stays unfetched in this process (`hidden_fetched` is per-
    // process memory; the pass books what it fetched as it went).
    let (path, ledger_a) = new_ledger("hc-tail-gap-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    fake.set_pause(Duration::from_millis(80));
    let fake = Arc::new(fake);
    let mut rt_a = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_a),
    )
    .with_chain_dir(dir.clone())
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, T1)))
    .with_hidden_fetcher(Some(arc_dyn(fake.clone())));
    rt_a.on_event(tip(T1, hashes[T1 as usize])).unwrap();

    let plan = rt_a.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan.heights.len(),
        700,
        "session 1 plans the whole (0, 700] tail (gap 700 < window 720: no warning)"
    );
    let deadline = Instant::now() + Duration::from_millis(200);
    let confirmed = block_on(run_hidden_catchup(
        &*fake,
        &plan.heights,
        Some(deadline),
        |fetched| rt_a.apply_hidden_catchup(fetched),
    ))
    .unwrap();
    assert!(
        confirmed <= 3,
        "the cut-short pass booked at most the early batches ({confirmed})"
    );
    assert_eq!(fake.calls(hashes[16]), 1, "batch 1 was fetched");
    assert_eq!(fake.calls(hashes[32]), 1, "batch 2 was fetched");
    assert_eq!(
        fake.calls(hashes[P as usize]),
        0,
        "height {P} stayed unfetched in session 1 (the pass stopped at the deadline)"
    );
    drop(rt_a);

    // Session 2: a fresh process on the same chain dir and wallet DB.
    // Its Scan phase reads the persisted scanned_height (= T1) and
    // freezes catchup_range = (scanned_height, tip] = (T1, TIP] — the
    // production formula (scan_start = scanned_height + 1, floor =
    // start - 1). The unfetched tail (49..=650) is OUTSIDE that range.
    let ledger_b = Ledger::open(&path, Params::REGTEST).unwrap();
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let c = Arc::clone(&clock);
    let fake2 = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let mut rt_b = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_b),
    )
    .with_chain_dir(dir.clone())
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((T1, TIP)))
    .with_hidden_fetcher(Some(arc_dyn(fake2.clone())));
    rt_b.on_event(tip(TIP, hashes[TIP as usize])).unwrap();

    let plan2 = rt_b.plan_hidden_catchup().unwrap();
    assert!(
        plan2.heights.iter().any(|(h, _)| *h == P),
        "session 2 must re-plan height {P}: the cut-short pass left it unfetched, and its hidden payment would otherwise stay invisible until a rescan"
    );
    // (Consequence, once re-planning is fixed:) the full pass books the
    // payment at its stored height and hash.
    let fetched2: Vec<(u64, Hash256, Option<Block>)> = plan2
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, Some(blocks[*h as usize].clone())))
        .collect();
    let confirmed2 = rt_b.apply_hidden_catchup(&fetched2).unwrap();
    assert!(
        confirmed2 >= 1,
        "the orphaned hidden payment is booked in session 2"
    );
    let l = rt_b.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(
        (status, height, bh),
        (TxStatus::Confirmed, Some(P), Some(hashes[P as usize])),
        "booked Mined at its stored height and hash"
    );
}

/// The persisted `catchup_unchecked_from` of the wallet db at `path`
/// (P4-B1-F11 decision 2) — `None` if never written, `Some("")` when
/// cleared.
fn catchup_key(path: &Path) -> Option<String> {
    WalletDb::open(path)
        .unwrap()
        .settings_get("catchup_unchecked_from")
        .unwrap()
}

/// P4-B1-F11 decision 2: a completed pass clears `catchup_unchecked_from`
/// (the whole tail fetched → nothing unchecked), so session 2's range
/// stays `(scanned_height, tip]` — it does NOT re-fetch session 1's
/// tail. The cut-short pass first persists the lowest tail height it
/// left unfetched: only verified blocks join `hidden_fetched`, so a
/// failed fetch and a missing header both count as unchecked.
#[test]
fn a_completed_pass_clears_the_key_and_session_two_does_not_refetch_the_tail() {
    let h160 = Hash160::from_stored([17; 20]);
    let funding = pay_tx(&h160, 1_000_000);
    // The hidden payment: someone else's future pays us — the shape
    // filtered blocks leave out (Core merkleblock.cpp 37-53).
    let incoming = future_tx(&h160, &funding, 500_000, 3, -1);
    const T1: u64 = 700; // session 1's tip
    const P: u64 = 650; // the payment's height — deep in session 1's tail
    const TIP: u64 = T1 + 40; // session 2's tip (chain moved a little)
    let times: Vec<u32> = (0..=TIP).map(|i| T0 + i as u32).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); (TIP + 1) as usize];
    extra[1] = vec![funding.clone()];
    extra[P as usize] = vec![incoming.clone()];
    let (dir, hashes, blocks) = make_chain("hc-tail-done", 0, &times, &extra);

    // Session 1: the freeze persists the lowest planned tail height, so
    // a killed process leaves it set.
    let (path, ledger_a) = new_ledger("hc-tail-done-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let mut fake = FakeFetcher::new(&blocks.iter().zip(hashes.iter()).collect::<Vec<_>>());
    fake.set_pause(Duration::from_millis(500));
    let fake = Arc::new(fake);
    let mut rt_a = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_a),
    )
    .with_chain_dir(dir.clone())
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, T1)))
    .with_hidden_fetcher(Some(arc_dyn(fake.clone())));
    rt_a.on_event(tip(T1, hashes[T1 as usize])).unwrap();
    assert_eq!(
        catchup_key(&path).as_deref(),
        Some("1"),
        "the freeze persists the lowest planned tail height"
    );

    // The sync's deadline cuts the first pass after its first two
    // 16-block batches (500 ms scripted pause per batch, 900 ms
    // deadline): the pass persisted what it left unfetched.
    let plan = rt_a.plan_hidden_catchup().unwrap();
    assert_eq!(plan.heights.len(), 700);
    let deadline = Instant::now() + Duration::from_millis(900);
    block_on(run_hidden_catchup(
        &*fake,
        &plan.heights,
        Some(deadline),
        |fetched| rt_a.apply_hidden_catchup(fetched),
    ))
    .unwrap();
    assert_eq!(
        catchup_key(&path).as_deref(),
        Some("33"),
        "the cut-short pass persisted the lowest tail height it left unfetched"
    );

    // The next pass (same session) fetches the remainder and, with the
    // whole tail fetched, clears the key.
    let again = rt_a.plan_hidden_catchup().unwrap();
    assert_eq!(
        again.heights.len(),
        668,
        "the remainder stays planned until the tail is fully fetched"
    );
    fake.clear_pause(); // the second pass must not sleep
    let confirmed = block_on(run_hidden_catchup(
        &*fake,
        &again.heights,
        None,
        |fetched| rt_a.apply_hidden_catchup(fetched),
    ))
    .unwrap();
    assert!(
        confirmed >= 1,
        "the completed pass booked the orphaned hidden payment"
    );
    assert_eq!(
        catchup_key(&path).as_deref(),
        Some(""),
        "the completed pass cleared the key"
    );
    let l = rt_a.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(
        (status, height, bh),
        (TxStatus::Confirmed, Some(P), Some(hashes[P as usize])),
        "the payment is booked Mined at its stored height and hash"
    );
    drop(rt_a);

    // Session 2: the key is cleared, so its range stays (T1, TIP] — it
    // does NOT re-fetch session 1's tail.
    let ledger_b = Ledger::open(&path, Params::REGTEST).unwrap();
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let c = Arc::clone(&clock);
    let fake2 = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let mut rt_b = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_b),
    )
    .with_chain_dir(dir.clone())
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((T1, TIP)))
    .with_hidden_fetcher(Some(arc_dyn(fake2.clone())));
    rt_b.on_event(tip(TIP, hashes[TIP as usize])).unwrap();

    let plan2 = rt_b.plan_hidden_catchup().unwrap();
    assert_eq!(
        plan2.heights.len(),
        40,
        "session 2 plans only (T1, TIP] — it does not re-fetch session 1's tail"
    );
    assert_eq!(
        plan2.heights.first().copied(),
        Some((T1 + 1, hashes[(T1 + 1) as usize])),
    );
}

/// P4-B1-F11 decision 2: a process killed right after the freeze — no
/// plan, no pass, no post-pass write — still leaves the tail set by the
/// freeze's persist, so the next session plans it again. The window cap
/// and the gap warning are unchanged: the extended floor now spans more
/// than the window, so 720 heights are planned (capped) and the payment
/// sits inside them.
#[test]
fn a_pass_killed_after_the_freeze_is_planned_again_next_session() {
    let h160 = Hash160::from_stored([17; 20]);
    let funding = pay_tx(&h160, 1_000_000);
    // The hidden payment: someone else's future pays us — the shape
    // filtered blocks leave out (Core merkleblock.cpp 37-53).
    let incoming = future_tx(&h160, &funding, 500_000, 3, -1);
    const T1: u64 = 700; // session 1's tip
    const P: u64 = 650; // the payment's height — deep in session 1's tail
    const TIP: u64 = T1 + 40; // session 2's tip (chain moved a little)
    let times: Vec<u32> = (0..=TIP).map(|i| T0 + i as u32).collect();
    let mut extra: Vec<Vec<RawTx>> = vec![Vec::new(); (TIP + 1) as usize];
    extra[1] = vec![funding.clone()];
    extra[P as usize] = vec![incoming.clone()];
    let (dir, hashes, blocks) = make_chain("hc-tail-killed", 0, &times, &extra);

    // Session 1: the freeze persists the lowest planned tail height,
    // then the process dies — no plan, no pass, no post-pass write.
    let (path, ledger_a) = new_ledger("hc-tail-killed-w", &h160);
    let clock = Arc::new(AtomicU64::new(0));
    let c = Arc::clone(&clock);
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let fake = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let mut rt_a = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_a),
    )
    .with_chain_dir(dir.clone())
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((0, T1)))
    .with_hidden_fetcher(Some(arc_dyn(fake)));
    rt_a.on_event(tip(T1, hashes[T1 as usize])).unwrap();
    assert_eq!(
        catchup_key(&path).as_deref(),
        Some("1"),
        "the freeze persisted the lowest planned tail height"
    );
    drop(rt_a); // the kill: no post-pass write happened

    // Session 2: a fresh process. Its Scan formula would freeze
    // (scanned_height, tip] = (T1, TIP] — but the persisted key extends
    // the floor down to the killed session's tail (0, TIP]. The tail
    // now spans 741 > window 720: the cap stands (720 planned, the
    // oldest 20 stay for another pass) and the payment is inside.
    let ledger_b = Ledger::open(&path, Params::REGTEST).unwrap();
    let (tx, _rx) = broadcast::channel::<Event>(16);
    let c = Arc::clone(&clock);
    let fake2 = Arc::new(FakeFetcher::new(
        &blocks.iter().zip(hashes.iter()).collect::<Vec<_>>(),
    ));
    let mut rt_b = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(move || c.load(Ordering::Relaxed)),
        Some(ledger_b),
    )
    .with_chain_dir(dir.clone())
    .with_watch(WatchSet {
        hash160s: vec![h160],
        outpoints: Vec::new(),
        keyed: Default::default(),
        pubkeys: Vec::new(),
    })
    .with_catchup_range(Some((T1, TIP)))
    .with_hidden_fetcher(Some(arc_dyn(fake2.clone())));
    rt_b.on_event(tip(TIP, hashes[TIP as usize])).unwrap();

    let plan2 = rt_b.plan_hidden_catchup().unwrap();
    assert!(
        plan2.heights.iter().any(|(h, _)| *h == P),
        "session 2 must re-plan height {P}: the killed session left it unfetched"
    );
    assert_eq!(
        plan2.heights.len(),
        720,
        "the window cap stands on the extended floor"
    );
    assert_eq!(
        plan2.heights.first().copied(),
        Some((21, hashes[21])),
        "the oldest 20 of the tail wait for the next pass"
    );

    // And the re-planned pass books the payment — the end-to-end point
    // of the finding.
    let fetched2: Vec<(u64, Hash256, Option<Block>)> = plan2
        .heights
        .iter()
        .map(|(h, hash)| (*h, *hash, Some(blocks[*h as usize].clone())))
        .collect();
    let confirmed2 = rt_b.apply_hidden_catchup(&fetched2).unwrap();
    assert!(
        confirmed2 >= 1,
        "the orphaned hidden payment is booked in session 2"
    );
    let l = rt_b.ledger().unwrap();
    let (status, height, bh) = tx_row(l, &incoming.txid());
    assert_eq!(
        (status, height, bh),
        (TxStatus::Confirmed, Some(P), Some(hashes[P as usize])),
        "booked Mined at its stored height and hash"
    );
}

// ── P4F-17: real-bytes fixture B (mainnet type-7 block) ──────────────────

/// The worktree root (two levels above the crate manifest dir).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir under the repo")
        .to_path_buf()
}

/// Fixture B (test-vectors/block/mainnet_type7_block.json): the captured
/// raw mainnet block decodes with our codec, proves against the recorded
/// merkle root, and holds exactly one type-7 future at pos 1 — the tx a
/// merkleblock can never carry (Core `merkleblock.cpp` allowedTxTypes).
#[test]
fn real_mainnet_type7_block_proves_and_holds_one_future() {
    let path = repo_root().join("test-vectors/block/mainnet_type7_block.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let v: serde_json::Value = serde_json::from_str(&text).expect("fixture B parses");

    // Decode the node's raw wire bytes (getblock <hash> 0).
    let hex = v["raw_block"].as_str().expect("raw block hex");
    let raw: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect();
    let block = Block::decode(&mut Decoder::new(&raw)).expect("the real block decodes");

    let root = Hash256::from_display_hex(v["merkle_root"].as_str().expect("root hex"))
        .expect("the fixture root is display hex");
    assert_eq!(
        block.header.hash().to_display_hex(),
        v["block_hash"].as_str().expect("block hash"),
        "sha256d(header) must equal the node's getblockhash"
    );
    assert_eq!(block.header.merkle_root, root);
    verify_full_block(&block, root).expect("the real block proves against the recorded root");

    // Exactly one hidden (type > 5) tx, at pos 1, with the node's txid.
    let types: Vec<u16> = block.transactions.iter().map(|t| t.tx_type).collect();
    let special: Vec<usize> = (0..types.len()).filter(|&i| types[i] > 5).collect();
    assert_eq!(
        special,
        vec![1],
        "exactly one type-7 tx at pos 1; types: {types:?}"
    );
    assert_eq!(
        block.transactions[1].txid(),
        Hash256::from_display_hex(v["txs"][1]["txid"].as_str().expect("type-7 txid"))
            .expect("display hex"),
        "the decoded tx re-hashes to the node's txid"
    );
}
