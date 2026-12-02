//! P6-F012 acceptance (finding 012): the header prune stays done in the
//! same process — the cover follows the wallet, and a steady pump round
//! whose header pass re-resolves the side's PERSISTENT cover target must
//! not re-fetch what the post-scan prune just dropped.
//!
//! The scripted [`CoverPruneSide`] below stands in for the production
//! live side (the extension mechanism itself is covered by
//! `crates/rl-spv/tests/header_backfill.rs`; here only its outcome is
//! observed):
//!
//! - it owns a REAL `headers.dat` store in Core's chain directory and
//!   implements `covers` exactly as [`rl_spv::live::LiveNet`] does (a
//!   height is covered iff it sits in `[base, base + len)`);
//! - it mirrors the live side's persistent cover target (`LiveNet`'s
//!   `cover_from` atomic — set by [`SpvSide::cover_from`], consumed on
//!   EVERY header pass, never cleared): each header pass — the startup
//!   [`SpvSide::headers`] pass and the steady [`SpvSide::pump`] pass —
//!   resolves the target to the newest checkpoint at or below it
//!   (`LiveNet::base_at`) and extends the store down when its base
//!   sits above (a byte-counted fetch + the tail swap);
//! - it mirrors [`rl_spv::live::LiveNet::prune_headers`] after a
//!   completed scan: the keep floor is min(newest checkpoint at or
//!   below the tip − the DGW window, the wallet's lowest confirming
//!   block, the lowest ChainLock pin); the headers below it are the
//!   dropped tail.
//!
//! Two scenarios (mainnet, no network):
//!
//! 1. **Restore → prune → two more rounds: nothing below the keep
//!    floor is fetched again.** A wallet restored with birthday
//!    2026-06-15 (its cover: checkpoint 1,360,000, the newest at or
//!    below B − 1 day) scans on a store based at 1,480,000: the header
//!    pass fetches the 100k headers down to the cover, the scan books a
//!    coin at 1,400,000 and completes, the prune drops the 40k headers
//!    below the keep floor (the coin pins the floor at 1,400,000), and
//!    the resume point lands at the tip. The next two pump rounds —
//!    each running a header pass — must not fetch a single header: the
//!    runtime refreshes the cover to the wallet's current need
//!    (`scanned_height + 1`, past the tip) before the pass, so the
//!    resolved base sits at or above the store's base. Before P6-F012
//!    the target stayed at the pre-prune deep cover and the first round
//!    re-fetched the 40k pruned headers (the finding's 1.35 M at
//!    mainnet scale).
//! 2. **A later deeper birthday still extends down.** After the same
//!    restore + prune, the wallet's need deepens (a later restore with
//!    a deeper birthday: its cover is 1,352,257 — the newest checkpoint
//!    at or below B − 1 day — and no resume point yet). The next pump
//!    round must refresh the cover to the deeper target and extend the
//!    store down to it — the fix must not freeze the cover at whatever
//!    it was last asked for (the unfixed runtime would re-fetch back to
//!    the stale 1,360,000 instead of reaching 1,352,257).
//!
//! No network: the side is fully scripted and the stores are built
//! locally from synthetic headers.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::{
    Core, CoreConfig, HistoryQuery, RestoreSource, RestoreWallet, SecretString, SyncPhase,
};
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide, spv_pump,
};
use rl_core::{Address, Chain, set_spv_side, spv_startup};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::{checkpoint_at_or_below, shared_store::SharedStore};
use rl_spv::store::prune::PRUNE_WINDOW;
use rl_spv::store::{RECORD_SIZE, Store};
use rusqlite::params;

