//! P6-X123: a private import reads every block that can hold a future or an
//! asset transaction, without a network.
//!
//! Core leaves those (v3, types 7..=10) out of filtered blocks, so the scan
//! never sees one. The full-block catch-up reads the blocks of a list (the
//! mainnet heights that hold any, up to the list's end) and every block above
//! the list's end. Before this card it read the last 720 blocks only: a coin
//! an older future had spent stayed spendable, its change was missing, and so
//! were assets created in the wallet.
//!
//! The rig is a chain of stored headers whose blocks hold a few transactions,
//! a side that delivers what filtered blocks do, a fetcher that serves full
//! blocks, and a wallet of fixed addresses over its own ledger file.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rl_core::api::{Event, SyncPhase, SyncProgress};
use rl_core::hidden_heights::HiddenList;
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBlockFetcher, HiddenCatchupPlan, HiddenFetchError, MempoolPhase,
    PumpRound, PumpScanBatch, ScanBatch, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
    WalletWatch, run_hidden_slices,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::Block;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_store::WalletDb;
use rl_wallet::ledger::Ledger;
use rusqlite::Connection;
use tokio::sync::broadcast;

use crate::hidden_catchup::make_chain;

const T0: u32 = 1_614_369_600;
/// The wallet's address, its change address, and one that only a payment to
/// `CHANGE` brings into the window ([`Wallet::grows`]).
const ME: Hash160 = Hash160::from_stored([0x22; 20]);
const CHANGE: Hash160 = Hash160::from_stored([0x23; 20]);
const BEYOND: Hash160 = Hash160::from_stored([0x24; 20]);
const STRANGER: Hash160 = Hash160::from_stored([0x99; 20]);

fn p2pkh(h: Hash160) -> Vec<u8> {
    [0x76, 0xa9, 0x14]
        .into_iter()
        .chain(h.as_bytes().to_vec())
        .chain([0x88, 0xac])
        .collect()
}

/// A normal transaction spending `from` and paying `outs`.
fn normal(from: (Txid, u32), outs: &[(Hash160, u64)]) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: from.0,
                vout: from.1,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: outs
            .iter()
            .map(|(h, value)| TxOut {
                script: p2pkh(*h),
                value: *value,
            })
            .collect(),
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A payment from outside the wallet.
fn paid_by_stranger(n: u32, outs: &[(Hash160, u64)]) -> RawTx {
    normal((Txid::from_stored([7; 32]), n), outs)
}

/// [`normal`] as a future (v3, type 7): filtered blocks leave it out. Its
/// output 0 is the locked one.
fn future(from: (Txid, u32), outs: &[(Hash160, u64)]) -> RawTx {
    let payload = FutureTx {
        version: 1,
        maturity: 1,
        lock_time: 0,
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
    let mut tx = normal(from, outs);
    tx.version = 3;
    tx.tx_type = 7;
    tx.extra_payload = e.finish();
    tx
}

/// The live side's shape: the scan and step 2 deliver what filtered blocks do.
struct Node {
    hashes: Vec<Hash256>,
    txs: Vec<(u64, RawTx)>,
    tip: AtomicU64,
    db: PathBuf,
    last_watch: Mutex<WatchSet>,
    /// Every start the runtime's own scan asked for.
    asks: Mutex<Vec<u64>>,
    prunes: AtomicU64,
    /// No scan peer.
    down: AtomicBool,
}

impl Node {
    fn tip(&self) -> u64 {
        self.tip.load(Ordering::SeqCst)
    }

    fn events(&self, watch: &WatchSet, start: u64, end: u64) -> Vec<SpvEvent> {
        let pays = |tx: &RawTx| {
            (tx.outputs.iter()).any(|o| watch.hash160s.iter().any(|h| o.script == p2pkh(*h)))
        };
        let spends = |tx: &RawTx| (tx.inputs.iter()).any(|i| watch.outpoints.contains(&i.prev_out));
        self.txs
            .iter()
            .filter(|(h, tx)| {
                (start..=end).contains(h)
                    && !tx.hidden_from_filtered_blocks()
                    && (pays(tx) || spends(tx))
            })
            .map(|(h, tx)| {
                let __x162 = tx.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: *h,
                    block_hash: self.hashes[*h as usize],
                }
            })
            .collect()
    }
}

