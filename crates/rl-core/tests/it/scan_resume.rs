//! P6-A2m: a synced wallet's next launch must not rescan from near its
//! birthday.
//!
//! P3-H7's withheld-payment cap pins the persisted resume point below
//! the lowest withheld height — right for a genuine payment a peer
//! withheld (Fable F20), but the scan's designed 2 % bloom false-positive
//! rate (PLAN §3.11/§5.8) also lands unservable third-party txs in the
//! same list, and a month of history then costs a whole-range rescan at
//! every launch (P6-A2a: `scanned_height` stuck at 1440837 while the
//! wallet synced to 1473412; the next `rl-cli sync` re-scanned ~32,600
//! blocks).
//!
//! The fix resolves the withheld list at the end of a clean scan, on the
//! hidden-tx catch-up path (P5 F4/F5/F6): each withheld height fetches
//! its one full block (the wired [`rl_core::spv::HiddenBlockFetcher`]),
//! proved against the stored header's merkle root, and the tx is
//! classified — served + unrelated is a false positive (dropped, so the
//! resume point reaches the scan's tip); served + watching material is a
//! genuine payment (booked and kept, the cap and the warning stand); no
//! endpoint served it (or it fails verification) is kept (the safe
//! default).
//!
//! These tests drive `SpvRuntime::startup` against a scripted side
//! (the shape the scanner's reported `withheld` takes after pass 2 and
//! the defence pass) and a fake full-block fetcher:
//! - a false positive withheld at an old height is dropped and the
//!   persisted resume point reaches the scan's tip (fails on main —
//!   main caps below it);
//! - a second launch on the same dir scans only the new blocks (the
//!   first scan's tip + 1 start; fails on main — main restarts at the
//!   capped height);
//! - a genuine withheld payment is booked from the full block and KEEPS
//!   the cap (F20 intact — the cap assertion holds on main too; the
//!   booking is new behaviour);
//! - a withheld tx whose block no endpoint serves keeps the cap (the
//!   safe default — the cap assertion holds on main too).
//!
//! P6-F015 (Fable 015): the cap above is computed PER BATCH, so one
//! unservable false positive (~1 per 860 blocks on mainnet) pins the
//! persisted resume point until the pass ends — an interrupted restore
//! (a killed process) starts over from the pin (11-18: 232,000 →
//! 180,003). The scan now resolves the list MID-PASS, once the frontier
//! outruns the lowest unresolved withheld height by a few thousand
//! blocks, and the cap keeps applying to what is still unresolved. The
//! scripted kill tests (a 100,000-block chain, killed at 90,000):
//! - a served false positive withheld at an old height is resolved and
//!   dropped mid-pass — after the kill the persisted resume point is at
//!   the kill, not the pin (`scanned_height >= start + 89,500`; fails on
//!   main — main pins at the withheld height − 1 until the pass ends);
//! - an UNSERVED withheld block keeps the cap through the kill (the
//!   safe default stands mid-pass, as at the pass end);
//! - a genuine withheld payment is booked AND keeps the cap through the
//!   kill (F20 stands; the mid-pass booking is new — on main the
//!   booking is pass-end only and a kill loses it).
//!
//! The fork cap (P3-B4-10) still wins: its tests live in
//! `spv_startup` and stay green.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{CoreError, CoreWarning, Event};
use rl_core::spv::{
    ClPhase, HeaderPhase, HiddenBatchFetch, HiddenBlockFetcher, HiddenFetchError, MempoolPhase,
    ScanBatch, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide, WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::{Block, BlockHeader};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root_mutated;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, TxStatus};
use tokio::sync::broadcast;

// ── fixtures (the same shapes as `hidden_catchup`, self-contained) ────────

/// A 2021-style mocktime, far below this host's wall clock.
const T0: u32 = 1_614_369_600;

pub(super) fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rl-scan-resume-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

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

/// A plain payment to the P2PKH `payee` — `tag` keeps the prev-out txids
/// distinct between the tests' txs.
pub(super) fn pay_tx(payee: &Hash160, tag: u8) -> RawTx {
    RawTx {
        version: 2,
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
            script: p2pkh(payee),
            value: 100_000_000,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A third-party payment (pays a hash160 the wallet does NOT watch) —
/// the bloom false positive the filter is designed for.
pub(super) fn third_party_tx() -> RawTx {
    pay_tx(&Hash160::from_stored([0x99; 20]), 0xEE)
}

/// Headers at `1..=len` where the block at height `h` carries the
/// coinbase plus `extra[h]`'s tx (when present) — the stored merkle root
/// is the TRUE root, so `verify_full_block` passes for honest blocks.
/// Returns the dir, the per-height header hashes (index `h − 1`) and the
/// full blocks in the same order.
pub(super) fn make_chain(
    tag: &str,
    len: u64,
    extra: &HashMap<u64, RawTx>,
) -> (PathBuf, Vec<Hash256>, Vec<Block>) {
    let dir = temp_dir(tag);
    let mut store = Store::open_cold(&dir, 1).unwrap();
    let mut prev = Hash256::ZERO;
    let mut hashes = Vec::new();
    let mut blocks = Vec::new();
    for h in 1..=len {
        let txs = std::iter::once(coinbase(1_000))
            .chain(extra.get(&h).cloned())
            .collect::<Vec<_>>();
        let txids: Vec<Hash256> = txs.iter().map(|tx| tx.txid()).collect();
        let (root, _mutated) = merkle_root_mutated(&txids);
        let hdr = BlockHeader {
            version: 0,
            prev_block: prev,
            merkle_root: root,
            time: T0 + (h * 60) as u32,
            bits: 0,
            nonce: 0,
        };
        store.append(&hdr).unwrap();
        let block = Block {
            header: hdr,
            transactions: txs,
        };
        prev = hdr.hash();
        hashes.push(prev);
        blocks.push(block);
    }
    store.dat.flush().unwrap();
    drop(store);
    (dir, hashes, blocks)
}

/// A one-address wallet with a counted `mark_paid` — the scan phase and
/// the resolve pass both hand it the payees they book.
#[derive(Clone)]
pub(super) struct SpyWallet {
    pub(super) payee: Hash160,
    pub(super) paid: Arc<Mutex<Vec<Hash160>>>,
}

impl WalletWatch for SpyWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: vec![self.payee],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        self.paid.lock().unwrap().push(*hash);
        Ok(())
    }
}

/// A scripted side: headers to `tip` (the stored tip hash), scan batches
/// of `batch` blocks (`0` = one batch covering `start..=tip`, the
/// pre-batching shape) delivering the reported `withheld` list — the
/// shape the scanner's post-pass-2/defence list takes, filtered to each
/// batch's range (a withheld tx is reported in the batch that scans its
/// height, not in every later batch). Every `scan_batch` start is
/// recorded (the "count the heights requested" assertion). With
/// `dies_at` set, the next `scan_batch` asked for a start above that
/// height fails — a process death mid-scan (the completed batches'
/// persisted resume points stand).
#[derive(Clone)]
struct Side {
    tip: u64,
    tip_hash: Hash256,
    withheld: Vec<(Hash256, u64)>,
    starts: Arc<Mutex<Vec<u64>>>,
    batch: u64,
    dies_at: Option<u64>,
}