/// The embedded mainnet checkpoint heights (`checkpoints_mainnet.json`,
/// 154 rows) — the table the live side's `base_at` resolves a cover
/// against.
const CP_HEIGHTS: &[u64] = &[
    0, 5145, 10000, 20000, 30000, 35000, 40000, 50000, 60000, 61900, 70000, 80000, 90000, 100000,
    110000, 120000, 130000, 140000, 150000, 160000, 170000, 180000, 190000, 200000, 210000, 220000,
    230000, 240000, 250000, 260000, 270000, 280000, 290000, 300000, 310000, 320000, 330000, 340000,
    350000, 360000, 370000, 380000, 390000, 394273, 400000, 410000, 420000, 430000, 440000, 450000,
    460000, 470000, 480000, 490000, 500000, 510000, 520000, 530000, 540000, 550000, 560000, 570000,
    580000, 590000, 600000, 610000, 620000, 630000, 640000, 650000, 660000, 670000, 680000, 690000,
    700000, 710000, 720000, 730000, 740000, 750000, 760000, 770000, 780000, 790000, 800000, 810000,
    820000, 830000, 840000, 850000, 860000, 870000, 880000, 890000, 900000, 910000, 920000, 930000,
    940000, 950000, 960000, 970000, 980000, 990000, 1000000, 1010000, 1020000, 1030000, 1040000,
    1050000, 1060000, 1070000, 1080000, 1090000, 1100000, 1110000, 1120000, 1130000, 1140000,
    1150000, 1160000, 1170000, 1180000, 1190000, 1200000, 1210000, 1220000, 1230000, 1240000,
    1250000, 1260000, 1270000, 1280000, 1290000, 1300000, 1310000, 1320000, 1330000, 1340000,
    1350000, 1352257, 1360000, 1370000, 1380000, 1390000, 1400000, 1410000, 1420000, 1430000,
    1440000, 1450000, 1460000, 1470000, 1480000,
];

/// `LiveNet::base_at` (Fable 016, cover form): the newest checkpoint at
/// or below `cover`.
fn base_at(cover: u64) -> u64 {
    CP_HEIGHTS
        .iter()
        .copied()
        .filter(|&h| h <= cover)
        .max()
        .unwrap_or(0)
}

/// The DEEP cover's checkpoint (row @ 1,779,917,349): the newest
/// checkpoint at or below [`DEEP_BIRTHDAY`] − 1 day.
const DEEP: u64 = 1_352_257;
/// The restore's cover: the newest embedded checkpoint at or below
/// [`BIRTHDAY`] − 1 day (checkpoints 1,360,000 @ 1,780,865,996 and
/// 1,370,000 @ 1,782,089,549 straddle the cutoff).
const COVER: u64 = 1_360_000;
/// The synthetic chain's tip (and the scripted side's tip).
const TIP: u64 = 1_480_100;
/// The OLD store's base — the newest embedded checkpoint (1,480,000 @
/// 1,795,563,843): a machine that has never held a store older than
/// that.
const OLD_BASE: u64 = 1_480_000;
/// The coin's mined height: a mainnet checkpoint row that pins the
/// prune's keep floor (the wallet's lowest confirming block) below the
/// store's old base.
const COIN_HEIGHT: u64 = 1_400_000;
/// 1 RTM, like the sibling tests' payments.
const COIN_SATS: u64 = 100_000_000;
/// The restore's birthday: 2026-06-15T00:00:00Z (checked against `date -u`).
const BIRTHDAY: i64 = 1_781_481_600;
/// The later, deeper birthday: 2026-05-30T13:13:20Z — its cover is
/// [`DEEP`] (the newest checkpoint at or below B − 1 day; 1,360,000
/// straddles the cutoff above it).
const DEEP_BIRTHDAY: i64 = 1_780_100_000;
/// The synthetic chain's time at height [`DEEP`] (60 s per block,
/// monotone — the birthday binary search needs monotone header times).
/// Chosen so BOTH birthdays resolve inside the stored range.
const T0: u64 = 1_779_000_000;
/// A BIP39 test vector (closed lane: tests use only BIP39 vectors).
const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon \
                        abandon abandon abandon abandon abandon about";

/// The synthetic chain's header time at height `h` (monotone, 60 s
/// blocks). Heights below the synthesized range (`h < DEEP`) saturate
/// at `T0` — they share the first stamped time, keeping the times
/// monotone.
fn time_at(h: u64) -> u32 {
    (T0 + h.saturating_sub(DEEP) * 60) as u32
}