impl SpvSide for Node {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let tip = self.tip();
        Ok(HeaderPhase {
            tip,
            hash: self.hashes[tip as usize],
            pow_verified_through: tip,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }
    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: None,
            live: true,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.tip(),
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "no scan peer".into(),
            });
        }
        *self.last_watch.lock().unwrap() = watch.clone();
        self.asks.lock().unwrap().push(start);
        let tip = self.tip();
        Ok(ScanBatch {
            scanned: tip,
            events: self.events(watch, start, tip),
            withheld: Vec::new(),
            done: true,
        })
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn pump_round(&self) -> PumpRound {
        let tip = self.tip();
        let marker = setting(&self.db, "scanned_height").parse::<u64>();
        let scan = match marker {
            Ok(marker) if marker < tip => vec![PumpScanBatch {
                events: self.events(&self.last_watch.lock().unwrap(), marker + 1, tip),
                resume: tip,
                scanned: tip,
                withheld: Vec::new(),
            }],
            _ => Vec::new(),
        };
        PumpRound {
            head: vec![SpvEvent::Tip {
                height: tip,
                hash: self.hashes[tip as usize],
                pow_verified_through: tip,
                chainlocked_height: None,
                agreed: true,
            }],
            scan,
            tail: Vec::new(),
            mempool_skipped: false,
        }
    }
    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        *self.last_watch.lock().unwrap() = watch.clone();
        Ok(())
    }
    fn prune_after_scan(&self, _min_wallet_tx: Option<u64>) {
        self.prunes.fetch_add(1, Ordering::SeqCst);
    }
}

/// Serves the chain's full blocks by hash, except the heights in `silent`.
struct Fetcher {
    blocks: HashMap<Hash256, (u64, Block)>,
    silent: Mutex<Vec<u64>>,
    /// The heights of every `fetch_many`.
    asked: Mutex<Vec<Vec<u64>>>,
}

impl HiddenBlockFetcher for Fetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        let found = self
            .blocks
            .get(&hash)
            .filter(|(h, _)| !self.silent.lock().unwrap().contains(h))
            .map(|(_, b)| b.clone());
        Box::pin(async move {
            found.ok_or(HiddenFetchError {
                endpoint: "fake".into(),
                reason: "silent".into(),
            })
        })
    }

    fn fetch_many<'a>(
        &'a self,
        hashes: &'a [Hash256],
        _deadline: Option<std::time::Instant>,
    ) -> Pin<Box<dyn Future<Output = Vec<Result<Block, HiddenFetchError>>> + Send + 'a>> {
        let heights = hashes.iter().map(|h| self.blocks[h].0).collect();
        self.asked.lock().unwrap().push(heights);
        Box::pin(async move {
            let mut out = Vec::new();
            for h in hashes {
                out.push(self.fetch(*h).await);
            }
            out
        })
    }
}

/// A wallet of fixed addresses; a payment to a key of `grows` brings the
/// address it names into the window.
struct Wallet {
    db: PathBuf,
    window: Mutex<Vec<Hash160>>,
    grows: BTreeMap<Hash160, Hash160>,
}

impl Wallet {
    fn row(&self, h: &Hash160) {
        let _ = Connection::open(&self.db).unwrap().execute(
            "INSERT OR IGNORE INTO addresses (account, chain, derivation_index, address) \
             VALUES (0, 0, ?1, ?2)",
            rusqlite::params![
                i64::from(h.as_bytes()[0]),
                Address::p2pkh(*h).display(&Params::REGTEST)
            ],
        );
    }
}