impl SpvSide for Side {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.tip,
            hash: self.tip_hash,
            pow_verified_through: self.tip,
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
            chainlocked_height: Some(2),
            live: true,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.tip,
            events: Vec::new(),
            withheld: self.withheld.clone(),
        })
    }
    fn scan_batch(&self, _watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        self.starts.lock().unwrap().push(start);
        if let Some(d) = self.dies_at
            && start > d
        {
            // The kill: the process dies as the next batch is asked for —
            // the batches before it kept their persisted resume points.
            return Err(SpvError::Phase {
                phase: "scan",
                message: "the process was killed mid-scan".into(),
            });
        }
        let end = if self.batch == 0 {
            self.tip
        } else {
            (start + self.batch - 1).min(self.tip)
        };
        Ok(ScanBatch {
            scanned: end,
            events: Vec::new(),
            withheld: self
                .withheld
                .iter()
                .filter(|(_, h)| *h >= start && *h <= end)
                .cloned()
                .collect(),
            done: end >= self.tip,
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

/// The decision-5 fake fetcher: serves prebuilt blocks by their stored
/// header hash and counts calls (a missing entry is a silent peer — the
/// "block unavailable from every peer" case).
pub(super) struct FakeFetcher {
    blocks: HashMap<Hash256, Block>,
    calls: Mutex<HashMap<Hash256, u32>>,
    /// P6-X120: the hashes of each `fetch_many`.
    batches: Mutex<Vec<Vec<Hash256>>>,
}

impl FakeFetcher {
    pub(super) fn new(blocks: &[(&Block, &Hash256)]) -> Self {
        Self {
            blocks: blocks.iter().map(|(b, h)| (**h, (**b).clone())).collect(),
            calls: Mutex::new(HashMap::new()),
            batches: Mutex::new(Vec::new()),
        }
    }
    pub(super) fn calls(&self, hash: Hash256) -> u32 {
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
                Some(b) => Ok(b),
                None => Err(HiddenFetchError {
                    endpoint: format!("fake:{hash}"),
                    reason: "the fake has no such block (silent peer)".into(),
                }),
            }
        })
    }

    fn fetch_many<'a>(
        &'a self,
        hashes: &'a [Hash256],
        deadline: Option<Instant>,
    ) -> HiddenBatchFetch<'a> {
        self.batches.lock().unwrap().push(hashes.to_vec());
        Box::pin(async move {
            let mut out = Vec::with_capacity(hashes.len());
            for h in hashes {
                if matches!(deadline, Some(d) if Instant::now() >= d) {
                    out.push(Err(HiddenFetchError {
                        endpoint: "<deadline>".to_string(),
                        reason: "the sync deadline passed".into(),
                    }));
                    continue;
                }
                *self.calls.lock().unwrap().entry(*h).or_insert(0) += 1;
                out.push(match self.blocks.get(h).cloned() {
                    Some(b) => Ok(b),
                    None => Err(HiddenFetchError {
                        endpoint: format!("fake:{h}"),
                        reason: "the fake has no such block (silent peer)".into(),
                    }),
                });
            }
            out
        })
    }
}

// ── one scripted launch ───────────────────────────────────────────────────

/// A prebuilt header chain: the store dir plus the per-height header
/// hashes (index `h − 1`), shared by every launch of one test.
#[derive(Clone)]
struct ChainStore {
    dir: PathBuf,
    hashes: Vec<Hash256>,
}

/// The observable state of one scripted launch.
struct Launch {
    /// The data dir — pass back to `launch` as `data_dir` to relaunch on
    /// it (the "second sync on that dir" shape).
    dir: PathBuf,
    /// The wallet db path (for the `scanned_height` assertions).
    db_path: PathBuf,
    /// The ledger, reopened (for the booking assertions).
    ledger: Ledger,
    /// Every `scan_batch` start height requested.
    starts: Arc<Mutex<Vec<u64>>>,
    /// The payees counted through `mark_paid`.
    paid: Arc<Mutex<Vec<Hash160>>>,
    /// The fetcher (for the full-block call counts).
    fetcher: Arc<FakeFetcher>,
    /// Everything the launch emitted.
    events: tokio::sync::broadcast::Receiver<Event>,
    /// The startup's outcome — `Ok` on a clean launch; a killed launch
    /// (`dies_at`) fails on its dying ask, and the tests assert the
    /// persisted state, not the error.
    outcome: Result<(), CoreError>,
}

/// One `SpvRuntime::startup`: the header store holds
/// `chain.hashes.len()` headers (the side reports `side_tip` of them),
/// the wallet watches `payee`, and the fetcher serves `served`.
/// `data_dir == None` opens a fresh data dir (created here, with the
/// address row); `Some(dir)` is a RELAUNCH on an existing dir — the same
/// wallet db and ledger are reused.
// Nine parameters: the scripted launch's full surface (side script +
// relaunch + batching + kill) — a struct would only rename the same
// fields at every call site.
#[allow(clippy::too_many_arguments)]
fn launch(
    tag: &str,
    chain: &ChainStore,
    side_tip: u64,
    withheld: Vec<(Hash256, u64)>,
    served: &[(&Block, &Hash256)],
    payee: &Hash160,
    data_dir: Option<&Path>,
    batch: u64,
    dies_at: Option<u64>,
) -> Launch {
    let dir = data_dir.map(PathBuf::from).unwrap_or_else(|| temp_dir(tag));
    let db_path = dir.join("wallet.sqlite");
    let ledger_path = dir.join("ledger.sqlite");
    let ledger = match data_dir {
        None => {
            let db = WalletDb::create(&db_path).unwrap();
            drop(db);
            let l = Ledger::create(&ledger_path, Params::REGTEST).unwrap();
            let pay_tx_addr = Address::p2pkh(*payee).display(&Params::REGTEST);
            l.db()
                .conn()
                .execute(
                    "INSERT INTO addresses (account, chain, derivation_index, address) \
                     VALUES (0, 0, 0, ?1)",
                    rusqlite::params![pay_tx_addr],
                )
                .unwrap();
            l
        }
        Some(_) => Ledger::open(&ledger_path, Params::REGTEST).unwrap(),
    };
    let starts = Arc::new(Mutex::new(Vec::new()));
    let paid = Arc::new(Mutex::new(Vec::new()));
    let fetcher = Arc::new(FakeFetcher::new(served));
    let fetcher_dyn: Arc<dyn HiddenBlockFetcher> = fetcher.clone();
    let (ev_tx, events) = tokio::sync::broadcast::channel::<Event>(1024);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side {
            tip: side_tip,
            tip_hash: chain.hashes[(side_tip - 1) as usize],
            withheld,
            starts: Arc::clone(&starts),
            batch,
            dies_at,
        }),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(chain.dir.clone())
    .with_hidden_fetcher(Some(fetcher_dyn));
    let outcome = rt.startup(&SpyWallet {
        payee: *payee,
        paid: Arc::clone(&paid),
    });
    if dies_at.is_none() {
        // A clean launch must complete; a killed launch fails on its
        // dying ask (the tests assert the persisted state).
        match &outcome {
            Ok(()) => {}
            Err(e) => panic!("a clean launch must complete: {e:?}"),
        }
    }
    let ledger = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    Launch {
        dir,
        db_path,
        ledger,
        starts,
        paid,
        fetcher,
        events,
        outcome,
    }
}

