//! P6-F017a (Fable 017 item 1): a MAINNET-SHAPED scripted profile for
//! end-to-end `rl-core` tests.
//!
//! The scripted sides in `scan_resume`/`live_scan` deliver what the test
//! wrote — nothing in the suite makes one behave the way mainnet did in
//! the P6-I run: withheld false positives every ~860 blocks (1,720 in
//! one pass), more used addresses than one gap window (activity past
//! index 49 — the one-pass-per-50-addresses cost of finding 011), and a
//! second header pass in the same process after a prune (finding 012:
//! the prune tests check the store after `prune_headers`; none then
//! runs `headers()` again with the restore's cover still set).
//!
//! This module's profile — one `MainnetSide` per test — drives
//! `SpvRuntime::startup` through four rounds on a 210,000-block chain:
//! - a withheld false positive every 750 blocks (the P6-I ~860 shape),
//!   served as full blocks so mid-pass resolution can drop them;
//! - 300 sequentially used addresses (one payment each, heights
//!   500..197,840) — past one 50-address gap window;
//! - round 1 is KILLED at 90 % (180,000): the persisted resume point
//!   must sit where the mid-pass-resolved frontier left it —
//!   180,000 on this main (P6-F015: every false positive the frontier
//!   outruns by 4,000 blocks is fetched and dropped mid-pass); on
//!   8fa5e49f the pin stands at the FIRST one's height − 1 (749) for
//!   the whole pass, and a kill never lets it end;
//! - round 2 relaunches on the same dir, resumes from the persisted
//!   point to 200,000, finishes clean, and the scan's end prunes the
//!   header store below the wallet's lowest confirming block (500 —
//!   the real staged prune through `prune_headers`);
//! - rounds 3 and 4 run TIPS 205,000 / 210,000 on the PRUNED store in
//!   the same process — the second header pass after the prune (the
//!   store is re-taken after the prune; the handle is stale until then),
//!   the restore's cover still set.
//!
//! Asserted, user-visible: the number of passes per round (no
//! 8-pass growth error — finding 011; on 8fa5e49f the 300 sequential
//! addresses take one pass per 50-address widening), `scanned_height`
//! after every round, and the bytes fetched AFTER the prune (only the
//! new ranges' false positives — nothing from the pre-prune era).
//!
//! The side is scripted exactly like its siblings (`scan_resume::Side`,
//! `BatchSide`): it reports, per batch, the withheld heights that fall
//! in the batch's range, so a rescan pass re-reports (and the resolver
//! re-fetches) what it reported before — the same re-report shape the
//! live peers take.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rl_core::api::{CoreError, CoreWarning, Event, SyncPhase};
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
use rl_spv::store::{Store, prune};
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, TxStatus};
use tokio::sync::broadcast;

// ── the profile's shape ───────────────────────────────────────────────────

/// The full chain (rounds 3 and 4 extend the tip onto it).
const CHAIN_LEN: u64 = 210_000;
/// Round 1's reported tip (the kill sits at 90 % of it).
const ROUND1_TIP: u64 = 200_000;
/// The kill: the process dies as the batch starting at 180,001 is asked.
const KILL_AT: u64 = 180_000;
/// 300 sequentially used addresses — past one 50-address gap window.
const N_ADDR: u32 = 300;
/// The wallet's gap (spec 13).
const GAP: u32 = 50;
/// The side's batch size in blocks (the live scanner's 500–2,000 shape).
const BATCH: u64 = 1_000;
/// A withheld false positive every 750 blocks (P6-I: every ~860).
const FP_PERIOD: u64 = 750;
/// The mid-pass resolve trigger's gap (spv.rs `RESOLVE_GAP_BLOCKS`).
const RESOLVE_GAP: u64 = 4_000;
/// Payment `i` is mined at `PAY_H0 + i * PAY_STEP` (i in 0..N_ADDR):
/// sequential usage spread across the whole chain (last at 197,840).
const PAY_H0: u64 = 500;
const PAY_STEP: u64 = 660;
/// The wallet's lowest confirming block — the header-prune keep floor.
const MIN_TX_HEIGHT: u64 = PAY_H0;
/// One false-positive block on the wire (80-byte header + two ~40-byte
/// txs: the coinbase and the third-party payment).
const FP_BLOCK_BYTES: u64 = 80 + 2 * 40;

/// The h160 of external index `i` (distinct up to 65535; the two-byte
/// encoding is the `grow450` one — one byte collides past index 255).
fn address_at(i: u32) -> Hash160 {
    let mut b = [0u8; 20];
    b[0] = (i & 0xFF) as u8;
    b[1] = ((i >> 8) & 0xFF) as u8;
    Hash160::from_stored(b)
}

/// The index an h160 encodes (this encoding only).
fn index_of(h: &Hash160) -> Option<u32> {
    let b = h.as_bytes();
    if b[2..].iter().all(|&x| x == 0) {
        Some(b[0] as u32 | ((b[1] as u32) << 8))
    } else {
        None
    }
}

/// The withheld false-positive heights at or below `upto`.
fn fp_heights(upto: u64) -> Vec<u64> {
    ((FP_PERIOD..=upto / FP_PERIOD * FP_PERIOD).step_by(FP_PERIOD as usize)).collect()
}