impl WalletWatch for Wallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let conn = Connection::open(&self.db).unwrap();
        let mut st = conn
            .prepare("SELECT txid, vout FROM utxos WHERE spent_by_txid IS NULL")
            .unwrap();
        let outpoints = st
            .query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, u32>(1)?)))
            .unwrap()
            .map(|row| {
                let (txid, vout) = row.unwrap();
                OutPoint {
                    txid: Txid::from_stored(txid.try_into().unwrap()),
                    vout,
                }
            })
            .collect();
        Ok(WatchSet {
            hash160s: self.window.lock().unwrap().clone(),
            outpoints,
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        self.row(hash);
        if let Some(new) = self.grows.get(hash) {
            let mut window = self.window.lock().unwrap();
            if !window.contains(new) {
                window.push(*new);
            }
        }
        Ok(())
    }
}

fn setting(db: &Path, key: &str) -> String {
    WalletDb::open(db)
        .unwrap()
        .settings_get(key)
        .unwrap()
        .unwrap_or_default()
}

/// What a test's chain and list are.
struct Shape<'a> {
    tip: u64,
    /// Blocks above the tip, for later.
    more: u64,
    txs: &'a [(u64, &'a RawTx)],
    listed: &'a [u64],
    end: u64,
    /// The wallet is open when the app starts (else it appears in a round).
    open: bool,
    /// A payment to `CHANGE` brings `BEYOND` into the window.
    grows: bool,
}

impl Default for Shape<'_> {
    fn default() -> Self {
        Self {
            tip: 3_000,
            more: 0,
            txs: &[],
            listed: &[],
            end: 1_000,
            open: true,
            grows: false,
        }
    }
}

struct Rig {
    rt: SpvRuntime,
    node: Arc<Node>,
    fetcher: Arc<Fetcher>,
    wallet: Wallet,
    db: PathBuf,
    chain: PathBuf,
    list: HiddenList,
    rx: broadcast::Receiver<Event>,
    /// What the step line was told, slice by slice.
    shown: Vec<usize>,
}

impl Rig {
    fn new(tag: &str, shape: &Shape<'_>) -> Self {
        let len = (shape.tip + shape.more + 1) as usize;
        let mut extra = vec![Vec::new(); len];
        for (h, tx) in shape.txs {
            extra[*h as usize].push((*tx).clone());
        }
        let times: Vec<u32> = (0..len as u32).map(|i| T0 + 120 * i).collect();
        let (chain, hashes, blocks) = make_chain(tag, 0, &times, &extra);
        let db = chain.join("wallet.sqlite");
        drop(Ledger::create(&db, Params::REGTEST).unwrap());
        // As an import leaves it.
        let w = WalletDb::open(&db).unwrap();
        w.settings_set("scan_from", "1").unwrap();
        w.settings_set("first_scan_pending", "1").unwrap();
        drop(w);
        let wallet = Wallet {
            db: db.clone(),
            window: Mutex::new(match shape.open {
                true => vec![ME, CHANGE],
                false => Vec::new(),
            }),
            grows: match shape.grows {
                true => BTreeMap::from([(CHANGE, BEYOND)]),
                false => BTreeMap::new(),
            },
        };
        wallet.row(&ME);
        wallet.row(&CHANGE);
        let node = Arc::new(Node {
            hashes: hashes.clone(),
            txs: shape.txs.iter().map(|(h, t)| (*h, (*t).clone())).collect(),
            tip: AtomicU64::new(shape.tip),
            db: db.clone(),
            last_watch: Mutex::default(),
            asks: Mutex::default(),
            prunes: AtomicU64::new(0),
            down: AtomicBool::new(false),
        });
        let fetcher = Arc::new(Fetcher {
            blocks: hashes
                .iter()
                .zip(blocks)
                .enumerate()
                .map(|(h, (hash, b))| (*hash, (h as u64, b)))
                .collect(),
            silent: Mutex::default(),
            asked: Mutex::default(),
        });
        let list = HiddenList::from_heights(shape.listed.to_vec(), shape.end);
        let (rt, rx) = runtime(&node, &fetcher, &db, &chain, &list);
        Rig {
            rt,
            node,
            fetcher,
            wallet,
            db,
            chain,
            list,
            rx,
            shown: Vec::new(),
        }
    }