pub(super) fn scanned_height(db_path: &Path) -> u64 {
    let db = WalletDb::open(db_path).unwrap();
    db.settings_get("scanned_height")
        .unwrap()
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

pub(super) const PAYEE: Hash160 = Hash160::from_stored([0x22; 20]);

// ── the tests ─────────────────────────────────────────────────────────────

/// A bloom false positive withheld at an old height is DROPPED when the
/// full block serves it, so the persisted resume point reaches the scan's
/// tip — the next launch does not rescan the month of history that held
/// it. On main the resume point caps at the withheld height − 1 (the
/// whole range is re-scanned at every start).
#[test]
fn false_positive_withheld_drops_and_the_resume_reaches_tip() {
    let fp = third_party_tx();
    let (dir, hashes, blocks) = make_chain("fp", 40, &HashMap::from([(12u64, fp.clone())]));
    let chain = ChainStore { dir, hashes };
    let served = vec![(&blocks[11], &chain.hashes[11])];
    let launch = launch(
        "fp-run",
        &chain,
        40,
        vec![(fp.txid(), 12)],
        &served,
        &PAYEE,
        None,
        2_000,
        None,
    );

    // The resume point is the scan's TIP — not the withheld height − 1.
    assert_eq!(
        scanned_height(launch.db_path.as_path()),
        40,
        "a served false positive must not cap the resume point"
    );
    assert_eq!(*launch.starts.lock().unwrap(), vec![1]);

    // The block was fetched exactly once, for the withheld height.
    assert_eq!(launch.fetcher.calls(chain.hashes[11]), 1);

    // The false positive is unrelated to the wallet: booked nothing.
    assert_eq!(launch.ledger.status_of(&fp.txid()).unwrap(), None);
}

/// A second launch on the same dir scans ONLY the new blocks: the first
/// launch's scan ended cleanly to its tip (its false positive resolved),
/// so the second `scan_start` is tip + 1 and the batch requests six
/// heights — not the ~40 a main-shaped cap would re-ask.
#[test]
fn second_launch_scans_only_the_new_blocks() {
    let fp = third_party_tx();
    let (dir, hashes, blocks) = make_chain("second", 46, &HashMap::from([(12u64, fp.clone())]));
    let chain = ChainStore { dir, hashes };
    let served1 = vec![(&blocks[11], &chain.hashes[11])];
    let first = launch(
        "second-1",
        &chain,
        40,
        vec![(fp.txid(), 12)],
        &served1,
        &PAYEE,
        None,
        2_000,
        None,
    );
    assert_eq!(scanned_height(first.db_path.as_path()), 40);

    // Launch two on the SAME dir: six new blocks, no withheld left.
    let second = launch(
        "second-2",
        &chain,
        46,
        Vec::new(),
        &[],
        &PAYEE,
        Some(first.dir.as_path()),
        2_000,
        None,
    );
    let starts = second.starts.lock().unwrap().clone();
    assert_eq!(
        starts,
        vec![41],
        "the second launch starts at the first tip + 1"
    );
    assert_eq!(
        46 - starts[0] + 1,
        6,
        "only the six new blocks are requested"
    );
    assert_eq!(scanned_height(second.db_path.as_path()), 46);
}

/// A genuine withheld payment — the block serves a tx that pays the
/// watched address — is BOOKED from the full block (F20: the bytes
/// arrived, so nothing is lost). P6-X69 (the cap rule): booked from its
/// merkle-verified block, it caps nothing: the resume point reaches the
/// tip. Before, it kept the cap for good ("the next sync re-asks it"),
/// and every start and every round scanned again from its height. The
/// coin it booked is a watch gain, so the startup's re-check runs once
/// over the range (the second ask from 1).
#[test]
fn genuine_withheld_payment_is_booked_and_caps_nothing() {
    let pay = pay_tx(&PAYEE, 0x71);
    let (dir, hashes, blocks) = make_chain("genuine", 40, &HashMap::from([(20u64, pay.clone())]));
    let chain = ChainStore { dir, hashes };
    let served = vec![(&blocks[19], &chain.hashes[19])];
    let launch = launch(
        "genuine-run",
        &chain,
        40,
        vec![(pay.txid(), 20)],
        &served,
        &PAYEE,
        None,
        2_000,
        None,
    );

    // Once at the pass end, and once more in the re-check (this side
    // withholds it there again; found booked, it is dropped).
    assert_eq!(launch.fetcher.calls(chain.hashes[19]), 2);
    // Booked as mined at the stored height…
    let status = launch.ledger.status_of(&pay.txid()).unwrap();
    assert!(
        matches!(status, Some(TxStatus::Confirmed | TxStatus::Final)),
        "the genuine withheld payment must be booked from the full block: {status:?}"
    );
    // …and its payee was handed to the wallet (the gap window grows):
    // once by the pass-end resolve, once more by the re-check's (marking
    // a paid address again changes nothing).
    assert_eq!(*launch.paid.lock().unwrap(), vec![PAYEE, PAYEE]);

    // No cap: the payment is booked, the resume point is the tip.
    assert_eq!(
        scanned_height(launch.db_path.as_path()),
        40,
        "a booked withheld payment caps nothing"
    );
    assert_eq!(
        *launch.starts.lock().unwrap(),
        vec![1, 1],
        "the one main pass, then the re-check the booked payment owes"
    );
    assert_eq!(growth_floor(launch.db_path.as_path()), None);

    // The next launch asks only for blocks above the tip.
    let second = launch_again(&chain, &launch, &served);
    assert_eq!(*second.starts.lock().unwrap(), vec![41]);
    assert_eq!(scanned_height(second.db_path.as_path()), 40);
}

/// A relaunch on `first`'s data dir with the same chain, tip and (still
/// withholding) side.
fn launch_again(chain: &ChainStore, first: &Launch, served: &[(&Block, &Hash256)]) -> Launch {
    launch(
        "again",
        chain,
        chain.hashes.len() as u64,
        Vec::new(),
        served,
        &PAYEE,
        Some(first.dir.as_path()),
        2_000,
        None,
    )
}

/// A withheld tx whose block NO endpoint serves (pruned peers at old
/// heights) keeps the cap — the safe default: we cannot tell a payment
/// from a false positive without the bytes, so the range stays
/// re-asked. The cap assertion holds on main too (the P3-H7 margin
/// stands); the fetch attempt is the new behaviour.
#[test]
fn unserved_withheld_block_keeps_the_cap() {
    let ghost = third_party_tx();
    let (dir, hashes, _blocks) =
        make_chain("unserved", 40, &HashMap::from([(15u64, ghost.clone())]));
    let chain = ChainStore { dir, hashes };
    let launch = launch(
        "unserved-run",
        &chain,
        40,
        vec![(ghost.txid(), 15)],
        &[],
        &PAYEE,
        None,
        2_000,
        None,
    );

    // The fetch was attempted (one silent endpoint)…
    assert_eq!(launch.fetcher.calls(chain.hashes[14]), 1);
    // …served nothing: the cap stands and nothing was booked.
    assert_eq!(
        scanned_height(launch.db_path.as_path()),
        14,
        "an unserved block keeps the cap (the safe default)"
    );
    assert_eq!(launch.ledger.status_of(&ghost.txid()).unwrap(), None);
}

// ---------------------------------------------------------------------------
// P6-F015: the cap is per-batch — one unservable false positive pinned the
// resume point until the pass ended, so a killed restore started over from
// the pin. The list now resolves mid-pass (frontier ≥ a few thousand blocks
// past the lowest unresolved withheld height), and the cap keeps applying
// to what is still unresolved. The finding's scripted kill test: a
// 100,000-block chain, killed at 90,000 — after the kill,
// `scanned_height >= start + 89,500` (fails on main).
// ---------------------------------------------------------------------------

const KILL_TIP: u64 = 100_000;
/// The process dies as the batch starting at 90,001 is asked for.
const KILL_AT: u64 = 90_000;

/// A served false positive withheld at an OLD height is resolved and
/// DROPPED mid-pass, so the persisted resume point tracks the frontier —
/// a kill at 90,000 leaves `scanned_height` at the kill, not pinned at
/// the false positive's height − 1 (on main the pin stands until the
/// pass ends; the kill leaves it, and the next launch re-scans from the
/// pin — 11-18: 232,000 → 180,003).
#[test]
fn a_kill_mid_scan_keeps_the_progress_beyond_the_false_positive() {
    let fp = third_party_tx();
    let (dir, hashes, blocks) = make_chain(
        "kill-fp",
        KILL_TIP,
        &HashMap::from([(1_000u64, fp.clone())]),
    );
    let chain = ChainStore { dir, hashes };
    let served = vec![(&blocks[999], &chain.hashes[999])];
    let launch = launch(
        "kill-fp-run",
        &chain,
        KILL_TIP,
        vec![(fp.txid(), 1_000)],
        &served,
        &PAYEE,
        None,
        2_000,
        Some(KILL_AT),
    );

    // The kill: startup died asking for the batch past 90,000…
    assert!(launch.outcome.is_err(), "the side kills the launch");
    let starts = launch.starts.lock().unwrap().clone();
    assert_eq!(starts[0], 1, "a fresh wallet scans from height 1");
    assert_eq!(
        *starts.last().unwrap(),
        KILL_AT + 1,
        "the last ask is the one the kill answers"
    );
    // …and the persisted resume point is at the kill — the finding's
    // assertion, `scanned_height >= start + 89,500`. On main it is
    // pinned at the false positive's height − 1 (999) until the pass
    // ends, and the kill never lets it end.
    let scanned = scanned_height(launch.db_path.as_path());
    assert!(
        scanned >= starts[0] + 89_500,
        "the kill at {KILL_AT} must leave the resume point at least at \
         {} (start + 89,500), not the pin (999): it is {scanned}",
        starts[0] + 89_500
    );
    // The block was resolved exactly ONCE (mid-pass) — the drop ends
    // the pin, so nothing re-fetches it.
    assert_eq!(launch.fetcher.calls(chain.hashes[999]), 1);
    // Unrelated to the wallet: booked nothing.
    assert_eq!(launch.ledger.status_of(&fp.txid()).unwrap(), None);
}

/// An UNSERVED withheld block (no endpoint has its full bytes) keeps the
/// cap through the kill — the safe default stands mid-pass exactly as at
/// the pass end: without the bytes we cannot tell a payment from a false
/// positive, so the range stays re-asked. (The cap assertion holds on
/// main too — mid-pass resolution must not drop what it could not serve.)
#[test]
fn an_unserved_withheld_block_keeps_the_cap_when_the_scan_is_killed() {
    let ghost = third_party_tx();
    let (dir, hashes, _blocks) = make_chain(
        "kill-unserved",
        KILL_TIP,
        &HashMap::from([(1_000u64, ghost.clone())]),
    );
    let chain = ChainStore { dir, hashes };
    let launch = launch(
        "kill-unserved-run",
        &chain,
        KILL_TIP,
        vec![(ghost.txid(), 1_000)],
        &[],
        &PAYEE,
        None,
        2_000,
        Some(KILL_AT),
    );

    assert!(launch.outcome.is_err(), "the side kills the launch");
    // The mid-pass resolve WAS attempted (the fetch hit the silent
    // endpoint)…
    assert!(
        launch.fetcher.calls(chain.hashes[999]) >= 1,
        "mid-pass resolution must try the withheld height"
    );
    // …and served nothing: the cap stands through the kill.
    assert_eq!(
        scanned_height(launch.db_path.as_path()),
        999,
        "an unserved withheld block keeps the cap below its height"
    );
    assert_eq!(launch.ledger.status_of(&ghost.txid()).unwrap(), None);
}

/// A GENUINE withheld payment (the block serves a tx that pays the
/// watched address) is BOOKED from the full block mid-pass. P6-X69 (the
/// cap rule): once booked it caps nothing, so a kill later in the pass
/// keeps the progress, as for a false positive; and the booking stored
/// the pass's growth floor, so the next start's re-check covers what the
/// pass scanned before the coin was known.
#[test]
fn a_genuine_withheld_payment_is_booked_and_keeps_the_progress_when_the_scan_is_killed() {
    let pay = pay_tx(&PAYEE, 0x72);
    let (dir, hashes, blocks) = make_chain(
        "kill-genuine",
        KILL_TIP,
        &HashMap::from([(1_000u64, pay.clone())]),
    );
    let chain = ChainStore { dir, hashes };
    let served = vec![(&blocks[999], &chain.hashes[999])];
    let launch = launch(
        "kill-genuine-run",
        &chain,
        KILL_TIP,
        vec![(pay.txid(), 1_000)],
        &served,
        &PAYEE,
        None,
        2_000,
        Some(KILL_AT),
    );

    assert!(launch.outcome.is_err(), "the side kills the launch");
    // Booked from the full block mid-pass (before the kill)…
    let status = launch.ledger.status_of(&pay.txid()).unwrap();
    assert!(
        matches!(status, Some(TxStatus::Confirmed | TxStatus::Final)),
        "the genuine withheld payment must be booked mid-pass: {status:?}"
    );
    assert_eq!(*launch.paid.lock().unwrap(), vec![PAYEE]);
    // …and it caps nothing: the resume point is at the kill.
    assert_eq!(
        scanned_height(launch.db_path.as_path()),
        KILL_AT,
        "a booked withheld payment keeps the progress through the kill"
    );
    assert_eq!(
        growth_floor(launch.db_path.as_path()),
        Some(0),
        "the booking stored the pass's floor: the re-check is owed"
    );
}

// ---------------------------------------------------------------------------
// P6-F011: scan growth between batches, not between passes (fable 011;
// The owner's 11-18 decision — step 1 always, plus option B; reaching
// SCAN_GROWTH_MAX_PASSES ends with a warning and the progress kept, not
// an error with the resume point back at the start)
// ---------------------------------------------------------------------------

/// The side's batch size in blocks (the live scanner's 500).
const GROW_BATCH: u64 = 500;

/// A fake wallet with real gap-policy arithmetic over a WIDE index
/// space: a `mark_paid` for index `i` extends the window so it keeps the
/// full gap of unused addresses past `i` (`0..i + gap + 1` — 450 used
/// addresses with gap 50 end at `0..500`, covering index 499). The index
/// is encoded in the FIRST TWO bytes of the h160 (the live_scan
/// `GapWallet`'s single-byte encoding collides past index 255).
#[derive(Clone)]
struct GrowWallet {
    inner: Arc<Mutex<GrowWalletState>>,
}

struct GrowWalletState {
    gap: u32,
    used_external: Vec<u32>,
}

impl GrowWallet {
    fn new(gap: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(GrowWalletState {
                gap,
                used_external: Vec::new(),
            })),
        }
    }

    /// The h160 of external index `i` (distinct up to 65535). `from_stored`
    /// (not `of`): the index lives in the hash's stored bytes, which is what
    /// `index_of` and the scanner's `p2pkh_hash160` read back.
    fn address_at(i: u32) -> Hash160 {
        let mut b = [0u8; 20];
        b[0] = (i & 0xFF) as u8;
        b[1] = ((i >> 8) & 0xFF) as u8;
        Hash160::from_stored(b)
    }

    /// The index an h160 encodes (our encoding only — a foreign h160
    /// resolves to nothing).
    fn index_of(h: &Hash160) -> Option<u32> {
        let b = h.as_bytes();
        if b[2..].iter().all(|&x| x == 0) {
            Some(b[0] as u32 | ((b[1] as u32) << 8))
        } else {
            None
        }
    }
}