// ── fixtures ──────────────────────────────────────────────────────────────

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rl-mainnet-shape-{tag}-{}-{ts}",
        std::process::id()
    ));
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

/// A plain payment to the P2PKH `payee`; the 16-bit `tag` keeps the txid
/// distinct well past 255 payments.
fn pay_tx(payee: &Hash160, tag: u16) -> RawTx {
    let mut id = [0u8; 32];
    id[0] = tag as u8;
    id[1] = (tag >> 8) as u8;
    RawTx {
        version: 2,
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
            script: p2pkh(payee),
            value: 100_000_000,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A third-party payment (pays a hash160 the wallet does NOT watch) — the
/// bloom false positive; `tag` keeps each height's candidate distinct.
fn third_party_tx(tag: u16) -> RawTx {
    pay_tx(&Hash160::from_stored([0x99; 20]), tag)
}

/// A 2021-style mocktime, far below this host's wall clock.
const T0: u32 = 1_614_369_600;

// ── the profile ───────────────────────────────────────────────────────────

/// One built profile: the 210,000-block header chain with its payments
/// and false positives, the fetcher (serving the false-positive blocks),
/// and the side. A profile is single-flight: the side records every ask.
struct Profile {
    /// The data dir (wallet sqlite + ledger).
    dir: PathBuf,
    db_path: PathBuf,
    /// The chain store dir (`headers.dat` + `chain.sqlite`).
    chain_dir: PathBuf,
    /// The payments: `(height, payee, tx)` — sequential use of 300
    /// addresses.
    pays: Vec<(u64, Hash160, RawTx)>,
    side: Arc<MainnetSide>,
    fetcher: Arc<ByteFetcher>,
}

/// Builds the 210,000-block chain (coinbase + the payment at `h` when
/// present + the false positive at `h` when present), stores the headers,
/// and keeps only the false-positive blocks for the fetcher.
fn build_profile(tag: &str) -> Profile {
    let dir = temp_dir(tag);
    let chain_dir = dir.join("chain");
    std::fs::create_dir_all(&chain_dir).unwrap();

    // The shape: payments (sequential use of 300 addresses) and the
    // withheld false positives (one every 750 blocks).
    let mut pay_at: HashMap<u64, (Hash160, RawTx)> = HashMap::with_capacity(N_ADDR as usize);
    let mut pays: Vec<(u64, Hash160, RawTx)> = Vec::with_capacity(N_ADDR as usize);
    for i in 0..N_ADDR {
        let h = PAY_H0 + i as u64 * PAY_STEP;
        let payee = address_at(i);
        pay_at.insert(h, (payee, pay_tx(&payee, i as u16)));
        pays.push((h, payee, pay_tx(&payee, i as u16)));
    }

    let mut store = Store::open_cold(&chain_dir, 1).unwrap();
    let mut prev = Hash256::ZERO;
    let mut hashes: Vec<Hash256> = Vec::with_capacity(CHAIN_LEN as usize);
    let mut served: Vec<(Hash256, Block, u64)> = Vec::new();
    for h in 1..=CHAIN_LEN {
        let mut txs = vec![coinbase(1_000)];
        let mut has_fp = false;
        if let Some((_, ptx)) = pay_at.get(&h) {
            txs.push(ptx.clone());
        }
        if (h % FP_PERIOD) == 0 {
            txs.push(third_party_tx((h / FP_PERIOD) as u16));
            has_fp = true;
        }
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
        if has_fp {
            served.push((hdr.hash(), block.clone(), h));
        }
        prev = hdr.hash();
        hashes.push(prev);
    }
    store.dat.flush().unwrap();
    drop(store);

    let fetcher = Arc::new(ByteFetcher::new(&served));
    let side = Arc::new(MainnetSide::new(chain_dir.clone(), hashes, &pays));
    let db_path = dir.join("wallet.sqlite");
    Profile {
        dir,
        db_path,
        chain_dir,
        pays,
        side,
        fetcher,
    }
}

/// A full-block fetcher that SERVES the profile's false-positive blocks
/// and accounts the bytes it serves (the "bytes fetched" assertion).
/// Unserved hashes fail with the silent-peer shape — the resolver keeps
/// their cap (the safe default).
struct ByteFetcher {
    blocks: HashMap<Hash256, (Block, u64)>,
    calls: Mutex<HashMap<Hash256, u32>>,
    bytes: AtomicUsize,
    heights: Mutex<Vec<u64>>,
}

impl ByteFetcher {
    fn new(blocks: &[(Hash256, Block, u64)]) -> Self {
        Self {
            blocks: blocks
                .iter()
                .map(|(h, b, hgt)| (*h, (b.clone(), *hgt)))
                .collect(),
            calls: Mutex::new(HashMap::new()),
            bytes: AtomicUsize::new(0),
            heights: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, hash: Hash256) {
        *self.calls.lock().unwrap().entry(hash).or_insert(0) += 1;
        if let Some((b, h)) = self.blocks.get(&hash) {
            self.bytes
                .fetch_add(block_bytes(b) as usize, Ordering::SeqCst);
            self.heights.lock().unwrap().push(*h);
        }
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst) as u64
    }

    fn len_marks(&self) -> usize {
        self.heights.lock().unwrap().len()
    }

    /// The heights the fetcher served since `mark`.
    fn heights_since(&self, mark: usize) -> Vec<u64> {
        self.heights.lock().unwrap()[mark..].to_vec()
    }
}

fn block_bytes(b: &Block) -> u64 {
    80 + (b.transactions.len() as u64) * 40
}

impl HiddenBlockFetcher for ByteFetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        self.record(hash);
        let entry = self.blocks.get(&hash).map(|(b, _)| b.clone());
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
        _deadline: Option<Instant>,
    ) -> HiddenBatchFetch<'a> {
        let owned: Vec<Hash256> = hashes.to_vec();
        for h in &owned {
            self.record(*h);
        }
        let blocks: Vec<Option<Block>> = owned
            .iter()
            .map(|h| self.blocks.get(h).map(|(b, _)| b.clone()))
            .collect();
        Box::pin(async move {
            blocks
                .into_iter()
                .map(|b| match b {
                    Some(b) => Ok(b),
                    None => Err(HiddenFetchError {
                        endpoint: "fake".into(),
                        reason: "the fake has no such block (silent peer)".into(),
                    }),
                })
                .collect()
        })
    }
}