    /// The app starts again on the same wallet.
    fn restart(&mut self) {
        let (rt, rx) = runtime(&self.node, &self.fetcher, &self.db, &self.chain, &self.list);
        (self.rt, self.rx) = (rt, rx);
        self.fetcher.asked.lock().unwrap().clear();
    }

    fn startup(&mut self) {
        self.rt.startup(&self.wallet).unwrap();
    }

    fn pump(&mut self) {
        self.rt.pump(&self.wallet).unwrap();
    }

    fn plan(&mut self) -> Vec<u64> {
        let plan = self.rt.plan_hidden_catchup().unwrap();
        plan.heights.iter().map(|(h, _)| *h).collect()
    }

    /// One pass, as the app runs it: how many transactions it booked.
    fn pass(&mut self) -> usize {
        let plan = self.rt.plan_hidden_catchup().unwrap();
        let (fetcher, shown) = (self.fetcher.clone(), &mut self.shown);
        let (rt, wallet) = (&mut self.rt, &self.wallet);
        let n = block_on(run_hidden_slices(
            &*fetcher,
            &plan,
            None,
            |left| shown.push(left),
            |fetched| rt.catch_up_hidden_slice(wallet, fetched),
        ))
        .unwrap();
        self.rt.end_hidden_pass();
        n
    }

    /// Rounds until nothing is planned; how many passes booked something.
    fn rounds(&mut self) -> usize {
        let mut finds = 0;
        for _ in 0..20 {
            self.pump();
            if self.plan().is_empty() {
                return finds;
            }
            finds += usize::from(self.pass() > 0);
        }
        panic!("the rounds never end: {:?}", self.plan());
    }

    /// The heights asked for since the last call, one list per fetch.
    fn asked(&self) -> Vec<Vec<u64>> {
        std::mem::take(&mut *self.fetcher.asked.lock().unwrap())
    }

    /// The starts of the runtime's own scans since the last call.
    fn scans(&self) -> Vec<u64> {
        std::mem::take(&mut *self.node.asks.lock().unwrap())
    }

    fn balance(&self) -> u64 {
        let sum: Option<i64> = Connection::open(&self.db)
            .unwrap()
            .query_row(
                "SELECT SUM(amount_sat) FROM utxos WHERE spent_by_txid IS NULL \
                 AND status IN ('Confirmed', 'Final')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        sum.unwrap_or(0) as u64
    }

    /// Every sync report since the last call.
    fn reports(&mut self) -> Vec<SyncProgress> {
        let mut all = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(Event::Sync(p)) => all.push(p),
                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return all,
            }
        }
    }

    /// The wallet's word on its balance: the last report, and the saved
    /// first-scan flag (sends are refused while it stands). One that ends open
    /// was never called done on the way: a first-scan screen stops at the
    /// first report that reads so.
    fn settled(&mut self) -> Option<bool> {
        let pending = setting(&self.db, "first_scan_pending") != "0";
        let all = self.reports();
        let reads_done = |p: &SyncProgress| match p.phase {
            SyncPhase::SteadyState => true,
            SyncPhase::Scanning => p.height >= p.target_height,
            _ => false,
        };
        let done = reads_done(all.last()?);
        assert_eq!(done, !pending, "{:?}", all.last());
        if !done {
            assert!(!all.iter().any(reads_done), "{all:?}");
        }
        Some(done)
    }

    fn unread_from(&self) -> String {
        setting(&self.db, "catchup_unchecked_from")
    }
}

fn runtime(
    node: &Arc<Node>,
    fetcher: &Arc<Fetcher>,
    db: &Path,
    chain: &Path,
    list: &HiddenList,
) -> (SpvRuntime, broadcast::Receiver<Event>) {
    let (tx, rx) = broadcast::channel::<Event>(4_096);
    let fetcher: Arc<dyn HiddenBlockFetcher> = fetcher.clone();
    let rt = SpvRuntime::new(
        Chain::Regtest,
        node.clone(),
        None,
        tx,
        Box::new(|| 1_700_000_000),
        Some(Ledger::open(db, Params::REGTEST).unwrap()),
    )
    .with_wallet_db(Some(db.to_path_buf()))
    .with_chain_dir(chain.to_path_buf())
    .with_hidden_fetcher(Some(fetcher))
    .with_hidden_list(Some(list.clone()));
    (rt, rx)
}

fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

/// The owner's case: a coin paid at block 100, an old future that spends it
/// at block 200 with change back to the wallet.
fn old_future() -> (RawTx, RawTx) {
    let fund = paid_by_stranger(0, &[(ME, 1_000)]);
    let spend = future((fund.txid(), 0), &[(STRANGER, 600), (CHANGE, 399)]);
    (fund, spend)
}

/// Before: 2,280 blocks above block 200 were outside the window, the coin
/// stayed spendable and the change was missing.
#[test]
fn an_old_future_is_found_by_a_private_import() {
    let (fund, spend) = old_future();
    let mut r = Rig::new(
        "x123-old",
        &Shape {
            txs: &[(100, &fund), (200, &spend)],
            listed: &[200, 900],
            ..Shape::default()
        },
    );
    r.startup();
    assert_eq!(r.balance(), 1_000, "the scan sees the payment only");
    assert_eq!(r.settled(), Some(false), "not the final balance");
    assert_eq!(r.unread_from(), "200");
    assert_eq!(r.rounds(), 1);
    assert_eq!(r.balance(), 399);
    assert_eq!(r.unread_from(), "");
    assert_eq!(setting(&r.db, "first_scan_pending"), "0", "settled");
}

/// The filter sees a spend that pays only strangers through the coin's
/// outpoint, and the change of a hidden transaction is no coin of the scan's.
#[test]
fn a_spend_of_its_change_is_found_too() {
    let (fund, spend) = old_future();
    let on = normal((spend.txid(), 1), &[(STRANGER, 398)]);
    let mut r = Rig::new(
        "x123-change",
        &Shape {
            txs: &[(100, &fund), (200, &spend), (300, &on)],
            listed: &[200],
            ..Shape::default()
        },
    );
    r.startup();
    r.scans();
    assert_eq!(r.pass(), 1);
    assert_eq!(r.balance(), 399);
    assert_eq!(setting(&r.db, "scan_growth_floor"), "199");
    assert_eq!(r.settled(), Some(false), "the re-check is owed");
    r.pump();
    assert_eq!(r.balance(), 0);
    assert_eq!(r.scans(), vec![200], "one re-check, from the find");
    assert_eq!(r.settled(), Some(true));
}

/// Nothing is known about the blocks above the list's end: all are read, once.
#[test]
fn blocks_above_the_list_end_are_all_read() {
    let receipt = future((Txid::from_stored([8; 32]), 0), &[(STRANGER, 5), (ME, 77)]);
    let mut r = Rig::new(
        "x123-dense",
        &Shape {
            txs: &[(1_500, &receipt)],
            listed: &[10, 1_000],
            ..Shape::default()
        },
    );
    r.startup();
    assert_eq!(r.rounds(), 1);
    assert_eq!(r.balance(), 77);
    let all: Vec<u64> = [10, 1_000].into_iter().chain(1_001..=3_000).collect();
    assert_eq!(r.asked(), vec![all], "one fetch, every height once");
    assert_eq!(r.unread_from(), "");
}

/// The app is closed after the scan, before a block was read in full.
#[test]
fn a_cut_import_reads_the_list_in_the_next_session() {
    let (fund, spend) = old_future();
    let mut r = Rig::new(
        "x123-cut",
        &Shape {
            txs: &[(100, &fund), (200, &spend)],
            listed: &[200],
            ..Shape::default()
        },
    );
    r.startup();
    assert_eq!(setting(&r.db, "scanned_height"), "3000");
    assert_eq!(r.node.prunes.load(Ordering::SeqCst), 0);
    r.restart();
    r.startup();
    assert_eq!(r.settled(), Some(false), "nor is it final in this session");
    assert_eq!(r.pass(), 1);
    assert_eq!(r.asked()[0][..2], [200, 1_001]);
    // Closed again, before the re-check; the list is not asked for again.
    r.restart();
    r.startup();
    r.rounds();
    assert_eq!(r.asked(), Vec::<Vec<u64>>::new());
    assert_eq!(r.balance(), 399);
    assert_eq!(setting(&r.db, "first_scan_pending"), "0", "settled");
}