impl WalletWatch for GrowWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let s = self.inner.lock().unwrap();
        let end = s.frontier();
        let hash160s = (0..end).map(Self::address_at).collect();
        Ok(WatchSet {
            hash160s,
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }

    fn mark_used(&self, _internal: bool, index: u32) -> Result<(), SpvError> {
        let mut s = self.inner.lock().unwrap();
        if !s.used_external.contains(&index) {
            s.used_external.push(index);
            s.used_external.sort_unstable();
        }
        Ok(())
    }

    fn mark_paid(&self, hash: &Hash160) -> Result<(), SpvError> {
        if let Some(idx) = Self::index_of(hash) {
            self.mark_used(false, idx)?;
        }
        Ok(())
    }
}

impl GrowWalletState {
    fn frontier(&self) -> u32 {
        match self.used_external.last().copied() {
            // Used addresses + the full gap of unused ones past the last
            // used index (the wallet's real policy).
            Some(m) => m.saturating_add(self.gap).saturating_add(1),
            None => self.gap,
        }
    }
}

/// A streaming scan side: each `scan_batch` covers `[start, min(start +
/// GROW_BATCH - 1, tip)]` and delivers every queued payment whose height
/// sits in that range AND whose payee is in the watch handed to THAT call
/// — the shape the live scanner's 500-block batches take (P3-A4-5). A
/// payment delivered once is not redelivered (the scanner's delivered-set
/// semantics). Every call records `(watch_len, start)`; every
/// `extend_watch` counts (step 1's hand-off to the running session).
#[derive(Clone)]
struct BatchSide {
    tip: u64,
    queued: Arc<Mutex<Vec<(u64, Hash160, RawTx)>>>,
    calls: Arc<Mutex<Vec<(usize, u64)>>>,
    extends: Arc<AtomicUsize>,
}