// ── the scripted side ─────────────────────────────────────────────────────

/// The mainnet-shaped side: headers from its own (prunable) `headers.dat`
/// store, batches of `BATCH` blocks delivering the profile's payments
/// (delivered once) and reporting the withheld false positives that fall
/// in the batch's range (re-reported on a rescan pass — the live
/// re-report shape). It counts every `scan_batch` ask as
/// `(watch_len, start)`, remembers every `cover_from` ask, prunes its
/// store through the REAL `prune_headers` on `prune_after_scan` (then
/// drops the handle — a pruned store is stale), and kills the launch when
/// the next batch start passes `dies_at`.
#[derive(Clone)]
struct MainnetSide {
    chain_dir: PathBuf,
    hashes: Arc<Vec<Hash256>>,
    pays: Arc<Vec<(u64, Hash160, RawTx)>>,
    tip: Arc<Mutex<u64>>,
    dies_at: Arc<Mutex<Option<u64>>>,
    calls: Arc<Mutex<Vec<(usize, u64)>>>,
    extends: Arc<AtomicUsize>,
    delivered: Arc<Mutex<HashSet<Txid>>>,
    header_calls: Arc<AtomicUsize>,
    store_opens: Arc<AtomicUsize>,
    cover_asks: Arc<Mutex<Vec<u64>>>,
    covers: Arc<Mutex<Vec<(u64, bool)>>>,
    prune_floors: Arc<Mutex<Vec<Option<u64>>>>,
    pruned_bases: Arc<Mutex<Vec<u64>>>,
    store: Arc<Mutex<Option<Store>>>,
}

impl MainnetSide {
    fn new(chain_dir: PathBuf, hashes: Vec<Hash256>, pays: &[(u64, Hash160, RawTx)]) -> Self {
        Self {
            chain_dir,
            hashes: Arc::new(hashes),
            pays: Arc::new(pays.to_vec()),
            tip: Arc::new(Mutex::new(ROUND1_TIP)),
            dies_at: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(Vec::new())),
            extends: Arc::new(AtomicUsize::new(0)),
            delivered: Arc::new(Mutex::new(HashSet::new())),
            header_calls: Arc::new(AtomicUsize::new(0)),
            store_opens: Arc::new(AtomicUsize::new(0)),
            cover_asks: Arc::new(Mutex::new(Vec::new())),
            covers: Arc::new(Mutex::new(Vec::new())),
            prune_floors: Arc::new(Mutex::new(Vec::new())),
            pruned_bases: Arc::new(Mutex::new(Vec::new())),
            store: Arc::new(Mutex::new(None)),
        }
    }

    /// The current reported tip / kill point (set per round).
    fn set_round(&self, tip: u64, dies_at: Option<u64>) {
        *self.tip.lock().unwrap() = tip;
        *self.dies_at.lock().unwrap() = dies_at;
    }

    /// One stored-header read. The handle is re-taken after a prune
    /// (the on-disk layout changed; the in-memory records buffer is
    /// stale) — the re-take is what the finding 012 header pass exercises.
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        let mut slot = self.store.lock().unwrap();
        if slot.is_none() {
            *slot = Some(Store::open(&self.chain_dir).unwrap());
            self.store_opens.fetch_add(1, Ordering::SeqCst);
        }
        f(slot.as_ref().unwrap())
    }

    /// Invalidate the handle (after a prune): the next header read
    /// re-opens the store at the new base.
    fn set_pruned(&self) {
        *self.store.lock().unwrap() = None;
    }
}