/// The listed part is one slice, so its finds share one re-check.
#[test]
fn two_finds_in_the_list_cost_one_recheck() {
    let (fund, spend) = old_future();
    let fund2 = paid_by_stranger(1, &[(ME, 500)]);
    let spend2 = future((fund2.txid(), 0), &[(STRANGER, 300), (CHANGE, 199)]);
    // A hidden spend of the first find's change, too.
    let spend3 = future((spend.txid(), 1), &[(STRANGER, 398)]);
    let mut r = Rig::new(
        "x123-two",
        &Shape {
            txs: &[
                (100, &fund),
                (200, &spend),
                (400, &fund2),
                (800, &spend2),
                (900, &spend3),
            ],
            listed: &[200, 500, 800, 900],
            ..Shape::default()
        },
    );
    r.startup();
    r.scans();
    assert_eq!(r.rounds(), 1, "one pass found all three");
    assert_eq!(r.scans(), vec![200]);
    assert_eq!(r.balance(), 199);
    assert_eq!(r.asked().len(), 1, "and no block is read twice");
}

/// A find that grows the window: the blocks from it up are read once more
/// when its re-check is done, and only once more.
#[test]
fn a_find_that_grows_the_window_reads_its_blocks_once_more() {
    let (fund, spend) = old_future();
    // A normal payment to the new address, and a hidden spend of it that pays
    // nobody here: the first read could not know it.
    let more = paid_by_stranger(2, &[(BEYOND, 50)]);
    let away = future((more.txid(), 0), &[(STRANGER, 49)]);
    let mut r = Rig::new(
        "x123-grow",
        &Shape {
            txs: &[(100, &fund), (200, &spend), (300, &more), (600, &away)],
            listed: &[150, 200, 600],
            grows: true,
            ..Shape::default()
        },
    );
    r.startup();
    r.scans();
    r.rounds();
    assert_eq!(r.balance(), 399);
    let lists: Vec<Vec<u64>> = (r.asked().iter())
        .map(|heights| heights.iter().copied().filter(|h| *h <= 1_000).collect())
        .collect();
    assert_eq!(lists, vec![vec![150, 200, 600], vec![200, 600]]);
    assert_eq!(setting(&r.db, "first_scan_pending"), "0", "settled");
}

/// The GUI's import: the app runs, the wallet appears in a round. Its blocks
/// are read too (before, none was), and a find is re-checked from its block,
/// not from the wallet's start.
#[test]
fn an_import_into_the_running_app_reads_the_list() {
    let (fund, spend) = old_future();
    let mut r = Rig::new(
        "x123-appear",
        &Shape {
            txs: &[(100, &fund), (200, &spend)],
            listed: &[200],
            open: false,
            ..Shape::default()
        },
    );
    r.startup();
    r.pump();
    assert!(r.plan().is_empty(), "no wallet yet");
    r.reports();
    r.wallet.window.lock().unwrap().extend([ME, CHANGE]);
    r.pump();
    assert_eq!(r.balance(), 1_000);
    assert_eq!(r.settled(), Some(false));
    r.scans();
    assert_eq!(r.rounds(), 1);
    assert_eq!(r.balance(), 399);
    assert_eq!(r.scans(), vec![200]);
    assert_eq!(setting(&r.db, "first_scan_pending"), "0", "settled");
}