impl BatchSide {
    fn new(tip: u64) -> Self {
        Self {
            tip,
            queued: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            extends: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Queue a payment mined at `height` paying `payee`; returns the txid.
    fn queue(&self, height: u64, payee: &Hash160, tag: u16) -> Txid {
        let tx = grow_pay_tx(payee, tag);
        self.queued
            .lock()
            .unwrap()
            .push((height, *payee, tx.clone()));
        tx.txid()
    }
}

impl SpvSide for BatchSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.tip,
            hash: Hash256::of(&[0xEE; 32]),
            pow_verified_through: self.tip,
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
            chainlocked_height: Some(2),
            live: true,
        })
    }
    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let sc = self.scan_batch(watch, start)?;
        Ok(ScanPhase {
            scanned: sc.scanned,
            events: sc.events,
            withheld: sc.withheld,
        })
    }
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        self.calls
            .lock()
            .unwrap()
            .push((watch.hash160s.len(), start));
        if start > self.tip {
            return Ok(ScanBatch {
                scanned: self.tip,
                events: Vec::new(),
                withheld: Vec::new(),
                done: true,
            });
        }
        let end = (start + GROW_BATCH - 1).min(self.tip);
        let mut events = Vec::new();
        let mut kept = Vec::new();
        for (h, payee, tx) in self.queued.lock().unwrap().drain(..) {
            if h >= start && h <= end && watch.hash160s.contains(&payee) {
                events.push({
                    let __x162 = tx;
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height: h,
                        block_hash: Hash256::of(&[0x5A; 32]),
                    }
                });
            } else {
                kept.push((h, payee, tx));
            }
        }
        // Not delivered this batch (out of range, or outside the current
        // watch filter) — the real scanner keeps those in its pending set
        // and re-tests them when the window grows: put them back.
        self.queued.lock().unwrap().extend(kept);
        Ok(ScanBatch {
            scanned: end,
            events,
            withheld: Vec::new(),
            done: end >= self.tip,
        })
    }
    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }
    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }
    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        self.extends.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A payment paying 1 RTM to the P2PKH `payee`; the 16-bit `tag` keeps