impl SpvSide for MainnetSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        // Every `headers()` open is a header pass against the store —
        // rounds 3 and 4's are the post-prune passes of finding 012.
        self.header_calls.fetch_add(1, Ordering::SeqCst);
        let tip = *self.tip.lock().unwrap();
        self.with_store(|_st| {
            Ok(HeaderPhase {
                tip,
                hash: self.hashes[(tip - 1) as usize],
                pow_verified_through: tip,
                forked_at: None,
                peers: 3,
                agreed: true,
            })
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    /// The ChainLock locks the CURRENT tip (the steady state): its pin
    /// never sits below the wallet's floor, so the header-prune keep
    /// floor is the wallet's (the checkpoint window's 61,840 floor loses
    /// to it here, as on the real P6-I run).
    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(tip),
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
        if let Some(d) = *self.dies_at.lock().unwrap()
            && start > d
        {
            // The kill: the process dies as the next batch is asked for —
            // the batches before it kept their persisted resume points.
            return Err(SpvError::Phase {
                phase: "scan",
                message: "the process was killed mid-scan".into(),
            });
        }
        let tip = *self.tip.lock().unwrap();
        if start > tip {
            return Ok(ScanBatch {
                scanned: tip,
                events: Vec::new(),
                withheld: Vec::new(),
                done: true,
            });
        }
        let end = (start + BATCH - 1).min(tip);
        // The payments whose height sits in this batch AND whose payee is
        // in the watch handed to THIS call (delivered once — the scanner's
        // delivered-set semantics; a rescan pass never re-delivers).
        let mut events = Vec::new();
        for (h, payee, tx) in self.pays.iter() {
            if *h >= start && *h <= end && watch.hash160s.contains(payee) {
                let mut seen = self.delivered.lock().unwrap();
                if seen.insert(tx.txid()) {
                    events.push({
                        let __x162 = tx.clone();
                        SpvEvent::ScanTx {
                            txid: __x162.txid(),
                            tx: __x162,
                            height: *h,
                            block_hash: self.hashes[(*h - 1) as usize],
                        }
                    });
                }
            }
        }
        // The withheld candidates the peers report for this range (every
        // one of them — the live peers re-report on a rescan pass; the
        // candidate's txid is that height's third-party payment, stable
        // across passes).
        let withheld: Vec<(Hash256, u64)> = fp_heights(end)
            .into_iter()
            .filter(|&h| h >= start)
            .map(|h| (third_party_tx((h / FP_PERIOD) as u16).txid(), h))
            .collect();
        Ok(ScanBatch {
            scanned: end,
            events,
            withheld,
            done: end >= tip,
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

    fn cover_from(&self, height: u64) {
        self.cover_asks.lock().unwrap().push(height);
    }

    fn covers(&self, height: u64) -> bool {
        let ok = self.with_store(|st| st.dat.base_height() <= height);
        self.covers.lock().unwrap().push((height, ok));
        ok
    }

    /// The real, staged header prune: the keep floor is the live formula
    /// (checkpoint window, the wallet's lowest confirming block, the
    /// ChainLock pins) against the store's own facts, and the store
    /// handle is dropped afterwards (the next header pass re-takes it at
    /// the new base).
    fn prune_after_scan(&self, min_wallet_tx: Option<u64>) {
        self.prune_floors.lock().unwrap().push(min_wallet_tx);
        // A `bool`, not a call inside the guard: `set_pruned` takes the
        // SAME store mutex (a std Mutex is not reentrant — calling it
        // from inside the guard deadlocks the scan).
        let pruned = {
            let mut slot = self.store.lock().unwrap();
            if slot.is_none() {
                *slot = Some(Store::open(&self.chain_dir).unwrap());
                self.store_opens.fetch_add(1, Ordering::SeqCst);
            }
            let st = slot.as_ref().unwrap();
            let base = st.dat.base_height();
            let tip = st.dat.tip_height();
            let mut moved = false;
            if let Some(tip) = tip {
                let latest_cp = st
                    .checkpoint_table()
                    .as_slice()
                    .iter()
                    .map(|cp| cp.height)
                    .filter(|&h| h <= tip)
                    .max();
                let keep = prune::target(
                    base,
                    tip,
                    latest_cp,
                    min_wallet_tx,
                    st.min_chainlock_height(),
                );
                if let Some(keep_from) = keep {
                    prune::prune_headers(st, keep_from).unwrap();
                    // prune_headers commits the new base to sqlite meta;
                    // the in-memory dat.base_height() is not bumped, so
                    // record the committed value (keep_from), not the
                    // stale field.
                    self.pruned_bases.lock().unwrap().push(keep_from);
                    // Only a prune that actually moved the base
                    // invalidates the handle — a no-op target
                    // (floor == base) leaves the store untouched and the
                    // live handle reusable.
                    moved = true;
                }
            }
            moved
        };
        if pruned {
            self.set_pruned();
        }
    }
}

// ── the wallet ────────────────────────────────────────────────────────────

/// A fake wallet with real gap-policy arithmetic over the 300-address
/// space: `watch` keeps the full 50-gap of unused addresses past the
/// last used index; `mark_paid` both grows the window AND persists the
/// `addresses` row FIRST (P5-A0-F3 ordering — the batch's booking runs
/// right after and drops a coin paying a row-less address). On relaunch
/// the seed comes from those rows, exactly what Core reads when it opens
/// a restored wallet. The ledger sits in a Mutex (rusqlite's Connection
/// is Send, not Sync — the `WalletWatch` bound needs both).
#[derive(Clone)]
struct MainnetWallet {
    inner: Arc<Mutex<MainnetWalletState>>,
    ledger: Arc<Mutex<Ledger>>,
}

struct MainnetWalletState {
    used_external: Vec<u32>,
    min_paid_height: Option<u64>,
}

impl MainnetWallet {
    fn new(db_path: &Path, seed_min: Option<u64>) -> Self {
        // Seed the used set from the ledger's address rows — the
        // relaunched wallet's window covers everything its previous
        // session used (plus the gap), exactly as Core reads the rows.
        let ledger = Ledger::open(db_path, Params::REGTEST).unwrap();
        let rows = {
            let mut stmt = ledger
                .db()
                .conn()
                .prepare("SELECT derivation_index FROM addresses WHERE account = 0 AND chain = 0")
                .unwrap();
            stmt.query_map([], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<i64>, _>>()
                .unwrap()
        };
        let mut used_external: Vec<u32> = rows.into_iter().map(|i| i as u32).collect();
        // A relaunched wallet's lowest confirming block is the ledger's
        // booked minimum (the rows' lowest index maps to the lowest
        // payment height in this profile) — not None.
        let min_from_rows = used_external
            .iter()
            .copied()
            .min()
            .map(|i| PAY_H0 + i as u64 * PAY_STEP);
        used_external.sort_unstable();
        used_external.dedup();
        Self {
            inner: Arc::new(Mutex::new(MainnetWalletState {
                used_external,
                min_paid_height: seed_min.or(min_from_rows),
            })),
            ledger: Arc::new(Mutex::new(ledger)),
        }
    }
}

impl WalletWatch for MainnetWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let s = self.inner.lock().unwrap();
        let end = match s.used_external.last().copied() {
            Some(m) => m.saturating_add(GAP).saturating_add(1),
            None => GAP,
        };
        let hash160s = (0..end).map(address_at).collect();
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
        let Some(idx) = index_of(hash) else {
            return Ok(());
        };
        // Persist the address row FIRST (P5-A0-F3): the batch's booking
        // runs right after and drops a coin paying a row-less address.
        let addr = Address::p2pkh(*hash).display(&Params::REGTEST);
        self.ledger
            .lock()
            .unwrap()
            .db()
            .conn()
            .execute(
                "INSERT OR REPLACE INTO addresses (account, chain, derivation_index, address) \
                 VALUES (0, 0, ?1, ?2)",
                rusqlite::params![idx as i64, addr],
            )
            .unwrap();
        let h = PAY_H0 + idx as u64 * PAY_STEP;
        let mut s = self.inner.lock().unwrap();
        s.min_paid_height = Some(match s.min_paid_height {
            Some(x) => x.min(h),
            None => h,
        });
        if !s.used_external.contains(&idx) {
            s.used_external.push(idx);
            s.used_external.sort_unstable();
        }
        Ok(())
    }

    fn min_tx_height(&self) -> Option<u64> {
        self.inner.lock().unwrap().min_paid_height
    }
}

// ── one scripted round ────────────────────────────────────────────────────

/// The observable state of one round (one `SpvRuntime::startup`).
struct Round {
    outcome: Result<(), CoreError>,
    /// Every `scan_batch` ask as `(watch_len, start)`, this round's slice.
    calls: Vec<(usize, u64)>,
    /// The `Sync(Scanning)` heights, in order (`scanned_height over
    /// time`).
    sync_heights: Vec<u32>,
    /// The sync's warning messages (an 8-pass growth error would land
    /// here).
    warnings: Vec<String>,
    /// Bytes the fetcher served during the round.
    bytes: u64,
    /// The heights the fetcher served during the round (in order).
    fetched_heights: Vec<u64>,
    /// The `covers` checks, this round's slice.
    covers: Vec<(u64, bool)>,
}

/// One `SpvRuntime::startup` on `data_dir` (the first round creates the
/// wallet db + ledger and notes all 300 address rows so every payment is
/// book-relevant; later rounds relaunch on the same dir — the same
/// wallet db and ledger). Catch-up is disabled (`with_catchup_range`
/// `None`) so the fetcher's bytes account exactly the withheld-block
/// resolutions.
fn run_round(
    profile: &Profile,
    tip: u64,
    dies_at: Option<u64>,
    data_dir: Option<&Path>,
    seed_min: Option<u64>,
    marks: &Marks,
) -> Round {
    profile.side.set_round(tip, dies_at);
    let dir = data_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| profile.dir.clone());
    let db_path = dir.join("wallet.sqlite");
    let ledger = match data_dir {
        None => Ledger::create(&db_path, Params::REGTEST).unwrap(),
        Some(_) => Ledger::open(&db_path, Params::REGTEST).unwrap(),
    };
    if data_dir.is_none() {
        // A fresh wallet scans from the genesis. Its address rows are
        // written as the scan marks each payment (the booking's
        // relevance check reads them — the P5-A0-F3 ordering lives in
        // `MainnetWallet::mark_paid`).
        //
        // P6-X108: `scan_from` = 0 — the created-regtest value
        // (`persist_scan_from`), not 1: 1 is the RESTORE shape, and an
        // open without the saved first-scan flag that finds a restore's
        // marker below the tip backfills the flag. The scan start is
        // 1 either way (`first_scan_start` floors at 1).
        let db = WalletDb::open(&db_path).unwrap();
        db.settings_set("scan_from", "0").unwrap();
        drop(db);
    }
    let (ev_tx, mut ev_rx) = broadcast::channel::<Event>(4096);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        profile.side.clone(),
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(ledger),
    )
    .with_wallet_db(Some(db_path.clone()))
    .with_chain_dir(profile.chain_dir.clone())
    .with_hidden_fetcher(Some(
        Arc::clone(&profile.fetcher) as Arc<dyn HiddenBlockFetcher>
    ))
    // F017's shape is the scan's, not the catch-up's: no full-block
    // catch-up tail in any round (its bytes would pollute the
    // post-prune account).
    .with_catchup_range(None);
    let outcome = rt.startup(&MainnetWallet::new(&db_path, seed_min));
    // Drain the round's events (the pill's `scanned_height over time`).
    let mut sync_heights = Vec::new();
    let mut warnings = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            Event::Sync(p) if p.phase == SyncPhase::Scanning => sync_heights.push(p.height),
            Event::Warning(CoreWarning::Message(m)) => warnings.push(m),
            _ => {}
        }
    }
    let all_calls = profile.side.calls.lock().unwrap().clone();
    let calls = all_calls[marks.calls..].to_vec();
    let all_covers = profile.side.covers.lock().unwrap().clone();
    let covers = all_covers[marks.covers..].to_vec();
    Round {
        outcome,
        calls,
        sync_heights,
        warnings,
        bytes: profile.fetcher.bytes() - marks.bytes,
        fetched_heights: profile.fetcher.heights_since(marks.fetched),
        covers,
    }
}