/// One synthetic header at height `h`: distinct nonce + merkle keep the
/// hashes distinct; the prev link is what the store verifies.
fn synth_header(prev: BlockHash, h: u64) -> BlockHeader {
    BlockHeader {
        version: 4,
        prev_block: prev,
        merkle_root: Hash256::of(&h.to_le_bytes()),
        time: time_at(h),
        bits: 0x2000_1fff,
        nonce: (h % 0x100_000_000) as u32,
    }
}

/// The full chain's hashes, indexed by `height − DEEP` (index 0 is the
/// fabricated parent of [`DEEP`]). One generation serves every store so
/// every derived store's tail is byte-identical to the full chain's.
fn full_hashes() -> Vec<BlockHash> {
    let mut v = vec![BlockHash::ZERO];
    for h in DEEP..=TIP {
        let bh = synth_header(v[(h - DEEP) as usize], h);
        v.push(bh.hash());
    }
    v
}

/// The full chain's `headers.dat` bytes covering [`DEEP`]..=[`TIP`]
/// (built once per test; the derived stores are tails of it).
fn build_full_dat(dir: &Path, hashes: &[BlockHash]) -> Vec<u8> {
    let dir = dir.join("full");
    fs::create_dir_all(&dir).unwrap();
    let mut store = Store::open_cold(&dir, DEEP).expect("store opens cold");
    for h in DEEP..=TIP {
        store
            .append(&synth_header(hashes[(h - DEEP) as usize], h))
            .expect("append links");
    }
    store.close().expect("chain flushes");
    fs::read(dir.join("headers.dat")).expect("the full dat is on disk")
}

/// A store based at `base`: a cold open's sqlite meta plus the full
/// chain's tail from `base` (fixed-size records — the real prune's
/// `raw_tail` layout; `base >= DEEP` always holds here).
fn make_store(dir: &Path, base: u64, full_dat: &[u8]) {
    fs::create_dir_all(dir).unwrap();
    let mut store = Store::open_cold(dir, base).expect("store opens cold");
    store.close().expect("cold store flushes");
    let off = ((base - DEEP) * RECORD_SIZE) as usize;
    fs::write(dir.join("headers.dat"), &full_dat[off..]).expect("tail swaps in");
}

/// Fresh temp data dir for this process (never reused across runs).
fn data_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rl-header-prune-cover-{tag}-{ts}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A started mainnet core on `data_dir` (the scripted side replaces the
/// live side — no network is touched).
fn mainnet_core(data_dir: &Path) -> Arc<Core> {
    Arc::new(
        Core::start(CoreConfig {
            data_dir: data_dir.to_path_buf(),
            network: Chain::Mainnet,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        })
        .expect("core starts on a fresh data dir"),
    )
}

/// One Core lifecycle per test, panic-safe: the guard's drop ALWAYS
/// shuts the core down, even if the test panics mid-lifecycle. Dropping
/// the last `Arc<Core>` alone does NOT clear the process slot (there is
/// no crate-public reset — `test_reset` is crate-private), so a skipped
/// `shutdown()` would leave the slot held and every later
/// Core-starting test in this binary would die on "core is already
/// started". The guard owns the runtime too, so the drop can drive the
/// async shutdown from the test thread.
struct CoreGuard {
    rt: Option<Arc<tokio::runtime::Runtime>>,
    core: Option<Arc<Core>>,
}

impl CoreGuard {
    fn new(rt: Arc<tokio::runtime::Runtime>, core: Arc<Core>) -> Self {
        Self {
            rt: Some(rt),
            core: Some(core),
        }
    }

    /// A transient handle for driving the core (drops before the
    /// guard's, keeping the guard's `try_unwrap` exact).
    fn core(&self) -> Arc<Core> {
        self.core
            .as_ref()
            .expect("the guard still owns its core")
            .clone()
    }

    /// The test's single-threaded tokio runtime.
    fn rt(&self) -> Arc<tokio::runtime::Runtime> {
        self.rt
            .as_ref()
            .expect("the guard still owns its runtime")
            .clone()
    }
}

impl Drop for CoreGuard {
    fn drop(&mut self) {
        let (Some(rt), Some(core)) = (self.rt.take(), self.core.take()) else {
            return;
        };
        match Arc::try_unwrap(core) {
            Ok(core) => {
                // Sequential block_on: the guard drops OUTSIDE any
                // block_on frame (assertion panics are plain test code),
                // so shutting the core down here is the same call the
                // happy path makes.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt.block_on(core.shutdown())
                }));
                if let Err(panic) = outcome {
                    eprintln!(
                        "header_prune_cover: shutdown panic while clearing \
                         the process slot: {panic:?}"
                    );
                }
            }
            Err(still_held) => {
                eprintln!(
                    "header_prune_cover: {} handle(s) of the core are still \
                     held — the slot stays held for the next test",
                    Arc::strong_count(&still_held)
                );
            }
        }
    }
}