/// the txid distinct well past 255 payments.
fn grow_pay_tx(payee: &Hash160, tag: u16) -> RawTx {
    let mut id = [0u8; 32];
    id[0] = tag as u8;
    id[1] = (tag >> 8) as u8;
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored(id),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            value: 100_000_000,
            script: grow_p2pkh_script(payee),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn grow_p2pkh_script(h: &Hash160) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// Register a derived address in the ledger's `addresses` table so a
/// payment to it is booked (the relevance check in `LedgerEvent::Mined`).
fn note_address(ledger: &Ledger, h: &Hash160, index: u32) {
    let addr = Address::p2pkh(*h).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) \
             VALUES (0, 0, ?1, ?2)",
            rusqlite::params![index as i64, addr],
        )
        .unwrap();
}
/// The finding's scripted test: 450 sequentially used addresses (one
/// payment each, heights 10..4490 on a 4500-block chain). Step 1 grows
/// the window between batches, so ONE main pass finds every payment —
/// the window keeps up inside the pass; the option-B rescan then runs
/// once with the grown window and finds nothing new. On main the same
/// wallet takes 8 passes (each widens the window by only 50) and ends in
/// an error with the resume point back at the start.
#[test]
fn deep_sequential_growth_finishes_in_one_full_pass_plus_one_rescan() {
    const TIP: u64 = 4500;
    const N: u32 = 450;
    let side = Arc::new(BatchSide::new(TIP));
    let wallet = GrowWallet::new(50);
    let (_dir, db_path) = {
        let d = temp_dir("grow450");
        let p = d.join("wallet.sqlite");
        (d, p)
    };
    Ledger::create(&db_path, Params::REGTEST).unwrap();
    let db = WalletDb::open(&db_path).unwrap();
    db.settings_set("scan_from", "1").unwrap();
    drop(db);
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    let mut ids = Vec::new();
    for k in 0..N {
        note_address(&ledger, &GrowWallet::address_at(k), k);
        ids.push(side.queue(10 * (k as u64 + 1), &GrowWallet::address_at(k), k as u16));
    }
    let (tx, mut rx) = broadcast::channel::<Event>(256);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    let res = rt.startup(&wallet);
    assert!(
        res.is_ok(),
        "one full pass plus one rescan must not hit the pass cap \
         (main took eight passes and errored): {res:?}"
    );
    let mut warnings = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = ev {
            warnings.push(m);
        }
    }
    assert!(
        warnings.iter().all(|w| !w.contains("still growing")),
        "no cap warning for a wallet the window kept up with: {warnings:?}"
    );

    let calls = side.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            (50, 1),
            (100, 501),
            (150, 1001),
            (200, 1501),
            (250, 2001),
            (300, 2501),
            (350, 3001),
            (400, 3501),
            (450, 4001),
            (500, 1),
            (500, 501),
            (500, 1001),
            (500, 1501),
            (500, 2001),
            (500, 2501),
            (500, 3001),
            (500, 3501),
            (500, 4001)
        ],
        "one main pass widens the window BETWEEN batches (50 → 500, each batch \
         already scanning with the grown window); ONE option-B rescan then re-covers \
         the whole range with the final window and finds nothing new (the payments \
         were delivered once); no further pass: {calls:?}"
    );

    let watch = wallet.watch().unwrap();
    assert_eq!(
        watch.hash160s.len(),
        500,
        "450 used + gap 50: the final window is 0..500"
    );
    assert!(
        watch.hash160s.contains(&GrowWallet::address_at(499)),
        "the final watch covers index 499"
    );
    for k in 0..N {
        assert!(
            watch.hash160s.contains(&GrowWallet::address_at(k)),
            "the final watch still covers used index {k}"
        );
    }

    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    for id in &ids {
        assert_eq!(
            ledger.status_of(id).unwrap(),
            Some(TxStatus::Confirmed),
            "the oracle: every one of the {N} payments is booked and confirmed"
        );
    }
    assert_eq!(
        side.extends.load(Ordering::SeqCst),
        9,
        "step 1 handed the grown set to the running session after every \
         batch that grew it"
    );
    assert_eq!(
        scanned_height(db_path.as_path()),
        TIP,
        "the resume point reached the tip"
    );
}

/// The confirmation-order slack case: an address 30 past the window (80,
/// window 0..50) is paid 10 blocks BEFORE the in-window payment (index 40,
/// which reveals it) confirms. The B rescan re-covers the pre-growth part
/// of the range and finds it. This guard holds on main too (main's
/// full-window passes also re-cover it) — it pins that the rescan's
/// COVERAGE does not shrink with the new in-pass growth.
#[test]
fn slack_case_out_of_window_payment_found_by_the_rescan() {
    const TIP: u64 = 200;
    let side = Arc::new(BatchSide::new(TIP));
    let wallet = GrowWallet::new(50);
    let reveals = GrowWallet::address_at(40); // in window: extends it to 0..91
    let slack = GrowWallet::address_at(80); // 30 past 0..50, paid FIRST
    let (_dir, db_path) = run_grow_startup_db("slack", "1");
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    note_address(&ledger, &reveals, 40);
    note_address(&ledger, &slack, 80);
    let id_slack = side.queue(10, &slack, 1); // h10 — mined first
    let id_reveals = side.queue(20, &reveals, 2); // h20 — reveals index 80

    let (tx, _rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    rt.startup(&wallet).expect("the slack wallet restores");

    let calls = side.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![(50, 1), (91, 1), (131, 1)],
        "pass 1 marks index 40 (window 0..50 → 0..91); the rescan marks \
         index 80 (0..91 → 0..131); the third pass grows nothing: {calls:?}"
    );
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    assert_eq!(
        ledger.status_of(&id_reveals).unwrap(),
        Some(TxStatus::Confirmed),
        "the in-window payment is booked"
    );
    assert_eq!(
        ledger.status_of(&id_slack).unwrap(),
        Some(TxStatus::Confirmed),
        "the out-of-window payment, mined 10 blocks earlier, is found by the rescan"
    );
    let watch = wallet.watch().unwrap();
    assert!(
        watch.hash160s.contains(&slack),
        "the final window covers the revealed address"
    );
}

/// A wallet that grows on EVERY pass (a non-conforming key pool paying
/// one address deep past the window per pass). P6-X69: the main pass runs
/// ONCE; the growth is the re-check's work, pass by pass with the wider
/// window, with the resume point at the tip throughout. Before, each of
/// these was a full first scan with the marker rolled back, and the
/// eighth ended with a "still growing" warning and payments not found.
#[test]
fn growth_on_every_pass_is_one_main_pass_and_the_recheck() {
    const TIP: u64 = 60;
    let side = Arc::new(BatchSide::new(TIP));
    let wallet = GrowWallet::new(50);
    let (_dir, db_path) = run_grow_startup_db("cap", "1");
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    let mut ids = Vec::new();
    for k in 1..=8u32 {
        let idx = 50 * k - 1; // 49, 99, … 399 — one pass deep past the window each
        note_address(&ledger, &GrowWallet::address_at(idx), idx);
        ids.push(side.queue(5 + k as u64, &GrowWallet::address_at(idx), k as u16));
    }

    let (tx, mut rx) = broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side.clone(),
        None,
        tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()));
    let res = rt.startup(&wallet);
    assert!(res.is_ok(), "the startup completes: {res:?}");
    let mut warnings = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = ev {
            warnings.push(m);
        }
    }
    assert!(warnings.is_empty(), "nothing to warn about: {warnings:?}");
    let calls = side.calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().map(|(len, _)| *len).collect::<Vec<_>>(),
        vec![50, 100, 150, 200, 250, 300, 350, 400, 450],
        "the main pass, then one re-check pass per window step; the last \
         one grows nothing: {calls:?}"
    );
    assert!(
        calls.iter().all(|(_, start)| *start == 1),
        "every pass covers the range from its floor: {calls:?}"
    );
    assert_eq!(
        scanned_height(db_path.as_path()),
        TIP,
        "the resume point is the tip"
    );
    assert_eq!(growth_floor(db_path.as_path()), None, "nothing is owed");
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    for id in &ids {
        assert_eq!(
            ledger.status_of(id).unwrap(),
            Some(TxStatus::Confirmed),
            "every payment is found"
        );
    }
}