/// A block is proved against its stored header: the prune after the scan
/// waits for the list.
#[test]
fn the_headers_stay_until_the_list_is_read() {
    for open in [true, false] {
        let (fund, spend) = old_future();
        let mut r = Rig::new(
            if open { "x123-prune" } else { "x123-prune-2" },
            &Shape {
                txs: &[(100, &fund), (200, &spend)],
                listed: &[200],
                open,
                ..Shape::default()
            },
        );
        r.startup();
        let before = r.node.prunes.load(Ordering::SeqCst);
        if !open {
            r.wallet.window.lock().unwrap().extend([ME, CHANGE]);
        }
        r.pump();
        assert_eq!(r.node.prunes.load(Ordering::SeqCst), before, "{open}");
        r.rounds();
        r.pump();
        // The appeared wallet's store was not extended for it: no prune owed.
        let after = before + u64::from(open);
        assert_eq!(r.node.prunes.load(Ordering::SeqCst), after, "{open}");
    }
}

/// The blocks that came while the app ran (a long first scan, a sleeping PC)
/// are read in full too, in this session or, if it was closed first, in the
/// next.
#[test]
fn blocks_that_came_while_the_app_ran_are_read() {
    let fund = paid_by_stranger(0, &[(ME, 1_000)]);
    let spend = future((fund.txid(), 0), &[(STRANGER, 600), (CHANGE, 399)]);
    let spend2 = future((spend.txid(), 1), &[(STRANGER, 398)]);
    let mut r = Rig::new(
        "x123-new",
        &Shape {
            tip: 1_200,
            more: 20,
            txs: &[(100, &fund), (1_205, &spend), (1_212, &spend2)],
            ..Shape::default()
        },
    );
    r.startup();
    r.rounds();
    assert_eq!(r.balance(), 1_000);
    assert_eq!(r.settled(), Some(true));
    r.asked();
    r.node.tip.store(1_210, Ordering::SeqCst);
    r.rounds();
    assert_eq!(r.balance(), 399);
    assert_eq!(r.asked(), vec![(1_201..=1_210).collect::<Vec<_>>()]);
    // Scanned, and closed before the pass.
    r.node.tip.store(1_215, Ordering::SeqCst);
    r.pump();
    assert_eq!(setting(&r.db, "scanned_height"), "1215");
    r.restart();
    r.startup();
    r.rounds();
    assert_eq!(r.asked()[0], (1_211..=1_215).collect::<Vec<_>>());
    assert_eq!(r.balance(), 0);
    // Nothing is left for a third session.
    r.restart();
    r.startup();
    assert!(r.plan().is_empty());
    assert_eq!(r.settled(), Some(true));
}

/// A reorg below this session's range: the new blocks are read in full, also
/// when the app is closed before that.
#[test]
fn the_blocks_of_a_reorg_below_the_range_are_read() {
    for close in [false, true] {
        let mut r = Rig::new(
            if close { "x123-fork-2" } else { "x123-fork" },
            &Shape {
                tip: 1_100,
                ..Shape::default()
            },
        );
        r.startup();
        r.rounds();
        // A session whose range is empty.
        r.restart();
        r.startup();
        assert!(r.plan().is_empty());
        r.rt.on_event(SpvEvent::Reorg { fork_height: 1_090 })
            .unwrap();
        assert_eq!(r.unread_from(), "1091");
        if close {
            r.restart();
            r.startup();
        }
        r.pump();
        assert_eq!(r.plan(), (1_091..=1_100).collect::<Vec<_>>(), "{close}");
    }
}

/// A listed block no peer serves: nothing is called final, the rest is read
/// and booked, and the block is asked for again.
#[test]
fn an_unserved_block_keeps_the_balance_open() {
    let (fund, spend) = old_future();
    let mut r = Rig::new(
        "x123-silent",
        &Shape {
            txs: &[(100, &fund), (200, &spend)],
            listed: &[50, 200],
            ..Shape::default()
        },
    );
    r.fetcher.silent.lock().unwrap().push(50);
    r.startup();
    assert_eq!(r.pass(), 1);
    assert_eq!(r.unread_from(), "50");
    r.pump();
    assert_eq!(r.settled(), Some(false));
    assert_eq!(r.plan(), vec![50]);
    assert_eq!(r.pass(), 0, "still silent");
    assert_eq!(setting(&r.db, "first_scan_pending"), "1");
    r.fetcher.silent.lock().unwrap().clear();
    r.pass();
    assert_eq!(r.settled(), Some(true), "said by the pass itself");
    assert_eq!(r.balance(), 399);
}

