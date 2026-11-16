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
//! The fork cap (P3-B4-10) still wins: its tests live in
//! `spv_startup` and stay green.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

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

// ── fixtures (the same shapes as `hidden_catchup`, self-contained) ────────

/// A 2021-style mocktime, far below this host's wall clock.
const T0: u32 = 1_614_369_600;

fn temp_dir(tag: &str) -> PathBuf {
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
fn pay_tx(payee: &Hash160, tag: u8) -> RawTx {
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
fn third_party_tx() -> RawTx {
    pay_tx(&Hash160::from_stored([0x99; 20]), 0xEE)
}

/// Headers at `1..=len` where the block at height `h` carries the
/// coinbase plus `extra[h]`'s tx (when present) — the stored merkle root
/// is the TRUE root, so `verify_full_block` passes for honest blocks.
/// Returns the dir, the per-height header hashes (index `h − 1`) and the
/// full blocks in the same order.
fn make_chain(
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
struct SpyWallet {
    payee: Hash160,
    paid: Arc<Mutex<Vec<Hash160>>>,
}

impl WalletWatch for SpyWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: vec![self.payee],
            outpoints: Vec::new(),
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

/// A scripted side: headers to `tip` (the stored tip hash), one scan
/// batch covering `start..=tip`, the reported `withheld` list — the
/// shape the scanner's post-pass-2/defence list takes. Every
/// `scan_batch` start is recorded (the "count the heights requested"
/// assertion).
#[derive(Clone)]
struct Side {
    tip: u64,
    tip_hash: Hash256,
    withheld: Vec<(Hash256, u64)>,
    starts: Arc<Mutex<Vec<u64>>>,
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
    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        self.starts.lock().unwrap().push(start);
        let ph = self.scan(watch, start)?;
        Ok(ScanBatch {
            scanned: ph.scanned,
            events: ph.events,
            withheld: ph.withheld,
            done: true,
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
struct FakeFetcher {
    blocks: HashMap<Hash256, Block>,
    calls: Mutex<HashMap<Hash256, u32>>,
}

impl FakeFetcher {
    fn new(blocks: &[(&Block, &Hash256)]) -> Self {
        Self {
            blocks: blocks.iter().map(|(b, h)| (**h, (**b).clone())).collect(),
            calls: Mutex::new(HashMap::new()),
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
                Some(b) => Ok(b),
                None => Err(HiddenFetchError {
                    endpoint: format!("fake:{hash}"),
                    reason: "the fake has no such block (silent peer)".into(),
                }),
            }
        })
    }

    fn fetch_many<'a>(&'a self, hashes: &'a [Hash256]) -> HiddenBatchFetch<'a> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(hashes.len());
            for h in hashes {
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
}

/// One `SpvRuntime::startup`: the header store holds
/// `chain.hashes.len()` headers (the side reports `side_tip` of them),
/// the wallet watches `payee`, and the fetcher serves `served`.
/// `data_dir == None` opens a fresh data dir (created here, with the
/// address row); `Some(dir)` is a RELAUNCH on an existing dir — the same
/// wallet db and ledger are reused.
fn launch(
    tag: &str,
    chain: &ChainStore,
    side_tip: u64,
    withheld: Vec<(Hash256, u64)>,
    served: &[(&Block, &Hash256)],
    payee: &Hash160,
    data_dir: Option<&Path>,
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
    let (ev_tx, _ev_rx) = tokio::sync::broadcast::channel::<rl_core::api::Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side {
            tip: side_tip,
            tip_hash: chain.hashes[(side_tip - 1) as usize],
            withheld,
            starts: Arc::clone(&starts),
        }),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(chain.dir.clone())
    .with_hidden_fetcher(Some(fetcher_dyn));
    rt.startup(&SpyWallet {
        payee: *payee,
        paid: Arc::clone(&paid),
    })
    .unwrap();
    let ledger = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    Launch {
        dir,
        db_path,
        ledger,
        starts,
        paid,
        fetcher,
    }
}

fn scanned_height(db_path: &Path) -> u64 {
    let db = WalletDb::open(db_path).unwrap();
    db.settings_get("scanned_height")
        .unwrap()
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

const PAYEE: Hash160 = Hash160::from_stored([0x22; 20]);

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
/// arrived, so nothing is lost) and KEEPS the cap: the resume point
/// stays below it, and the next sync re-asks it. The cap assertion
/// holds on main too (the P3-H7 margin stands); the booking is the new
/// behaviour.
#[test]
fn genuine_withheld_payment_is_booked_and_keeps_the_cap() {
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
    );

    assert_eq!(launch.fetcher.calls(chain.hashes[19]), 1);
    // Booked as mined at the stored height…
    let status = launch.ledger.status_of(&pay.txid()).unwrap();
    assert!(
        matches!(status, Some(TxStatus::Confirmed | TxStatus::Final)),
        "the genuine withheld payment must be booked from the full block: {status:?}"
    );
    // …and its payee was handed to the wallet (the gap window grows).
    assert_eq!(*launch.paid.lock().unwrap(), vec![PAYEE]);

    // The cap stands: the resume point is BELOW the payment's height, so
    // the next sync re-asks it (F20 intact).
    assert_eq!(
        scanned_height(launch.db_path.as_path()),
        19,
        "a genuine withheld payment keeps the cap"
    );
    assert_eq!(*launch.starts.lock().unwrap(), vec![1]);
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