/// The shared fresh wallet db for the growth tests (`scan_from` = `start`).
fn run_grow_startup_db(tag: &str, start: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(tag);
    let db_path = dir.join("wallet.sqlite");
    Ledger::create(&db_path, Params::REGTEST).unwrap();
    let db = WalletDb::open(&db_path).unwrap();
    db.settings_set("scan_from", start).unwrap();
    drop(db);
    (dir, db_path)
}

// ---------------------------------------------------------------------------
// P6-X19 (X19-R finding 2): a withheld payment the startup's resolve books
// may grow the window. Mid-pass, a pause or a scan error before the next
// batch would end the pass before any batch saw the growth; at the pass end
// no rescan pass follows. Either way the resolve stores the pass's growth
// floor (`start - 1`) at once, and the next re-check (the next start, or
// the first pump round) covers the stored range with the grown window.
// Before round 2 neither left a floor: an older payment to an address
// only the growth covers was never found.
// ---------------------------------------------------------------------------

/// A chain-backed batch side for the finding-2 tests: `GROW_BATCH`-block
/// batches over the real header store, the queued payments delivered when
/// their payee is in the batch's watch (`BatchSide`'s shape: a delivered
/// payment is not redelivered), the withheld list reported per batch
/// (`Side`'s shape), and a scan error when a batch past `dies_after` is
/// asked for.
#[derive(Clone)]
struct FloorSide {
    tip: u64,
    hashes: Arc<Vec<Hash256>>,
    queued: Arc<Mutex<Vec<(u64, Hash160, RawTx)>>>,
    withheld: Vec<(Hash256, u64)>,
    dies_after: Option<u64>,
}

impl SpvSide for FloorSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.tip,
            hash: self.hashes[(self.tip - 1) as usize],
            pow_verified_through: self.tip,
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
            chainlocked_height: Some(2),
            live: true,
        })
    }
    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let sc = self.scan_batch(watch, start)?;
        Ok(ScanPhase {
            scanned: sc.scanned,
            events: sc.events,
            withheld: sc.withheld,
        })
    }
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        if let Some(d) = self.dies_after
            && start > d
        {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "the scan failed before the next batch".into(),
            });
        }
        if start > self.tip {
            return Ok(ScanBatch {
                scanned: self.tip,
                events: Vec::new(),
                withheld: Vec::new(),
                done: true,
            });
        }
        let end = (start + GROW_BATCH - 1).min(self.tip);
        let mut events = Vec::new();
        let mut kept = Vec::new();
        for (h, payee, tx) in self.queued.lock().unwrap().drain(..) {
            if h >= start && h <= end && watch.hash160s.contains(&payee) {
                events.push({
                    let __x162 = tx;
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        height: h,
                        block_hash: self.hashes[(h - 1) as usize],
                    }
                });
            } else {
                kept.push((h, payee, tx));
            }
        }
        self.queued.lock().unwrap().extend(kept);
        Ok(ScanBatch {
            scanned: end,
            events,
            withheld: self
                .withheld
                .iter()
                .filter(|(_, h)| *h >= start && *h <= end)
                .cloned()
                .collect(),
            done: end >= self.tip,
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

/// One finding-2 runtime on `db_path` (wallet db and ledger in one file,
/// the growth tests' shape) over the header store at `chain_dir`, the
/// fetcher serving `served`. Returns the runtime (for a pump round) and
/// its event receiver.
fn floor_runtime(
    side: FloorSide,
    chain_dir: &Path,
    db_path: &Path,
    served: &[(&Block, &Hash256)],
) -> (SpvRuntime, broadcast::Receiver<Event>) {
    let ledger = Ledger::open(db_path, Params::REGTEST).unwrap();
    let fetcher: Arc<dyn HiddenBlockFetcher> = Arc::new(FakeFetcher::new(served));
    let (tx, rx) = broadcast::channel::<Event>(1024);
    let rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.to_path_buf()))
    .with_chain_dir(chain_dir.to_path_buf())
    .with_hidden_fetcher(Some(fetcher));
    (rt, rx)
}

/// The stored growth floor (`scan_growth_floor`; empty is unset).
pub(super) fn growth_floor(db_path: &Path) -> Option<u64> {
    WalletDb::open(db_path)
        .unwrap()
        .settings_get("scan_growth_floor")
        .unwrap()
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
}

fn booked(db_path: &Path, txid: &Txid) -> bool {
    let ledger = Ledger::open(db_path, Params::REGTEST).unwrap();
    matches!(
        ledger.status_of(txid).unwrap(),
        Some(TxStatus::Confirmed | TxStatus::Final)
    )
}

/// Finding 2, the pass end: the withheld payment to index 45 (block 60)
/// is booked by the pass-end resolve, after the pass loop — the window
/// grows to cover index 60, whose payment (block 30) the pass already
/// scanned past. P6-X69: the booked payment caps nothing (marker 100),
/// the resolve stores floor 0, and the startup's own re-check covers
/// `1..=100` with the grown window at once: it books the block-30 payment
/// and clears the floor. The first pump round has nothing left to do.
#[test]
fn x19r_pass_end_resolve_growth_floors_and_the_first_round_rechecks() {
    let addr45 = GrowWallet::address_at(45);
    let addr60 = GrowWallet::address_at(60);
    let pay45 = grow_pay_tx(&addr45, 0x4501);
    let pay60 = grow_pay_tx(&addr60, 0x6001);
    let (chain_dir, hashes, blocks) = make_chain(
        "x19r-passend-chain",
        100,
        &HashMap::from([(30u64, pay60.clone()), (60u64, pay45.clone())]),
    );
    let (_dir, db_path) = run_grow_startup_db("x19r-passend", "1");
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    note_address(&ledger, &addr45, 45);
    note_address(&ledger, &addr60, 60);
    drop(ledger);
    let side = FloorSide {
        tip: 100,
        hashes: Arc::new(hashes.clone()),
        queued: Arc::new(Mutex::new(vec![(30, addr60, pay60.clone())])),
        withheld: vec![(pay45.txid(), 60)],
        dies_after: None,
    };
    let wallet = GrowWallet::new(50);
    let served = [(&blocks[59], &hashes[59])];
    let (mut rt, _rx) = floor_runtime(side, &chain_dir, &db_path, &served);
    rt.startup(&wallet).expect("the startup completes");
    eprintln!(
        "X19R pass end: marker {} floor {:?} pay45 {} pay60 {}",
        scanned_height(&db_path),
        growth_floor(&db_path),
        booked(&db_path, &pay45.txid()),
        booked(&db_path, &pay60.txid())
    );
    assert!(
        booked(&db_path, &pay45.txid()),
        "the resolve books the withheld payment"
    );
    assert_eq!(
        scanned_height(&db_path),
        100,
        "a booked withheld payment caps nothing"
    );
    assert!(
        booked(&db_path, &pay60.txid()),
        "the startup's re-check books the payment the growth covers"
    );
    assert_eq!(
        growth_floor(&db_path),
        None,
        "the re-check ran in the startup and cleared the floor"
    );

    rt.pump(&wallet).expect("the first round");
    eprintln!(
        "X19R after round: marker {} floor {:?} pay60 {}",
        scanned_height(&db_path),
        growth_floor(&db_path),
        booked(&db_path, &pay60.txid())
    );
    assert!(booked(&db_path, &pay60.txid()));
    assert_eq!(growth_floor(&db_path), None);
    assert_eq!(scanned_height(&db_path), 100, "the marker stays at the tip");
}