/// Read one setting from the wallet's db (`data_dir/main/wallets/<name>.sqlite`).
fn wallet_setting(data_dir: &Path, name: &str, key: &str) -> Option<String> {
    let path = data_dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(&path).ok()?;
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Overwrite one setting in the wallet's db (a later restore's state).
fn set_wallet_setting(data_dir: &Path, name: &str, key: &str, value: &str) {
    let path = data_dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("DELETE FROM settings WHERE key = ?1", params![key])
        .unwrap();
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )
    .unwrap();
}

/// Drop one setting from the wallet's db (a fresh restore has no
/// resume point yet).
fn delete_wallet_setting(data_dir: &Path, name: &str, key: &str) {
    let path = data_dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("DELETE FROM settings WHERE key = ?1", params![key])
        .unwrap();
}

/// A synthetic payment paying [`COIN_SATS`] to the P2PKH `payee`; `tag`
/// keeps the prev-out txid distinct.
fn pay_tx(payee: &Hash160, tag: u8) -> RawTx {
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(payee.as_bytes());
    script.extend_from_slice(&[0x88, 0xac]);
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
            value: COIN_SATS,
            script,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// The scripted live side: owns the real `headers.dat` in `chain_dir`,
/// implements `covers` exactly as [`rl_spv::live::LiveNet`] does, and
/// mirrors the live side's two cover behaviours the finding is about:
/// the PERSISTENT cover target (set by [`SpvSide::cover_from`],
/// re-resolved on every header pass — the startup pass AND the steady
/// pump's pass — the live side's atomic is never cleared by a landed
/// extension) and the post-scan prune ([`CoverPruneSide::prune`],
/// [`rl_spv::live::LiveNet::prune_headers`]' keep floor).
struct CoverPruneSide {
    /// The chain directory holding the live `headers.dat`
    /// (`<data>/main`).
    chain_dir: PathBuf,
    /// The full chain's dat bytes (every derived store is a tail of it).
    full_dat: Vec<u8>,
    /// Scratch dir for the derived (tail-cut) stores, keyed by base.
    scratch: PathBuf,
    /// The persistent cover target — the live side's atomic, mirrored:
    /// replaced by every [`SpvSide::cover_from`], consumed (PEEKED, not
    /// taken) by every header pass, and left in place after a landed
    /// extension (a failed or deferred extension leaves it too).
    cover_target: Mutex<Option<u64>>,
    /// Every `cover_from` request, in order (one per header pass the
    /// runtime made).
    cover_requests: Mutex<Vec<u64>>,
    /// Every header-pass down-extension `[start..end)`, in order — the
    /// fetched range (count = the re-download cost the finding is about).
    fetches: Mutex<Vec<(u64, u64)>>,
    /// Every post-scan prune `(old_base, new_base)`, in order.
    prunes: Mutex<Vec<(u64, u64)>>,
    /// The coin to deliver once, if its height is at/after a scan start.
    coin: Option<RawTx>,
    coin_emitted: AtomicBool,
    /// The chain's tip hash (every store shares the same tail, so one
    /// hash serves every round).
    tip_hash: BlockHash,
}

impl CoverPruneSide {
    /// The current store's base (the real file — the same read the
    /// runtime's `store_base()` performs).
    fn store_base(&self) -> u64 {
        SharedStore::for_dir(&self.chain_dir)
            .with_store(|s| s.dat.base_height())
            .unwrap_or(0)
    }

    /// One header pass, as the live side runs it: resolve the
    /// persistent cover target to the newest checkpoint at or below it
    /// (`LiveNet::base_at`), and when the store's base sits ABOVE that,
    /// fetch `[cold..base)` and swap the tail in (P5-FX-016a's
    /// `extend_down` outcome). A target at or above the base — the
    /// post-prune steady state — fetches nothing.
    fn header_pass(&self) {
        let Some(target) = *self.cover_target.lock().unwrap() else {
            return;
        };
        let base = self.store_base();
        // The resolved base must sit below the current one to fetch
        // anything (a target at or above the base — the post-prune
        // steady state — extends nothing).
        let cold = base_at(target);
        if cold >= base {
            return;
        }
        self.swap_to(cold);
        self.fetches.lock().unwrap().push((cold, base));
    }

    /// Swap the live dat in for the tail-based store at `base` (built
    /// once per base: the sqlite meta from a cold open, the dat the
    /// full chain's tail).
    fn swap_to(&self, base: u64) {
        let dir = self.scratch.join(format!("store-{base}"));
        if !dir.join("headers.dat").exists() {
            make_store(&dir, base, &self.full_dat);
        }
        fs::copy(dir.join("headers.dat"), self.chain_dir.join("headers.dat"))
            .expect("extension swaps the dat");
        fs::copy(
            dir.join("chain.sqlite"),
            self.chain_dir.join("chain.sqlite"),
        )
        .expect("extension swaps the sqlite");
    }

    /// P6-A2k's keep floor, as [`rl_spv::live::LiveNet::prune_headers`]
    /// computes it: min(newest checkpoint at or below the tip − the DGW
    /// window, the wallet's lowest confirming block, the lowest
    /// ChainLock pin) — and the headers below it are the dropped tail.
    fn prune(&self, min_wallet_tx: Option<u64>) {
        let base = self.store_base();
        let latest_cp = base_at(TIP);
        let mut floor = latest_cp.saturating_sub(PRUNE_WINDOW);
        if let Some(h) = min_wallet_tx {
            floor = floor.min(h);
        }
        // This side's chainlock pins `tip − 2` (its `chainlock` reply).
        floor = floor.min(TIP - 2);
        if floor > base && floor <= TIP {
            self.swap_to(floor);
            self.prunes.lock().unwrap().push((base, floor));
        }
    }
}

impl SpvSide for CoverPruneSide {
    /// The STARTUP's header pass: the extension point (P5-FX-016a).
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.header_pass();
        Ok(HeaderPhase {
            tip: TIP,
            hash: self.tip_hash,
            pow_verified_through: TIP,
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

    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(tip - 2),
            live: true,
        })
    }

    fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let mut events: Vec<SpvEvent> = Vec::new();
        if let Some(tx) = &self.coin
            && !self.coin_emitted.swap(true, Ordering::SeqCst)
            && COIN_HEIGHT >= start
        {
            events.push({
                let __x162 = tx.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: COIN_HEIGHT,
                    block_hash: Hash256::of(&[9u8; 32]),
                }
            });
        }
        Ok(ScanPhase {
            scanned: TIP,
            events,
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    /// A steady round runs its own header pass (the live side's step 1:
    /// the first round always, plus every round a peer announced a
    /// higher tip) — model the header work HERE so the scripted side is
    /// observed exactly where the live side does it.
    fn pump(&self) -> Vec<SpvEvent> {
        self.header_pass();
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }

    fn cover_from(&self, height: u64) {
        self.cover_target.lock().unwrap().replace(height);
        self.cover_requests.lock().unwrap().push(height);
    }

    fn covers(&self, height: u64) -> bool {
        // As LiveNet::covers: a height is covered iff the dat exists and
        // the height sits in [base, base + len).
        if !self.chain_dir.join("headers.dat").exists() {
            return false;
        }
        SharedStore::for_dir(&self.chain_dir)
            .with_store(|s| {
                let base = s.dat.base_height();
                let count = s.dat.len();
                height >= base && height - base < count
            })
            .unwrap_or(false)
    }

    fn prune_after_scan(&self, min_wallet_tx: Option<u64>) {
        self.prune(min_wallet_tx);
    }
}

// ---------------------------------------------------------------------------
// Scenario 1: restore → prune → two more rounds — no header below the
// keep floor is fetched again (bytes or count).
// ---------------------------------------------------------------------------

#[test]
fn the_prune_stays_done_across_pump_rounds() {
    let lc = lifecycle();
    let core = lc.guard.core();
    let rt = lc.guard.rt();
    let dir = lc.dir.clone();
    let chain_dir = dir.join("main");
    let hashes = full_hashes();
    let full_dat = build_full_dat(&dir, &hashes);
    // The machine's existing store: based at the newest checkpoint, so
    // it covers NOTHING below 1,480,000.
    make_store(&chain_dir, OLD_BASE, &full_dat);

    // A wallet whose earliest activity is 2026-06-15 — older than the
    // store's base (2026-10-27).
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "p6f012-keep".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("restore lands");

    // The coin pays the wallet's first receive address (in the gap
    // window the production watch set derives).
    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let tx = pay_tx(&payee, 7);
    let txid = tx.txid();

    let side = Arc::new(CoverPruneSide {
        chain_dir: chain_dir.clone(),
        full_dat,
        scratch: dir.join("derived"),
        cover_target: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        fetches: Mutex::new(Vec::new()),
        prunes: Mutex::new(Vec::new()),
        coin: Some(tx.clone()),
        coin_emitted: AtomicBool::new(false),
        tip_hash: hashes[(TIP - DEEP) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // One startup: the header pass extends the store down to the
    // birthday's cover (100k headers), the scan books the coin and
    // completes, the prune drops the 40k headers below the keep floor
    // (the coin pins it at 1,400,000), and the resume point lands at
    // the tip.
    spv_startup().expect(
        "startup: the header pass extends the store down and the scan \
         runs from the birthday-resolved height",
    );

    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    assert_eq!(snap.tip_height, TIP as u32);

    // The birthday resolves inside the EXTENDED store's range (the
    // synthetic chain's 60 s scale): start ≥ the cover, the coin at or
    // after it.
    let expected_start = DEEP + (BIRTHDAY as u64 - T0) / 60;
    assert_eq!(expected_start, 1_393_617, "constant drift — recompute");
    assert!(COIN_HEIGHT >= expected_start, "coin in range");

    // The side was told exactly the birthday's cover height, fetched the
    // headers down to it ONCE, and the prune dropped exactly the
    // pre-floor range (old base 1,360,000 → floor 1,400,000).
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![COVER]);
    assert_eq!(*side.fetches.lock().unwrap(), vec![(COVER, OLD_BASE)]);
    assert_eq!(*side.prunes.lock().unwrap(), vec![(COVER, COIN_HEIGHT)]);
    assert_eq!(side.store_base(), COIN_HEIGHT);

    // The coin below the OLD base is booked, and the resume point
    // persisted at the tip (the next sync resumes past it).
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the coin below the old base is booked");
    assert_eq!(row.height, Some(COIN_HEIGHT as u32));
    assert_eq!(
        wallet_setting(&dir, "p6f012-keep", "scanned_height"),
        Some(TIP.to_string())
    );

    // Two more rounds: each runs a header pass (the live side's step 1).
    // The wallet's need is now the resume point (past the tip) — the
    // runtime refreshes the cover to it BEFORE the pass, so the
    // resolved base sits at or above the store's base and NOTHING below
    // the keep floor is fetched again. The fetch ledger stays at the
    // restore's 100k — on the unfixed runtime the first round re-fetched
    // the 40k pruned headers (the stale target resolved back down to
    // 1,360,000, below the pruned base).
    for _ in 0..2 {
        spv_pump().expect("pump round runs");
    }
    assert_eq!(
        *side.cover_requests.lock().unwrap(),
        vec![COVER, TIP + 1, TIP + 1],
        "every pump round refreshes the cover to the wallet's current need"
    );
    assert_eq!(
        *side.fetches.lock().unwrap(),
        vec![(COVER, OLD_BASE)],
        "no header below the keep floor is fetched again"
    );
    assert_eq!(*side.prunes.lock().unwrap(), vec![(COVER, COIN_HEIGHT)]);
    assert_eq!(side.store_base(), COIN_HEIGHT);

    // The guard's drop shuts the core down (last handle: `side` is
    // dropped first — declared after the guard — keeping the
    // try_unwrap exact).
}

/// The scenario scaffolding: a fresh data dir + started core + runtime,
/// owned by a [`CoreGuard`] so a mid-test panic still releases the
/// process slot.
struct Lifecycle {
    dir: PathBuf,
    guard: CoreGuard,
}

/// Build the scaffolding (see [`Lifecycle`]).
fn lifecycle() -> Lifecycle {
    let dir = data_dir("p6f012");
    let core = mainnet_core(&dir);
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("tokio runtime builds"),
    );
    Lifecycle {
        dir,
        guard: CoreGuard::new(rt, core),
    }
}

// ---------------------------------------------------------------------------
// Scenario 2: a later deeper birthday still extends down — the refresh
// must not freeze the cover at whatever it was last asked for.
// ---------------------------------------------------------------------------

#[test]
fn a_later_deeper_birthday_still_extends_down() {
    let lc = lifecycle();
    let guard = &lc.guard;
    let core = guard.core();
    let rt = guard.rt();
    let dir = lc.dir.clone();
    let chain_dir = dir.join("main");
    let hashes = full_hashes();
    let full_dat = build_full_dat(&dir, &hashes);
    make_store(&chain_dir, OLD_BASE, &full_dat);

    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "p6f012-deep".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("restore lands");

    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let tx = pay_tx(&payee, 9);

    let side = Arc::new(CoverPruneSide {
        chain_dir: chain_dir.clone(),
        full_dat,
        scratch: dir.join("derived"),
        cover_target: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        fetches: Mutex::new(Vec::new()),
        prunes: Mutex::new(Vec::new()),
        coin: Some(tx),
        coin_emitted: AtomicBool::new(false),
        tip_hash: hashes[(TIP - DEEP) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // The same restore + prune as scenario 1.
    spv_startup().expect("startup: extend, scan, prune");
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![COVER]);
    assert_eq!(*side.fetches.lock().unwrap(), vec![(COVER, OLD_BASE)]);
    assert_eq!(*side.prunes.lock().unwrap(), vec![(COVER, COIN_HEIGHT)]);
    assert_eq!(side.store_base(), COIN_HEIGHT);
    assert_eq!(
        wallet_setting(&dir, "p6f012-deep", "scanned_height"),
        Some(TIP.to_string())
    );

    // The wallet's need deepens: a later restore with a deeper birthday
    // (its cover is the newest checkpoint at or below B − 1 day:
    // [`DEEP`] = 1,352,257, below both the old store's base and the
    // pre-prune cover) — and nothing is scanned for it yet, so the
    // resume point is gone.
    assert_eq!(
        checkpoint_at_or_below(Chain::Mainnet, (DEEP_BIRTHDAY - 86_400) as u64),
        Some(DEEP),
        "constant drift — recompute the deeper cover"
    );
    set_wallet_setting(&dir, "p6f012-deep", "birthday", &DEEP_BIRTHDAY.to_string());
    delete_wallet_setting(&dir, "p6f012-deep", "scanned_height");

    // The next header pass must extend down to the DEEPER cover — not
    // re-fetch back to the stale pre-prune cover (1,360,000), which is
    // what the unfixed runtime leaves standing.
    spv_pump().expect("pump round runs");
    assert_eq!(
        *side.cover_requests.lock().unwrap(),
        vec![COVER, DEEP],
        "the refresh asks for the deeper birthday's cover"
    );
    assert_eq!(
        *side.fetches.lock().unwrap(),
        vec![(COVER, OLD_BASE), (DEEP, COIN_HEIGHT)],
        "the header pass extends down to the deeper cover"
    );
    assert_eq!(
        side.store_base(),
        DEEP,
        "the store was extended down to the deeper cover"
    );

    // The guard's drop shuts the core down (as in scenario 1).
}