/// The per-round read marks (the side/fetcher counters are shared across
/// the rounds — they record everything; the slices are cut here).
#[derive(Clone)]
struct Marks {
    calls: usize,
    covers: usize,
    bytes: u64,
    fetched: usize,
}

impl Marks {
    fn take(profile: &Profile) -> Self {
        Self {
            calls: profile.side.calls.lock().unwrap().len(),
            covers: profile.side.covers.lock().unwrap().len(),
            bytes: profile.fetcher.bytes(),
            fetched: profile.fetcher.len_marks(),
        }
    }
}

/// The persisted resume point (the user-visible `scanned_height`).
fn scanned_height(db_path: &Path) -> u64 {
    let db = WalletDb::open(db_path).unwrap();
    db.settings_get("scanned_height")
        .unwrap()
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// P6-X19: the stored growth floor (`scan_growth_floor`); empty is unset.
fn growth_floor(db_path: &Path) -> Option<String> {
    WalletDb::open(db_path)
        .unwrap()
        .settings_get("scan_growth_floor")
        .unwrap()
        .filter(|s| !s.is_empty())
}

/// The number of scan passes a round ran: each pass restarts its batches
/// at the round's scan start, so the start's occurrence count is the pass
/// count (a killed pass counts once — it restarted nothing).
fn pass_count(calls: &[(usize, u64)]) -> usize {
    let start = calls.first().map(|c| c.1).unwrap_or(0);
    calls.iter().filter(|c| c.1 == start).count()
}

fn assert_monotonic(hs: &[u32]) {
    assert!(hs.windows(2).all(|w| w[0] <= w[1]), "non-monotonic: {hs:?}");
}

// ── the tests ─────────────────────────────────────────────────────────────

/// The full mainnet-shaped journey: a kill at 90 %, a clean rescan to
/// 200,000 that PRUNES the header store, then two more rounds on the
/// pruned store (tips 205,000 / 210,000 — the second header pass after
/// the prune, in the same process, the restore's cover still set).
/// Asserts what a user sees: passes, `scanned_height` after every round,
/// and the bytes fetched after the prune.
#[test]
fn mainnet_shape_kill_prune_then_two_more_rounds() {
    let profile = build_profile("journey");
    let db = &profile.db_path;
    let mut marks = Marks {
        calls: 0,
        covers: 0,
        bytes: 0,
        fetched: 0,
    };

    // ── round 1: 1..200,000, killed at 180,000 (90 %) ─────────────────
    let r1 = run_round(&profile, ROUND1_TIP, Some(KILL_AT), None, None, &marks);
    assert!(r1.outcome.is_err(), "the side kills round 1 at 90 %");
    let starts: Vec<u64> = r1.calls.iter().map(|c| c.1).collect();
    assert_eq!(starts[0], 1, "a fresh wallet scans from height 1");
    assert_eq!(
        *starts.last().unwrap(),
        KILL_AT + 1,
        "the last ask is the one the kill answers"
    );
    // ONE pass: the 300-address window grows between batches (P6-F011
    // option B step 1), never one pass per 50-address widening (finding
    // 011 — on 8fa5e49f this wallet takes eight widenings and errors).
    assert_eq!(pass_count(&r1.calls), 1, "round 1 is one growth-kept pass");
    assert!(
        r1.warnings.iter().all(|w| !w.contains("still growing")),
        "no pass-cap growth warning on the 300-address wallet: {:?}",
        r1.warnings
    );
    // The mid-pass resolution fetched and dropped every false positive
    // the frontier outran by 4,000 blocks — by the last finished batch
    // (180,000) the last unresolved one (176,250) has aged 3,750... the
    // burst at that boundary resolves it too: the persisted resume point
    // sits AT the kill, not at the first false positive's height - 1
    // (749) where 8fa5e49f pins it for the whole pass.
    assert_eq!(
        scanned_height(db),
        KILL_AT,
        "the kill at {KILL_AT} leaves the resume point at the resolved \
         frontier (the {RESOLVE_GAP}-block gap fires per FP burst, so all \
         {} false positives were fetched and dropped mid-pass)",
        fp_heights(KILL_AT).len()
    );
    assert_eq!(
        r1.fetched_heights,
        fp_heights(KILL_AT),
        "round 1 fetches exactly the false positives the frontier outran, each once"
    );
    assert_eq!(
        r1.bytes,
        (fp_heights(KILL_AT).len() as u64) * FP_BLOCK_BYTES
    );
    // The window grew past one gap window inside the one pass.
    let max_watch = r1.calls.iter().map(|(w, _)| *w).max().unwrap_or(0);
    assert!(
        max_watch >= N_ADDR as usize - 30,
        "the window reached past the used addresses ({max_watch})"
    );
    assert!(
        profile.side.extends.load(Ordering::SeqCst) > 0,
        "the grown watch was handed mid-pass"
    );
    // The pill's heights climbed monotonically to the kill.
    assert_monotonic(&r1.sync_heights);
    assert_eq!(
        r1.sync_heights.last().copied().unwrap_or(0) as u64,
        KILL_AT,
        "round 1's scan reached the kill"
    );
    // P6-X19: the window grew mid-pass and the kill came before the
    // pass-end re-cover — the growing batch stored the pass's floor.
    assert_eq!(
        growth_floor(db).as_deref(),
        Some("0"),
        "the cut pass leaves its growth floor (start - 1) on disk"
    );
    marks = Marks::take(&profile);

    // ── round 2: relaunch on the same dir, 180,001..200,000 ───────────
    let r2 = run_round(&profile, ROUND1_TIP, None, Some(&profile.dir), None, &marks);
    assert!(
        r2.outcome.is_ok(),
        "round 2 must complete: {:?}",
        r2.outcome
    );
    let starts2: Vec<u64> = r2.calls.iter().map(|c| c.1).collect();
    // P6-X19: round 1's window grew mid-pass and the kill came before the
    // pass-end re-cover, so the blocks it stored were never scanned with
    // the addresses the growth added. Round 2 first re-checks 1..=KILL_AT
    // ONCE with the grown window — the resume point is NOT moved (it stays
    // at KILL_AT: the owner's P6-F011/F015 rule) — and then resumes at the
    // persisted point + 1. Uninterrupted, the same restore runs its pass
    // and one rescan over the whole range, so the kill costs no extra
    // pass: the resumed restore only stops skipping this one.
    let recheck = starts2.iter().take_while(|s| **s <= KILL_AT).count();
    assert_eq!(
        starts2[..recheck],
        (0..KILL_AT / BATCH)
            .map(|i| i * BATCH + 1)
            .collect::<Vec<_>>(),
        "round 2 first re-checks 1..=KILL_AT with the grown window, exactly once"
    );
    assert_eq!(
        starts2[recheck],
        KILL_AT + 1,
        "round 2 resumes at the persisted point + 1"
    );
    assert_eq!(
        growth_floor(db),
        None,
        "the finished re-check cleared the growth floor"
    );
    // Two passes: pass 1 finds the 28 addresses beyond the seeded window,
    // which widen it by the gap (last-used + 50) — the ONE end-of-pass
    // rescan (P6-F011 option B) re-covers the range with the full window
    // instead of a new pass per widening (the pre-F011 shape, error after
    // eight). No cap warning: two passes is far below the eight.
    assert_eq!(
        pass_count(&r2.calls[recheck..]),
        2,
        "round 2 (after the re-check) is pass 1 plus its one rescan"
    );
    assert!(
        r2.warnings.iter().all(|w| !w.contains("still growing")),
        "no pass-cap growth warning in round 2: {:?}",
        r2.warnings
    );
    assert_eq!(
        scanned_height(db),
        ROUND1_TIP,
        "round 2's clean scan reaches its tip (every false positive resolved)"
    );
    // Each new false positive is fetched in pass 1 AND the rescan pass —
    // the peers re-report the withheld candidates for the re-covered
    // range, so resolve verifies them again (idempotent; the block
    // confirms "not ours" both times).
    let r2_fps = fp_heights(ROUND1_TIP)
        .into_iter()
        .filter(|&h| h > KILL_AT)
        .collect::<Vec<_>>();
    // P6-X19: the re-check verifies the candidates of 1..=KILL_AT once
    // more, against the grown window (round 1 checked those blocks with
    // the narrower one).
    let mut expected: Vec<u64> = fp_heights(KILL_AT);
    expected.extend(r2_fps.clone());
    expected.extend(r2_fps);
    assert_eq!(
        r2.fetched_heights, expected,
        "round 2 fetches the re-checked range's false positives once, then \
         the new ones once per pass (pass + rescan)"
    );
    // The scan's end pruned the header store below the wallet's lowest
    // confirming block (the checkpoint window's 61,840 floor loses to
    // it; the ChainLock's tip pin does not bind).
    assert_eq!(
        *profile.side.prune_floors.lock().unwrap().last().unwrap(),
        Some(MIN_TX_HEIGHT)
    );
    assert_eq!(
        *profile.side.pruned_bases.lock().unwrap().last().unwrap(),
        MIN_TX_HEIGHT,
        "the staged prune kept from the wallet floor"
    );
    // All 300 sequential uses are booked (the 272 the first pass found
    // plus the 28 the rescan-era batches found in round 2).
    let ledger2 = Ledger::open(db, Params::REGTEST).unwrap();
    let booked = profile
        .pays
        .iter()
        .filter(|(_, _, tx)| {
            matches!(
                ledger2.status_of(&tx.txid()).unwrap(),
                Some(TxStatus::Confirmed | TxStatus::Final)
            )
        })
        .count();
    assert_eq!(
        booked, N_ADDR as usize,
        "all 300 sequential uses are booked"
    );
    marks = Marks::take(&profile);
    // The "after the prune" byte account spans rounds 3+4 — keep the
    // round-2 mark for it; `marks` is re-taken before each later round so
    // the per-round call slices stay correct.
    let prune_marks = marks.clone();

    // ── round 3: tip 205,000 on the PRUNED store ──────────────────────
    let r3 = run_round(
        &profile,
        205_000,
        None,
        Some(&profile.dir),
        Some(MIN_TX_HEIGHT),
        &marks,
    );
    assert!(
        r3.outcome.is_ok(),
        "round 3 must complete: {:?}",
        r3.outcome
    );
    assert_eq!(
        r3.calls.first().unwrap().1,
        ROUND1_TIP + 1,
        "round 3 starts at round 2's tip + 1"
    );
    assert_eq!(pass_count(&r3.calls), 1, "round 3 is one pass (no growth)");
    assert_eq!(scanned_height(db), 205_000);
    // The header pass ran AGAIN against the pruned store in the same
    // process: the store was re-taken after the prune and the scan start
    // is still covered (base 500 ≤ 200,001).
    assert!(
        r3.covers.iter().any(|&(_, ok)| ok),
        "the pruned store covers round 3's scan start: {:?}",
        r3.covers
    );
    marks = Marks::take(&profile);

    // ── round 4: tip 210,000 ──────────────────────────────────────────
    let r4 = run_round(
        &profile,
        CHAIN_LEN,
        None,
        Some(&profile.dir),
        Some(MIN_TX_HEIGHT),
        &marks,
    );
    assert!(
        r4.outcome.is_ok(),
        "round 4 must complete: {:?}",
        r4.outcome
    );
    assert_eq!(
        r4.calls.first().unwrap().1,
        205_001,
        "round 4 starts at round 3's tip + 1"
    );
    assert_eq!(pass_count(&r4.calls), 1, "round 4 is one pass");
    assert_eq!(scanned_height(db), CHAIN_LEN);

    // ── bytes fetched AFTER the prune ─────────────────────────────────
    // Rounds 3 and 4 fetch only their own ranges' false positives —
    // nothing from the pre-prune era (the pruned store covers every scan
    // start; the fetcher re-served no old block).
    let fetched_after = profile.fetcher.heights_since(prune_marks.fetched);
    let expect_after: Vec<u64> = fp_heights(CHAIN_LEN)
        .into_iter()
        .filter(|&h| h > ROUND1_TIP)
        .collect();
    assert_eq!(
        fetched_after, expect_after,
        "after the prune, only the new ranges' false positives are fetched"
    );
    let bytes_after = profile.fetcher.bytes() - prune_marks.bytes;
    assert_eq!(
        bytes_after,
        (expect_after.len() as u64) * FP_BLOCK_BYTES,
        "the post-prune bytes are exactly the new false-positive blocks"
    );
    // The store was opened twice in total: the first round's open, and
    // round 3's re-take after the prune invalidated round 2's handle
    // (rounds 2 and 4 reuse a live handle; four rounds still make four
    // header-pass calls — `header_calls`, counted per `headers()`, would
    // be 4). Finding 012's shape — a header pass against the pruned
    // store in the same process.
    assert_eq!(
        profile.side.store_opens.load(Ordering::SeqCst),
        2,
        "the post-prune header pass re-took the store"
    );
}

/// The narrower unit on the same profile: round 1 alone (the kill). The
/// resume point tracks the mid-pass-resolved frontier — the finding 015
/// assertion, isolated from the prune/rounds story.
#[test]
fn mainnet_shape_kill_leaves_the_resume_point_at_the_frontier() {
    let profile = build_profile("kill");
    let db = &profile.db_path;
    let marks = Marks {
        calls: 0,
        covers: 0,
        bytes: 0,
        fetched: 0,
    };
    let r1 = run_round(&profile, ROUND1_TIP, Some(KILL_AT), None, None, &marks);
    assert!(r1.outcome.is_err(), "the side kills the round at 90 %");

    assert_eq!(
        scanned_height(db),
        KILL_AT,
        "the kill leaves the resume point at the resolved frontier ({KILL_AT}), \
         not the first false positive's height - 1 (749) where 8fa5e49f pins it"
    );
    // The window grew well past one gap window inside the one pass —
    // sequential use of 300 addresses, no 8-pass error.
    let max_watch = r1.calls.iter().map(|(w, _)| *w).max().unwrap_or(0);
    assert!(
        max_watch >= 300,
        "the window reached past the used addresses ({max_watch})"
    );
    assert_eq!(pass_count(&r1.calls), 1, "one growth-kept pass");
    assert!(
        r1.warnings.iter().all(|w| !w.contains("still growing")),
        "no pass-cap growth warning: {:?}",
        r1.warnings
    );
    assert_eq!(
        r1.fetched_heights,
        fp_heights(KILL_AT),
        "each outrun false positive fetched once"
    );
}