/// Finding 2, mid-pass: the withheld payment to index 45 (block 100) is
/// booked by the MID-PASS resolve after the batch ending at 4,500 — and
/// the scan fails before the next batch, so no batch ever saw the growth.
/// The resolve stored floor 0; P6-X69: the booked payment caps nothing,
/// so the marker is the cut batch's end (4,500). The next start re-checks
/// `1..=4500` with the stored window and books the block-50 payment to
/// index 60, clears the floor, and scans on to the tip.
#[test]
fn x19r_mid_pass_resolve_growth_floors_before_a_scan_error() {
    const TIP: u64 = 4_600;
    let addr45 = GrowWallet::address_at(45);
    let addr60 = GrowWallet::address_at(60);
    let pay45 = grow_pay_tx(&addr45, 0x4502);
    let pay60 = grow_pay_tx(&addr60, 0x6002);
    let (chain_dir, hashes, blocks) = make_chain(
        "x19r-midpass-chain",
        TIP,
        &HashMap::from([(50u64, pay60.clone()), (100u64, pay45.clone())]),
    );
    let (_dir, db_path) = run_grow_startup_db("x19r-midpass", "1");
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    note_address(&ledger, &addr45, 45);
    note_address(&ledger, &addr60, 60);
    drop(ledger);
    let queued = Arc::new(Mutex::new(vec![(50, addr60, pay60.clone())]));
    let side = |dies_after| FloorSide {
        tip: TIP,
        hashes: Arc::new(hashes.clone()),
        queued: Arc::clone(&queued),
        withheld: vec![(pay45.txid(), 100)],
        dies_after,
    };
    // The wallet outlives the runtimes: its used index 45 is the row a
    // real wallet stores with the mark.
    let wallet = GrowWallet::new(50);
    let served = [(&blocks[99], &hashes[99])];
    {
        let (mut rt, _rx) = floor_runtime(side(Some(4_500)), &chain_dir, &db_path, &served);
        let r = rt.startup(&wallet);
        eprintln!(
            "X19R mid-pass cut: {r:?} marker {} floor {:?} pay45 {} pay60 {}",
            scanned_height(&db_path),
            growth_floor(&db_path),
            booked(&db_path, &pay45.txid()),
            booked(&db_path, &pay60.txid())
        );
        assert!(r.is_err(), "the scan fails before the next batch");
    }
    assert!(
        booked(&db_path, &pay45.txid()),
        "the mid-pass resolve booked it"
    );
    assert_eq!(
        scanned_height(&db_path),
        4_500,
        "a booked withheld payment caps nothing"
    );
    assert_eq!(
        growth_floor(&db_path),
        Some(0),
        "the mid-pass growth stored the pass's floor before the cut"
    );
    assert!(!booked(&db_path, &pay60.txid()));

    let (mut rt, _rx) = floor_runtime(side(None), &chain_dir, &db_path, &served);
    rt.startup(&wallet).expect("the next start completes");
    eprintln!(
        "X19R next start: marker {} floor {:?} pay60 {}",
        scanned_height(&db_path),
        growth_floor(&db_path),
        booked(&db_path, &pay60.txid())
    );
    assert!(
        booked(&db_path, &pay60.txid()),
        "the next start's re-check books the payment the growth covers"
    );
    assert_eq!(
        growth_floor(&db_path),
        None,
        "a clean re-check clears the floor"
    );
    assert_eq!(
        scanned_height(&db_path),
        TIP,
        "and the scan went on to the tip"
    );
}

// ── P6-X120: the blocks of a long withheld list are held in slices ────────

/// 300 withheld heights, listed from the top down: payments, false
/// positives, three blocks nobody serves, one that fails its check and one
/// that does not hold its txid. No fetch asks for more than 128 blocks; what
/// is booked, dropped and kept is the same as with one fetch for all.
#[test]
fn x120_a_long_withheld_list_is_resolved_in_slices() {
    let stranger = Hash160::from_stored([0x99; 20]);
    let extra: HashMap<u64, RawTx> = (1..=300u64)
        .map(|h| {
            let payee = if h % 60 == 0 { &PAYEE } else { &stranger };
            let mut tx = pay_tx(payee, h as u8);
            tx.nlocktime = h as u32;
            (h, tx)
        })
        .collect();
    let (dir, hashes, mut blocks) = make_chain("slices", 300, &extra);
    let chain = ChainStore { dir, hashes };
    let mut withheld: Vec<(Hash256, u64)> = extra.iter().map(|(h, tx)| (tx.txid(), *h)).collect();
    withheld.sort_by_key(|(_, h)| std::cmp::Reverse(*h));
    let ghost = Hash256::of(b"not in its block");
    withheld[300 - 131].0 = ghost;
    blocks[249].transactions.push(pay_tx(&PAYEE, 0xFF));
    let served: Vec<(&Block, &Hash256)> = (blocks.iter().zip(&chain.hashes))
        .enumerate()
        .filter(|(i, _)| ![40, 200, 290].contains(&(i + 1)))
        .map(|(_, served)| served)
        .collect();
    let mut launch = launch(
        "slices-run",
        &chain,
        300,
        withheld,
        &served,
        &PAYEE,
        None,
        2_000,
        None,
    );

    for (h, tx) in &extra {
        let status = launch.ledger.status_of(&tx.txid()).unwrap();
        let booked = matches!(status, Some(TxStatus::Confirmed | TxStatus::Final));
        assert_eq!(booked, h % 60 == 0, "height {h}: {status:?}");
    }
    let mut kept = Vec::new();
    while let Ok(event) = launch.events.try_recv() {
        if let Event::Warning(CoreWarning::Message(m)) = event
            && m.contains("was withheld by peers")
        {
            kept.push(m);
        }
    }
    let still = [40u64, 131, 200, 250, 290].map(|h| {
        let txid = if h == 131 { ghost } else { extra[&h].txid() };
        format!("payment {txid} at height {h} was withheld by peers; it will be re-asked next sync")
    });
    assert_eq!(kept, still);
    assert_eq!(scanned_height(launch.db_path.as_path()), 39);

    let batches = launch.fetcher.batches.lock().unwrap().clone();
    let asked: Vec<Hash256> = batches.concat();
    assert_eq!(asked[..300], chain.hashes[..], "once each, ascending");
    let most = batches.iter().map(Vec::len).max();
    assert_eq!(most, Some(128), "the most in one fetch");
}