/// The other chains: no list, the window and its warning.
#[test]
fn a_chain_without_a_list_keeps_the_window() {
    let (fund, spend) = old_future();
    let mut r = Rig::new(
        "x123-window",
        &Shape {
            txs: &[(100, &fund), (200, &spend)],
            listed: &[200],
            ..Shape::default()
        },
    );
    r.rt = runtime(&r.node, &r.fetcher, &r.db, &r.chain, &r.list)
        .0
        .with_hidden_list(None);
    r.startup();
    assert_eq!(r.plan(), (2_281..=3_000).collect::<Vec<_>>());
    assert_eq!(setting(&r.db, "hidden_through"), "");
}

/// Two fakes' worth of slices: sizes, and what ends a pass early.
#[test]
fn a_long_plan_is_read_in_slices() {
    struct Sizes(Mutex<Vec<usize>>, bool);
    impl HiddenBlockFetcher for Sizes {
        fn fetch<'a>(
            &'a self,
            _hash: Hash256,
        ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
            unreachable!("the pass fetches many")
        }
        fn fetch_many<'a>(
            &'a self,
            hashes: &'a [Hash256],
            _deadline: Option<std::time::Instant>,
        ) -> Pin<Box<dyn Future<Output = Vec<Result<Block, HiddenFetchError>>> + Send + 'a>>
        {
            self.0.lock().unwrap().push(hashes.len());
            let block = blocks().remove(0);
            let served = self.1;
            Box::pin(async move {
                (0..hashes.len())
                    .map(|_| match served {
                        true => Ok(block.clone()),
                        false => Err(HiddenFetchError {
                            endpoint: "fake".into(),
                            reason: "silent".into(),
                        }),
                    })
                    .collect()
            })
        }
    }
    fn blocks() -> Vec<Block> {
        make_chain("x123-slices", 0, &[T0], &[vec![]]).2
    }
    let plan = |first| HiddenCatchupPlan {
        heights: (1..=14_000).map(|h| (h, Hash256::ZERO)).collect(),
        first,
    };
    // Run over `plan`; `apply` answers slice `n` (from 1) with "a floor stands".
    let run = |plan: HiddenCatchupPlan, served: bool, floor_at: usize, stop_at: usize| {
        let fetcher = Sizes(Mutex::default(), served);
        let (mut shown, mut n, mut top) = (Vec::new(), 0, 0);
        let stop = Arc::new(AtomicBool::new(false));
        rl_spv::scan::scanner::set_stop_flag(Some(stop.clone()));
        let out = block_on(run_hidden_slices(
            &fetcher,
            &plan,
            None,
            |left| shown.push(left),
            |fetched| {
                n += 1;
                assert_eq!(fetched[0].0, top + 1, "in order");
                top = fetched[fetched.len() - 1].0;
                if n == stop_at {
                    stop.store(true, Ordering::SeqCst);
                }
                Ok((1, n == floor_at))
            },
        ));
        rl_spv::scan::scanner::set_stop_flag(None);
        assert_eq!(out.unwrap(), n);
        (fetcher.0.into_inner().unwrap(), shown)
    };
    assert_eq!(
        run(plan(4_000), true, 0, 0),
        (
            vec![4_000, 4_000, 4_000, 2_000],
            vec![14_000, 10_000, 6_000, 2_000]
        )
    );
    // A longer listed part stays in one slice.
    assert_eq!(run(plan(9_000), true, 0, 0).0, vec![9_000, 4_000, 1_000]);
    // A growth floor, a closing app, and peers that serve nothing.
    assert_eq!(run(plan(4_000), true, 2, 0).0, vec![4_000; 2]);
    assert_eq!(run(plan(4_000), true, 0, 1).0, vec![4_000]);
    assert_eq!(run(plan(4_000), false, 0, 0).0, vec![4_000]);
}
