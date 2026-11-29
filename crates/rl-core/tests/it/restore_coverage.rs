//! P5-FX-016b acceptance (Fable 016, D3): a restore scans from its
//! birthday, and a clamped scan is never "synced".
//!
//! The scripted [`RestoreSide`] below stands in for the production live
//! side: it owns a REAL `headers.dat` store in Core's chain directory,
//! implements `covers` exactly as [`rl_spv::live::LiveNet`] does (a
//! height is covered iff it sits in `[base, base + len)`), and extends
//! the store DOWN on the header pass — swapping in a pre-built
//! lower-based store — when its script allows (the extension mechanism
//! itself is covered by `crates/rl-spv/tests/header_backfill.rs`; here
//! only its outcome is observed). Three scenarios:
//!
//! 1. **A restore on a high-based store extends it and books the coin
//!    below the old base.** A wallet with birthday 2026-06-15 (its
//!    cover: checkpoint 1,360,000, the newest checkpoint at or below
//!    B − 1 day) is restored against a store based at 1,460,000. The
//!    header pass extends the store down; the scan starts at the
//!    birthday-resolved height (1,368,026); a coin mined at 1,400,000 —
//!    below the old base, unreachable before the extension — is booked,
//!    and `scanned_height` lands at the tip.
//! 2. **With the extension made to fail, the wallet never syncs.** The
//!    same restore, but the down-extension aborts: the scan's coverage
//!    gate refuses to start below the store's base, `scanned_height` is
//!    never persisted, `SyncProgress.uncovered_below` carries the base,
//!    the phase stays `Scanning` — the CLI line and the GUI pill's
//!    "incomplete: history below N not scanned yet" state — and retries
//!    keep failing until the store covers the start.
//! 3. **A created wallet's first scan emits no "not scanned" warning.**
//!    `create_wallet` writes `scan_from` from the SAME embedded
//!    checkpoint table the live side resolves its cold store base
//!    against, and — since P6-A2n — a `birthday` (creation time − 2 h,
//!    Core's TIMESTAMP_WINDOW) the first scan starts at. The synthetic
//!    chain's times lag real time by months, so the test pins that
//!    birthday onto the chain's own scale: it resolves exactly at the
//!    store's base (= `scan_from`), the scan is fully covered, and the
//!    live side's "range below … was not scanned" clamp warning is
//!    unreachable.
//!
//! No network: the side is fully scripted and the stores are built
//! locally from synthetic headers.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::{
    Core, CoreConfig, CoreError, CoreWarning, CreateWallet, Event, HistoryQuery, RestoreSource,
    RestoreWallet, SecretString, SendAmount, SendRequest, SyncPhase, TxStatus,
};
use rl_core::broadcast::Broadcaster;
use rl_core::spv::{
    ATTACH_FAILED_WARNING, ClPhase, HeaderPhase, MempoolPhase, PumpRound, PumpScanBatch, ScanPhase,
    SpvError, SpvEvent, SpvSide, spv_own_tracked, spv_pump,
};
use rl_core::{Address, Chain, set_spv_side, spv_startup};
use rl_electrum::scripthash_of_script;
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::merkle::merkle_root;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::{checkpoint_at_or_below, shared_store::SharedStore};
use rl_spv::store::Store;
use serde_json::{Value, json};

use crate::core_guard::CoreOnly;

/// The restore's birthday: 2026-06-15T00:00:00Z (checked against `date -u`).
const BIRTHDAY: i64 = 1_781_481_600;
/// The synthetic chain's time at height [`COVER`] (60 s per block, monotone —
/// the birthday's binary search needs monotone header times).
const T0: u64 = 1_781_000_000;
/// The restore's cover height: the newest embedded checkpoint at or below
/// `BIRTHDAY − 1 day` (checkpoints 1,360,000 @ 2026-06-07 and 1,370,000 @
/// 2026-06-22 straddle the cutoff).
const COVER: u64 = 1_360_000;
/// The OLD store's base — the newest embedded checkpoint (1,460,000 @
/// 2026-10-27): a machine that has never held a store older than that.
const OLD_BASE: u64 = 1_460_000;
/// The synthetic chain's tip (and the scripted side's tip).
const TIP: u64 = 1_460_100;
/// The coin's mined height: below the old base, at/after the
/// birthday-resolved scan start (1,368,026).
const COIN_HEIGHT: u64 = 1_400_000;
/// 1 RTM, like the sibling tests' payments.
const COIN_SATS: u64 = 100_000_000;
/// A BIP39 test vector (closed lane: tests use only BIP39 vectors).
const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon \
                        abandon abandon abandon abandon abandon about";

/// The synthetic chain's header time at `h` (monotone, 60 s blocks).
/// Heights below the synthesized range (`h < COVER`) saturate at `T0` —
/// they share the first stamped time, keeping the times monotone.
fn time_at(h: u64) -> u32 {
    (T0 + h.saturating_sub(COVER) * 60) as u32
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

/// The full chain's hashes, indexed by `height − COVER` (index 0 is the
/// fabricated parent of [`COVER`]). One generation serves every store so
/// the old store's tail (1,460,000..=tip) is byte-identical to the
/// extended store's — the swap keeps the same tip.
fn chain_hashes() -> Vec<BlockHash> {
    let mut v = vec![BlockHash::ZERO];
    for h in COVER..=TIP {
        let bh = synth_header(v[(h - COVER) as usize], h);
        v.push(bh.hash());
    }
    v
}

/// Build a real header store in `dir` covering `from..=TIP` (the base
/// record at `from`; a `base > 0` store is valid — that is exactly what
/// P5-FX-016a extends).
fn build_store(dir: &Path, from: u64, hashes: &[BlockHash]) {
    fs::create_dir_all(dir).unwrap();
    let mut store = Store::open_cold(dir, from).expect("store opens cold");
    for h in from..=TIP {
        let bh = synth_header(hashes[(h - COVER) as usize], h);
        store.append(&bh).expect("append links");
    }
    store.close().expect("chain flushes");
}

/// Fresh temp data dir for this process (never reused across runs).
fn data_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rl-restore-coverage-{tag}-{ts}-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A started mainnet core on `data_dir` (the scripted side replaces the
/// live side — no network is touched).
fn mainnet_core(data_dir: &Path) -> CoreOnly {
    CoreOnly::new(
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

/// Read one setting from the wallet's db (`data_dir/main/wallets/<name>.sqlite`).
fn wallet_setting(data_dir: &Path, name: &str, key: &str) -> Option<String> {
    let path = data_dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(&path).ok()?;
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        rusqlite::params![key],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Overwrite one setting in the wallet's db (P6-A2n re-targeting: the
/// synthetic chain's times lag real time, so the test pins a birthday
/// onto the chain's own time scale).
fn set_wallet_setting(data_dir: &Path, name: &str, key: &str, value: &str) {
    let path = data_dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "DELETE FROM settings WHERE key = ?1",
        rusqlite::params![key],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)",
        rusqlite::params![key, value],
    )
    .unwrap();
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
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
/// implements `covers` as [`rl_spv::live::LiveNet`] does, and — when the
/// script allows (`extend_ok`) — extends the store down on the header
/// pass by swapping in the pre-built `extended` store (P5-FX-016a's
/// `extend_down` outcome: base moves to the newest checkpoint at or
/// below the requested cover). It also emulates the live scan's clamp
/// warning ("range below … was not scanned") — which the coverage gate
/// must render UNREACHABLE: any start below the base that still reaches
/// `scan` records a warning and fails the test.
struct RestoreSide {
    chain_dir: PathBuf,
    /// The pre-built lower-based store to swap in on extension (`None`
    /// for a wallet whose cover already sits at the store's base).
    extended: Option<PathBuf>,
    /// Whether the down-extension succeeds (`false` = scripted failure:
    /// the store is left at its old base).
    extend_ok: Arc<AtomicBool>,
    /// The cover requested before the pending header pass.
    pending_cover: Mutex<Option<u64>>,
    /// Every `cover_from` request, in order (one per header pass).
    cover_requests: Mutex<Vec<u64>>,
    /// Every `scan` start, in order.
    scan_starts: Mutex<Vec<u64>>,
    /// Clamp warnings this side emitted (must stay empty: the gate
    /// refuses uncovered starts before `scan` runs).
    warnings: Mutex<Vec<String>>,
    /// The coin to deliver once `(tx, mined height)`, if its height is
    /// at/after a scan start.
    coin: Option<(RawTx, u64)>,
    coin_emitted: AtomicBool,
    /// P6-X34: the wallet db whose `scanned_height` the steady round's own
    /// scan step resumes from, as the live side's step 2 does (`None`: the
    /// round has no scan step, as before).
    step2_db: Mutex<Option<PathBuf>>,
    /// P6-X93: the watch the runtime handed over (by a scan or
    /// `extend_watch`), as the live side's `last_watch`: its rounds skip
    /// their scan step while it is empty.
    handed: Mutex<WatchSet>,
    /// The chain's tip hash (both stores share the same tail, so one
    /// hash serves every round).
    tip_hash: BlockHash,
}

impl RestoreSide {
    /// The current store's base (the real file — the same read the
    /// runtime's `store_base()` performs).
    fn store_base(&self) -> u64 {
        SharedStore::for_dir(&self.chain_dir)
            .with_store(|s| s.dat.base_height())
            .unwrap_or(0)
    }

    /// The live scan's clamp, verbatim: only a start BELOW the base
    /// warns (and clamps). The coverage gate must keep it unreachable.
    fn live_clamp_warning(&self, start: u64) -> Option<String> {
        let base = self.store_base();
        (start < base).then(|| {
            format!(
                "scan start {start} predates the stored headers (base {base}); \
                 the range below {base} is not cached and was not scanned"
            )
        })
    }

    /// A header pass's downward extension (P5-FX-016a): the startup
    /// pass and — P6-X34 — the steady round's pass both run it, as the
    /// live side does.
    fn header_pass_extension(&self) {
        // The header pass is where the live side extends the store down
        // (P5-FX-016a): when the requested cover resolves below the
        // current base, fetch `[cover..base)` and swap. The script
        // decides whether that lands this round. The pending cover is
        // PEEKED, not taken: the live side's cover is a persistent
        // atomic — a failed or deferred extension leaves it in place for
        // the next background pass (its temp file resumes the fetch),
        // so it is consumed only when the swap actually lands.
        let pending = *self.pending_cover.lock().unwrap();
        if let Some(cover) = pending
            && let Some(dir) = &self.extended
            && cover < self.store_base()
            && self.extend_ok.load(Ordering::SeqCst)
        {
            fs::copy(dir.join("headers.dat"), self.chain_dir.join("headers.dat"))
                .expect("extension swaps the dat");
            fs::copy(
                dir.join("chain.sqlite"),
                self.chain_dir.join("chain.sqlite"),
            )
            .expect("extension swaps the sqlite");
            self.pending_cover.lock().unwrap().take();
        }
    }
}

impl SpvSide for RestoreSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        self.header_pass_extension();
        // Scripted failure: the aborted attempt leaves the store
        // at its old base (its temp file is discarded).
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

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        *self.handed.lock().unwrap() = watch.clone();
        self.scan_starts.lock().unwrap().push(start);
        let mut events: Vec<SpvEvent> = Vec::new();
        if let Some(msg) = self.live_clamp_warning(start) {
            self.warnings.lock().unwrap().push(msg.clone());
            events.push(SpvEvent::ScanWarning { message: msg });
        }
        // The scan reads only what the store holds: a start below the
        // base is raised to it (the pre-P6-X34 live clamp), so a coin
        // below the base is NOT delivered — and never will be, since the
        // call still reports the tip as scanned.
        let from = start.max(self.store_base());
        if let Some((tx, height)) = &self.coin
            && *height >= from
            && !self.coin_emitted.swap(true, Ordering::SeqCst)
        {
            events.push(SpvEvent::ScanTx {
                tx: tx.clone(),
                height: *height,
                block_hash: Hash256::of(&[9u8; 32]),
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

    fn pump(&self) -> Vec<SpvEvent> {
        // P6-X34: the steady round runs a header pass while a downward
        // extension is pending (`LiveNet::extension_pending`).
        self.header_pass_extension();
        Vec::new()
    }

    fn pump_round(&self) -> PumpRound {
        // Step 1, then the live side's step 2: scan from the stored resume
        // point, unless it sits below the store's base (the live side does
        // not ask for such a range) or past the tip.
        let head = self.pump();
        let mut scan = Vec::new();
        let db = self.step2_db.lock().unwrap().clone();
        let resume = db.and_then(|path| {
            let conn = rusqlite::Connection::open(&path).ok()?;
            conn.query_row(
                "SELECT value FROM settings WHERE key = 'scanned_height'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()?
            .parse::<u64>()
            .ok()
        });
        let watch = self.handed.lock().unwrap().clone();
        if let Some(scanned) = resume
            && !watch.is_empty()
            && scanned < TIP
            && scanned + 1 >= self.store_base()
        {
            let ph = self
                .scan(&watch, scanned + 1)
                .expect("the scripted scan never fails");
            scan.push(PumpScanBatch {
                events: ph.events,
                resume: ph.scanned,
                scanned: ph.scanned,
                withheld: Vec::new(),
            });
        }
        PumpRound {
            head,
            scan,
            tail: Vec::new(),
            mempool_skipped: false,
        }
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        *self.handed.lock().unwrap() = watch.clone();
        Ok(())
    }

    fn cover_from(&self, height: u64) {
        *self.pending_cover.lock().unwrap() = Some(height);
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
}

// ---------------------------------------------------------------------------
// Scenario 1: a restore on a store based above its birthday extends the
// store down and books the coin below the old base.
// ---------------------------------------------------------------------------

#[test]
fn restore_extends_a_high_based_store_and_books_the_coin_below_the_old_base() {
    let dir = data_dir("extend");
    let chain_dir = dir.join("main");
    let hashes = chain_hashes();
    // The machine's existing store: based at the newest checkpoint, so it
    // covers NOTHING below 1,460,000.
    build_store(&chain_dir, OLD_BASE, &hashes);
    // What the down-extension produces (checkpoint 1,360,000 ..= tip),
    // sharing the old store's tail byte-for-byte.
    let extended = dir.join("extended");
    build_store(&extended, COVER, &hashes);

    let core = mainnet_core(&dir);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");

    // A wallet whose earliest activity is 2026-06-15 — older than the
    // store's base (2026-10-27).
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "restore-1".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("restore lands");

    // Pre-scan state: the birthday is written, the restore's scan_from is
    // full history (1), and nothing has been scanned yet.
    assert_eq!(
        wallet_setting(&dir, "restore-1", "birthday"),
        Some(BIRTHDAY.to_string())
    );
    assert_eq!(
        wallet_setting(&dir, "restore-1", "scan_from"),
        Some("1".to_string())
    );
    assert_eq!(wallet_setting(&dir, "restore-1", "scanned_height"), None);

    // The coin pays the wallet's first receive address (in the gap window
    // the production watch set derives).
    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let tx = pay_tx(&payee, 7);
    let txid = tx.txid();

    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: Some(extended),
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: Some((tx.clone(), COIN_HEIGHT)),
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // One startup: the header pass extends the store down to the
    // birthday's cover, the coverage gate then admits the
    // birthday-resolved start, and the scan books the coin.
    spv_startup().expect(
        "startup: the header pass extends the store down and the scan \
         runs from the birthday-resolved height",
    );

    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    assert_eq!(snap.tip_height, TIP as u32);

    // The side was told exactly the birthday's cover height (the newest
    // checkpoint at or below B − 1 day), extended the store, and scanned
    // from the store's birthday-resolved height — not from the old base.
    let expected_start = COVER + (BIRTHDAY as u64 - T0) / 60;
    assert_eq!(expected_start, 1_368_026, "constant drift — recompute");
    assert!(
        (expected_start..=TIP).contains(&COIN_HEIGHT),
        "coin in range"
    );
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![COVER]);
    // The scan starts at the birthday-resolved height — and, when the
    // coin marks an address paid, the watch window grows, the resume
    // point rolls back to the same start, and the pass repeats once to
    // confirm the wider window (the normal growth rescan; the final
    // resume still lands at the tip).
    let starts = side.scan_starts.lock().unwrap();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == expected_start),
        "every scan pass starts at the birthday height, got {starts:?}"
    );
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "the live clamp must be unreachable behind the coverage gate"
    );

    // The coin below the OLD base is booked, and the resume point
    // persisted at the tip (the next sync resumes past it).
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the coin below the old base is booked");
    assert_eq!(row.height, Some(COIN_HEIGHT as u32));
    assert_eq!(row.net_sats, COIN_SATS as i64);
    assert_eq!(
        wallet_setting(&dir, "restore-1", "scanned_height"),
        Some(TIP.to_string())
    );

    // Last handle in: consume it for the async shutdown.
    core.stop();
}

// ---------------------------------------------------------------------------
// Scenario 2: with the extension made to fail, the wallet never syncs —
// uncovered_below stands, scanned_height is never persisted, and nothing
// reports synced (the CLI/GUI "incomplete" state).
// ---------------------------------------------------------------------------

#[test]
fn a_failing_extension_never_reports_synced_and_persists_nothing() {
    let dir = data_dir("fail");
    let chain_dir = dir.join("main");
    let hashes = chain_hashes();
    build_store(&chain_dir, OLD_BASE, &hashes);
    let extended = dir.join("extended");
    build_store(&extended, COVER, &hashes);

    let core = mainnet_core(&dir);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "restore-2".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("restore lands");

    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: Some(extended),
        // The scripted failure: the down-extension aborts every round,
        // so the store stays based at 1,460,000.
        extend_ok: Arc::new(AtomicBool::new(false)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: None,
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // Round 1: the header pass tries (and fails) the extension; the
    // coverage gate then refuses the birthday-resolved start — the
    // startup fails, the store base is surfaced, nothing is persisted.
    let err = spv_startup().expect_err("an uncovered start fails the startup");
    assert!(
        err.to_string().contains("below the stored headers"),
        "typed refusal, got: {err}"
    );

    let snap = core.snapshot();
    assert_ne!(
        snap.sync.phase,
        SyncPhase::SteadyState,
        "nothing reports synced while the range is uncovered: {snap:?}"
    );
    assert_eq!(snap.sync.uncovered_below, Some(OLD_BASE), "{snap:?}");

    // The driver's shape: it retries, and a failed required phase
    // resumes FROM THERE — the gate refuses the same uncovered start
    // again while the store stays uncovered.
    let err2 = spv_startup().expect_err("the retry fails while the extension cannot land");
    assert!(
        err2.to_string().contains("below the stored headers"),
        "typed refusal on retry, got: {err2}"
    );

    let snap = core.snapshot();
    assert_ne!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, Some(OLD_BASE), "{snap:?}");
    // The CLI's synced verdict (SteadyState AND no uncovered range) is
    // false on every axis.
    assert!(
        !(snap.sync.phase == SyncPhase::SteadyState && snap.sync.uncovered_below.is_none()),
        "the incomplete window must never read as synced"
    );

    // No scan ever ran below coverage — so no clamp warning, no booked
    // rows, and NO `scanned_height` persistence (a clamped scan must not
    // advance the resume point past ground it never saw).
    assert!(
        side.scan_starts.lock().unwrap().is_empty(),
        "the scan must not run below the store's base"
    );
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "the live clamp must be unreachable behind the coverage gate"
    );
    assert_eq!(
        wallet_setting(&dir, "restore-2", "scanned_height"),
        None,
        "a refused scan must not persist scanned_height"
    );
    // The side was told the birthday's cover height before the first
    // header pass. (A required phase retries FROM THERE, so the runtime
    // does not re-emit the cover on retry: in production the LIVE side
    // re-attempts the extension in its own background header passes —
    // the gate then admits the scan once the store covers the start.)
    assert_eq!(side.cover_requests.lock().unwrap().first(), Some(&COVER));

    core.stop();
}

// ---------------------------------------------------------------------------
// Scenario 3: a created wallet's first scan emits no "not scanned"
// warning — create_wallet writes scan_from from the same checkpoint
// table the live side resolves its cold store base against.
// ---------------------------------------------------------------------------

#[test]
fn a_created_wallets_first_scan_is_fully_covered() {
    let dir = data_dir("created");
    let chain_dir = dir.join("main");
    // The live side's cold store base for this wallet: the newest table
    // checkpoint older than a day (the same rule create_wallet applies).
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let base = checkpoint_at_or_below(Chain::Mainnet, now.saturating_sub(86_400))
        .expect("the embedded mainnet table loads");
    assert!(
        (COVER..=TIP).contains(&base),
        "the synthetic chain covers the current table base ({base})",
    );
    let hashes = chain_hashes();
    build_store(&chain_dir, base, &hashes);

    let core = mainnet_core(&dir);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    let t0 = now_secs();
    rt.block_on(core.create_wallet(CreateWallet {
        name: "created-1".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    }))
    .expect("create lands");
    let t1 = now_secs();

    // The contract (card item 3): `scan_from` comes from the SAME
    // checkpoint table the live side resolves its cold base against —
    // not from `Params::newest_checkpoint_height`.
    let scan_from = wallet_setting(&dir, "created-1", "scan_from")
        .and_then(|s| s.parse::<u64>().ok())
        .expect("create_wallet writes scan_from");
    let expect_from =
        checkpoint_at_or_below(Chain::Mainnet, now.saturating_sub(86_400)).expect("table");
    assert_eq!(
        scan_from, expect_from,
        "a created wallet's base must equal the live side's cold base"
    );
    // P6-A2n: create also persists the wallet's birthday — the
    // creation time minus two hours (Core's TIMESTAMP_WINDOW) — so the
    // first scan starts at its birthday, not at `scan_from`.
    let birth = wallet_setting(&dir, "created-1", "birthday")
        .and_then(|s| s.parse::<u64>().ok())
        .expect("create_wallet writes a birthday");
    assert!(
        birth >= t0.saturating_sub(7_200) && birth <= t1.saturating_sub(7_200),
        "the created wallet's birthday is its creation time − 2 h \
         (stored {birth}, created in [{t0}, {t1}])"
    );
    // The synthetic chain's times lag real time by months, so that
    // birthday would resolve past the synthetic tip. Pin it onto the
    // chain's own time scale — the stamp the store's base header
    // carries — so the birthday path resolves exactly where the
    // pre-P6-A2n `scan_from` did.
    let pinned = time_at(scan_from);
    set_wallet_setting(&dir, "created-1", "birthday", &pinned.to_string());

    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        // Nothing to extend: the cover (= scan_from) already sits at the
        // store's base, so the cold store IS the covered store.
        extended: None,
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: None,
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // The wallet's first receive address sits in the gap window, so the
    // watch set is non-empty and the scan actually runs.
    let _payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };

    spv_startup().expect(
        "startup: the created wallet's scan start sits at the store's \
         base, so the coverage gate admits it",
    );

    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");

    // The scan started EXACTLY at the store's base — the live side's
    // "range below … was not scanned" clamp (start < base) is
    // unreachable, so a fresh create no longer warns on its first scan.
    assert_eq!(*side.scan_starts.lock().unwrap(), [scan_from]);
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "a created wallet's first scan must emit no 'not scanned' warning: {:?}",
        side.warnings.lock().unwrap()
    );
    // The header pass's cover follows the birthday's priority (P6-A2n):
    // the newest checkpoint at or below pinned − 1 day. In production
    // the −2 h margin cannot cross a day-old checkpoint row, so this is
    // the same table row `scan_from` came from.
    let cover_expect =
        checkpoint_at_or_below(Chain::Mainnet, u64::from(pinned).saturating_sub(86_400))
            .expect("the embedded mainnet table loads");
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![cover_expect]);
    assert_eq!(
        wallet_setting(&dir, "created-1", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

/// P6-AS7 (A7 review C6): tokens sent to an address that was never paid
/// plain RTM. Its row is written from the asset script, so the scan records
/// them (before, only a plain P2PKH output marked its payee).
#[test]
fn tokens_on_a_never_paid_address_are_recorded() {
    use rl_core::spv::{RuntimeWatch, WalletWatch};
    use rl_primitives::script::Script;
    use rl_primitives::tx::AssetTransfer;

    let dir = data_dir("tokens");
    let chain_dir = dir.join("main");
    let hashes = chain_hashes();
    build_store(&chain_dir, COVER, &hashes);
    let core = mainnet_core(&dir);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.create_wallet(CreateWallet {
        name: "tokens-1".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    }))
    .expect("create lands");
    set_wallet_setting(
        &dir,
        "tokens-1",
        "birthday",
        &time_at(COIN_HEIGHT).to_string(),
    );
    let first = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let payee = RuntimeWatch
        .watch()
        .unwrap()
        .hash160s
        .into_iter()
        .find(|h| *h != first)
        .expect("a look-ahead address");
    let transfer = AssetTransfer {
        asset_id: "ab".repeat(32),
        is_unique: false,
        unique_id: None,
        amount: 5,
    };
    let mut tx = pay_tx(&payee, 7);
    tx.outputs[0] = TxOut {
        value: 0,
        script: Script::p2pkh_asset_transfer(payee, &transfer)
            .expect("an asset script")
            .as_bytes()
            .to_vec(),
    };
    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: None,
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: Some((tx.clone(), TIP - 50)),
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");
    spv_startup().expect("startup");

    let path = dir.join("main").join("wallets").join("tokens-1.sqlite");
    let held: (String, Option<String>) = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT address, asset_id FROM utxos WHERE txid = ?1 AND vout = 0",
            [tx.txid().as_bytes().to_vec()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("the token coin is recorded");
    assert_eq!(
        held,
        (
            Address::p2pkh(payee).display(&rl_core::Params::MAINNET),
            Some("ab".repeat(32))
        )
    );
    core.stop();
}

// ---------------------------------------------------------------------------
// Scenarios 4–6 (P5-FX-016e, RESTORE-R F1): a fresh full-history restore
// (no birthday → scan_from = 1) with Electrum on. Before the fix the
// header pass asked for the 016b cover (genesis) and the coverage gate
// then refused the uncovered start until the ~117 MB of P2P headers from
// genesis landed. Now the fast restore runs BEFORE the gate and asks for
// the new-wallet base only — the old history is proven against the
// stored headers / checkpoint roots, so no P2P headers from genesis are
// ever fetched when the exchange succeeds.
// ---------------------------------------------------------------------------

/// The Electrum scenarios' coin height: inside the fresh store's range
/// (at/above the new-wallet base) and below the tip — proven against
/// the stored header, not the checkpoint anchor.
const COIN_H2: u64 = TIP - 50;

/// A filler payment for the woven coin block: pays a hash160 that can
/// never sit in the BIP39-derived watch window, so it is never booked.
fn filler_tx() -> RawTx {
    pay_tx(&Hash160::of(&[0xEEu8; 20]), 0xEE)
}

/// A hash-consistent chain `from..=TIP` that follows the canonical
/// synthetic chain, EXCEPT the coin block: at `coin_h` the block holds
/// `[filler, coin]` (the coin at pos 1), so its merkle root is the real
/// Merkle of those two txids and the fake server's single-sibling branch
/// folds to it. Every earlier header is byte-identical to the canonical
/// one; every later one re-links its prev to the woven hashes.
fn weave_headers(from: u64, coin: &RawTx, coin_h: u64, hashes: &[BlockHash]) -> Vec<BlockHeader> {
    let filler = filler_tx();
    let leaves = [filler.txid(), coin.txid()];
    let mut v = Vec::with_capacity((TIP - from + 1) as usize);
    let mut prev = hashes[(from - COVER) as usize];
    for h in from..=TIP {
        let bh = if h == coin_h {
            BlockHeader {
                version: 4,
                prev_block: prev,
                merkle_root: merkle_root(&leaves),
                time: time_at(h),
                bits: 0x2000_1fff,
                nonce: (h % 0x100_000_000) as u32,
            }
        } else {
            synth_header(prev, h)
        };
        prev = bh.hash();
        v.push(bh);
    }
    v
}

/// Build a real header store in `dir` from the given headers (the base
/// record is `headers.first()`).
fn build_weave_store(dir: &Path, from: u64, headers: &[BlockHeader]) {
    fs::create_dir_all(dir).unwrap();
    let mut store = Store::open_cold(dir, from).expect("store opens cold");
    for bh in headers {
        store.append(bh).expect("append links");
    }
    store.close().expect("chain flushes");
}

/// The down-extension's outcome for a genesis cover, as far as the
/// runtime's gate arithmetic sees it (P5-FX-016a): the store's base
/// moves to 0. The real chain's full 1.46M-record tail is not needed
/// here — the scripted scan never reads the dat, the gate only asks
/// `covers(0)` (base ≤ 0 < len), and every dat reader degrades
/// gracefully when the store has not reached the tip — so a short
/// genesis-based tail stands in for it (the ~1.46M-header build costs
/// minutes in debug).
fn build_genesis_store(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let mut store = Store::open_cold(dir, 0).expect("store opens cold");
    let mut prev = BlockHash::ZERO;
    for h in 0..21u64 {
        let bh = synth_header(prev, h);
        prev = bh.hash();
        store.append(&bh).expect("append links");
    }
    store.close().expect("chain flushes");
}

/// A started mainnet core with Electrum on, pointed at `server`.
fn core_with_electrum(data_dir: &Path, server: &str) -> CoreOnly {
    CoreOnly::new(
        Core::start(CoreConfig {
            data_dir: data_dir.to_path_buf(),
            network: Chain::Mainnet,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: true,
            electrum_servers: vec![server.to_string()],
            paranoid: false,
        })
        .expect("core starts on a fresh data dir"),
    )
}

/// `pair(left, right)` as `rl-primitives` computes it: `sha256d(l ‖ r)`.
fn pair_pub(left: &Hash256, right: &Hash256) -> Hash256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(left.as_bytes());
    buf[32..].copy_from_slice(right.as_bytes());
    Hash256::of(&buf)
}

/// Fold a branch from its leaf with the same rule `rl-primitives` applies
/// (bit i of pos: 1 → sibling left, 0 → sibling right).
fn fold_branch(leaf: &Hash256, pos: u64, branch: &[Hash256]) -> Hash256 {
    let mut cur = *leaf;
    for (i, sib) in branch.iter().enumerate() {
        cur = if ((pos >> i) & 1) == 1 {
            pair_pub(sib, &cur)
        } else {
            pair_pub(&cur, sib)
        };
    }
    cur
}

/// Hex-encode wire bytes (the header/tx encoders produce display order
/// for hashes; the fakes serve exactly what the client expects).
fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// The 160-hex encoding of a header (what the live Raptoreum ElectrumX
/// `headers.subscribe` status carries — the client hashes it).
fn header_hex(h: &BlockHeader) -> String {
    let mut e = Encoder::new();
    h.encode(&mut e).unwrap();
    hex_encode(&e.finish())
}

/// The raw transaction bytes, hex.
fn tx_raw_hex(tx: &RawTx) -> String {
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    hex_encode(&e.finish())
}

/// The Electrum scripthash of the P2PKH script for `h` (display hex) —
/// exactly the string the client sends.
fn sh_of(h: &Hash160) -> String {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    scripthash_of_script(&s).to_display_hex()
}

/// The rows one fake server serves. Keys are display-hex ids.
#[derive(Default)]
struct Tables {
    /// `scripthash → [(txid, height)]`.
    histories: BTreeMap<String, Vec<(String, i64)>>,
    /// `txid → raw tx hex` (served by `transaction.get`).
    raw: BTreeMap<String, String>,
    /// `txid → (block_height, pos, branch display-hexes)` (served by
    /// `transaction.get_merkle`).
    merkle: BTreeMap<String, (u64, u64, Vec<String>)>,
}

/// The fake's served state (mutated between rounds under the mutex).
#[derive(Default)]
struct FakeState {
    /// The tip `blockchain.headers.subscribe` reports (height + the
    /// header the server claims there, 160 hex; the client hashes it).
    server_tip: u64,
    server_tip_header_hex: String,
    tables: Tables,
}

/// The Electrum tables for one woven coin at `coin_h` (pos 1 behind the
/// filler): history row, raw bytes, and the single-sibling branch — with
/// a self-check that the branch folds to the woven block's stored merkle
/// root before it is served.
fn tables_for_coin(
    coin: &RawTx,
    payee: &Hash160,
    coin_h: u64,
    headers: &[BlockHeader],
    from: u64,
) -> Tables {
    let txid = coin.txid();
    let sib = filler_tx().txid();
    let stored = headers[(coin_h - from) as usize].merkle_root;
    assert_eq!(
        fold_branch(&txid, 1, &[sib]),
        stored,
        "the served branch must fold to block {coin_h}'s stored merkle root"
    );
    let disp = txid.to_display_hex();
    let mut t = Tables::default();
    t.histories
        .insert(sh_of(payee), vec![(disp.clone(), coin_h as i64)]);
    t.raw.insert(disp.clone(), tx_raw_hex(coin));
    t.merkle
        .insert(disp, (coin_h, 1, vec![sib.to_display_hex()]));
    t
}

/// A single-connection fake ElectrumX over loopback TCP (JSON line per
/// call, ported from `fast_restore.rs`). The state sits behind a mutex
/// so the test can fill the tables AFTER the core is started (the
/// exchange only happens at `spv_startup`).
struct FakeElectrum {
    server: String,
    state: Arc<Mutex<FakeState>>,
    calls: Arc<Mutex<Vec<String>>>,
    _thread: JoinHandle<()>,
}

impl FakeElectrum {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let st = state.clone();
        let log = calls.clone();
        let thread = thread::Builder::new()
            .name("fake-electrum-rc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        break;
                    };
                    serve_conn(stream, &st, &log);
                }
            })
            .unwrap();
        Self {
            server: format!("127.0.0.1:{port}"),
            state,
            calls,
            _thread: thread,
        }
    }

    /// Every method the client called, `"<method> <first param>"`.
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Whether the client asked for no scripthash history at all (the
    /// tip check refuses before the first history burst).
    fn history_requests_empty(&self) -> bool {
        !self
            .calls()
            .iter()
            .any(|c| c.starts_with("blockchain.scripthash.get_history"))
    }
}

fn serve_conn(stream: TcpStream, state: &Mutex<FakeState>, log: &Mutex<Vec<String>>) {
    let reader = stream.try_clone().unwrap();
    let mut writer = stream;
    let mut lines = std::io::BufReader::new(reader).lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let first = req
            .get("params")
            .and_then(|p| p.get(0))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        log.lock().unwrap().push(format!("{method} {first}"));
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let st = state.lock().unwrap();
        let mut obj = json!({ "id": id });
        match respond(&method, &req, &st) {
            Ok(result) => obj["result"] = result,
            Err((code, msg)) => obj["error"] = json!({ "code": code, "message": msg }),
        }
        drop(st);
        let mut out = serde_json::to_string(&obj).unwrap();
        out.push('\n');
        if writer.write_all(out.as_bytes()).is_err() {
            break;
        }
        let _ = writer.flush();
    }
}

/// The fake's answer to one method (the live Raptoreum ElectrumX wire
/// forms, ported from `fast_restore.rs`).
fn respond(method: &str, req: &Value, state: &FakeState) -> Result<Value, (i64, String)> {
    let first = req
        .get("params")
        .and_then(|p| p.get(0))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(match method {
        "server.version" => Value::String("rl-fake-electrum 1.0".to_string()),
        "blockchain.headers.subscribe" => {
            json!({ "height": state.server_tip, "hex": state.server_tip_header_hex })
        }
        "blockchain.headers.unsubscribe" => Value::Bool(true),
        "blockchain.block.header" => {
            let h = req
                .get("params")
                .and_then(|p| p.get(0))
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            if h == state.server_tip {
                Value::String(state.server_tip_header_hex.clone())
            } else {
                Value::Null
            }
        }
        "blockchain.scripthash.get_history" => {
            let els = state
                .tables
                .histories
                .get(&first)
                .cloned()
                .unwrap_or_default();
            Value::Array(
                els.iter()
                    .map(|(t, h)| json!({ "tx_hash": t, "height": h }))
                    .collect(),
            )
        }
        // The completeness cross-check asks this; with one configured
        // server the runtime keeps the restore with a warning instead.
        "blockchain.scripthash.subscribe" => {
            let els = state
                .tables
                .histories
                .get(&first)
                .cloned()
                .unwrap_or_default();
            if els.is_empty() {
                Value::Null
            } else {
                let status = els
                    .iter()
                    .map(|(t, h)| format!("{t}#{h}"))
                    .collect::<Vec<_>>()
                    .join(",");
                Value::String(status)
            }
        }
        "blockchain.transaction.get_merkle" => match state.tables.merkle.get(&first) {
            Some((bh, pos, br)) => json!({ "block_height": bh, "pos": pos, "merkle": br }),
            None => Value::Null,
        },
        "blockchain.transaction.get" => state
            .tables
            .raw
            .get(&first)
            .cloned()
            .map(Value::String)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    })
}

/// The fresh machine's cold store base: the newest embedded checkpoint
/// at or below `now − 1 day` — what `create_wallet` writes as
/// `scan_from` and what the header pass's down-extension reaches. On
/// the pinned table this is 1,460,000 (the newest row).
fn new_wallet_base() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    checkpoint_at_or_below(Chain::Mainnet, now.saturating_sub(86_400))
        .expect("the embedded mainnet table loads")
}

#[test]
fn fast_restore_proves_the_coin_without_p2p_headers_from_genesis() {
    let dir = data_dir("fast-on");
    let chain_dir = dir.join("main");
    let base = new_wallet_base();
    assert_eq!(
        base, OLD_BASE,
        "constant drift — recompute the scenario heights"
    );
    let hashes = chain_hashes();
    assert!(
        base <= COIN_H2 && COIN_H2 < TIP,
        "coin height in the store's range"
    );

    // The fake starts empty: the exchange only happens at spv_startup,
    // after the tables are filled.
    let fake = FakeElectrum::start();
    let core = core_with_electrum(&dir, &fake.server);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");

    // A FRESH full-history restore: no birthday → scan_from = 1. The
    // machine's cold store sits at the new-wallet base.
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "fast-1".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: None,
    }))
    .expect("restore lands");
    assert_eq!(
        wallet_setting(&dir, "fast-1", "scan_from"),
        Some("1".to_string())
    );
    assert_eq!(wallet_setting(&dir, "fast-1", "scanned_height"), None);

    // The coin pays the wallet's first receive address, woven into the
    // store's own block at COIN_H2 (above the base: proven against the
    // stored header).
    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let coin = pay_tx(&payee, 7);
    let txid = coin.txid();
    let headers = weave_headers(base, &coin, COIN_H2, &hashes);
    build_weave_store(&chain_dir, base, &headers);
    *fake.state.lock().unwrap() = FakeState {
        server_tip: TIP,
        server_tip_header_hex: header_hex(&headers[(TIP - base) as usize]),
        tables: tables_for_coin(&coin, &payee, COIN_H2, &headers, base),
    };

    // The scripted side delivers NOTHING itself — the booked row must
    // come from the proven Electrum history, and no extension exists
    // (the fast restore must not need one).
    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: None,
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: None,
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: headers[(TIP - base) as usize].hash(),
    });
    set_spv_side(side.clone()).expect("spv side wires");

    spv_startup().expect(
        "startup: the fast restore proves the coin against the stored \
         headers without asking for P2P headers from genesis",
    );

    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    assert_eq!(snap.tip_height, TIP as u32);

    // THE FIX: exactly one cover request — the new-wallet base. NOT
    // genesis: the full-history restore must not wait for the P2P
    // headers from genesis before the fast restore is even asked.
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![base]);
    // The P2P scan never ran (the successful fast restore skips the
    // coverage gate and scans nothing below the verified tip)...
    assert!(
        side.scan_starts.lock().unwrap().is_empty(),
        "the P2P scan must not run behind a successful fast restore"
    );
    // ...and the live clamp stayed unreachable.
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "the live clamp must be unreachable behind the coverage gate: {:?}",
        side.warnings.lock().unwrap()
    );

    // The server was actually asked for the payee's history...
    let sh = sh_of(&payee);
    assert!(
        fake.calls()
            .iter()
            .any(|c| c == &format!("blockchain.scripthash.get_history {sh}")),
        "the fast restore must ask the server for the payee's history"
    );
    // ...and the proven tx is booked exactly as a P2P scan would book it.
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the proven coin is booked");
    assert_eq!(row.height, Some(COIN_H2 as u32));
    assert_eq!(row.net_sats, COIN_SATS as i64);
    // The resume point is the verified tip.
    assert_eq!(
        wallet_setting(&dir, "fast-1", "scanned_height"),
        Some(TIP.to_string())
    );
    // P6-X93: the side was handed the wallet's watch (it was asked for no
    // scan, so nothing else hands it over): the window and the booked coin.
    let handed = side.handed.lock().unwrap().clone();
    assert!(handed.hash160s.contains(&payee), "{handed:?}");
    assert!(
        handed
            .outpoints
            .iter()
            .any(|o| o.txid == txid && o.vout == 0),
        "{handed:?}"
    );

    core.stop();
}

/// P6-X93 (X85 review P1, X77 fix check F1): a server one block behind
/// answers the fast restore. The rounds of the SAME session scan the block
/// it did not have: a payment in it is booked and the marker reaches the
/// tip, with no restart. Before, the side never got the wallet's watch and
/// every round skipped the wallet.
#[test]
fn a_fast_restore_from_a_lagging_server_scans_the_rest_in_the_same_session() {
    let dir = data_dir("fast-lag");
    let chain_dir = dir.join("main");
    let base = new_wallet_base();
    let hashes = chain_hashes();
    let fake = FakeElectrum::start();
    let core = core_with_electrum(&dir, &fake.server);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "fast-lag".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: None,
    }))
    .expect("restore lands");
    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let coin = pay_tx(&payee, 7);
    let headers = weave_headers(base, &coin, COIN_H2, &hashes);
    build_weave_store(&chain_dir, base, &headers);
    *fake.state.lock().unwrap() = FakeState {
        server_tip: TIP - 1,
        server_tip_header_hex: header_hex(&headers[(TIP - 1 - base) as usize]),
        tables: tables_for_coin(&coin, &payee, COIN_H2, &headers, base),
    };
    // The block the server does not have yet pays the wallet again.
    let late = pay_tx(&payee, 8);
    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: None,
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: Some((late.clone(), TIP)),
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(Some(chain_dir.join("wallets").join("fast-lag.sqlite"))),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: headers[(TIP - base) as usize].hash(),
    });
    set_spv_side(side.clone()).expect("spv side wires");

    spv_startup().expect("the lagging server's fast restore lands");
    assert_eq!(
        wallet_setting(&dir, "fast-lag", "scanned_height"),
        Some((TIP - 1).to_string()),
        "the resume point is the server's tip"
    );
    assert!(side.scan_starts.lock().unwrap().is_empty());

    spv_pump().expect("round 1");
    // The block is scanned (and, with a coin booked in it, checked once more
    // for a spend of that coin: P6-X69); nothing below it is.
    let starts = side.scan_starts.lock().unwrap().clone();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == TIP),
        "the round scans the one block the server did not have: {starts:?}"
    );
    assert_eq!(
        wallet_setting(&dir, "fast-lag", "scanned_height"),
        Some(TIP.to_string())
    );
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == late.txid())
        .expect("the late payment is booked in the same session");
    assert_eq!(row.height, Some(TIP as u32));

    core.stop();
}

#[test]
fn a_disagreeing_electrum_falls_back_to_the_p2p_scan_until_covered() {
    let dir = data_dir("disagree");
    let chain_dir = dir.join("main");
    let base = new_wallet_base();
    assert_eq!(
        base, OLD_BASE,
        "constant drift — recompute the scenario heights"
    );
    let hashes = chain_hashes();
    build_store(&chain_dir, base, &hashes);
    // What the live side's background header passes eventually land
    // when the gate keeps refusing: the store extended down to the
    // genesis cover (base 0).
    let recovery = dir.join("recovery");
    build_genesis_store(&recovery);

    let fake = FakeElectrum::start();
    let core = core_with_electrum(&dir, &fake.server);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");

    // Fresh full-history restore (no birthday → scan_from = 1).
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "fast-2".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: None,
    }))
    .expect("restore lands");
    assert_eq!(
        wallet_setting(&dir, "fast-2", "scan_from"),
        Some("1".to_string())
    );

    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let coin = pay_tx(&payee, 7);
    let txid = coin.txid();

    // The DISAGREEING server: its tip header does not hash to ours (the
    // tip check refuses before any history is asked).
    let mut bad_tip = synth_header(hashes[(TIP - 1 - COVER) as usize], TIP);
    bad_tip.nonce += 1;
    *fake.state.lock().unwrap() = FakeState {
        server_tip: TIP,
        server_tip_header_hex: header_hex(&bad_tip),
        tables: Tables::default(),
    };

    // Once the store covers genesis, the P2P fallback books the coin.
    // The down-extension's outcome sits in `extended`: the NEXT header
    // pass that sees the gate's genesis cover pending swaps it in
    // (P5-FX-016a's `extend_down`).
    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: Some(recovery),
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: Some((coin.clone(), COIN_H2)),
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // Round 1: the fast restore is attempted and refused (tip
    // disagreement), and the coverage gate then asks for the full 016b
    // cover (genesis) and refuses the uncovered start.
    let err = spv_startup().expect_err("an uncovered start fails the startup");
    assert!(
        err.to_string().contains("below the stored headers"),
        "typed refusal, got: {err}"
    );
    // The header pass asked for the new-wallet base (NOT genesis); the
    // gate asked for the restore's own cover (genesis) for the P2P
    // fallback.
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![base, 0]);
    let snap = core.snapshot();
    assert_ne!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, Some(base), "{snap:?}");
    assert!(
        side.scan_starts.lock().unwrap().is_empty(),
        "the scan must not run below the store's base"
    );
    // The disagreement surfaced at the tip check — before any history
    // was asked (the exchange owns nothing from the server).
    assert!(
        fake.history_requests_empty(),
        "no history may be served before the tip check passes"
    );
    assert_eq!(
        wallet_setting(&dir, "fast-2", "scanned_height"),
        None,
        "a refused scan must not persist scanned_height"
    );

    // Round 2 (the driver's retry): startup resumes AT the failed scan
    // (the driver's resumable contract — no phase reset), so no header
    // pass runs again in-process; the exchange is NOT re-run (one
    // attempt per process), and the gate keeps refusing while the
    // store stays uncovered, re-asking the full 016b cover (genesis)
    // — which stays PENDING for the side's next header pass.
    let err2 = spv_startup().expect_err("the retry fails while the store stays uncovered");
    assert!(
        err2.to_string().contains("below the stored headers"),
        "typed refusal on retry, got: {err2}"
    );
    // Round 1: header pass asked the new-wallet base, the gate asked
    // genesis. Round 2 (scan-only retry): the gate asked genesis again
    // — the base was never re-asked, so nothing overwrote the pending
    // genesis cover.
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![base, 0, 0]);
    assert!(side.scan_starts.lock().unwrap().is_empty());
    assert!(
        fake.history_requests_empty(),
        "a failed exchange must not be re-run on every retry round"
    );
    assert_eq!(
        wallet_setting(&dir, "fast-2", "scanned_height"),
        None,
        "a refused scan must not persist scanned_height"
    );

    // The extension lands in a BACKGROUND header pass (the live side's
    // periodic passes consume the pending cover and run `extend_down`):
    // the pending genesis cover is exactly what makes it swap the
    // store down — base moves to 0.
    side.headers()
        .expect("the background header pass extends down");
    assert_eq!(side.store_base(), 0, "the extension reached genesis");
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![base, 0, 0]);

    // Round 3: the gate admits the start, and the P2P fallback books
    // the coin as 016b designed.
    spv_startup().expect("startup: covered — the P2P fallback scans from genesis");
    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    let starts = side.scan_starts.lock().unwrap();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == 1),
        "every scan pass starts at genesis (height 1), got {starts:?}"
    );
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "the live clamp must be unreachable behind the coverage gate"
    );
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the coin is booked by the P2P fallback");
    assert_eq!(row.height, Some(COIN_H2 as u32));
    assert_eq!(row.net_sats, COIN_SATS as i64);
    assert_eq!(
        wallet_setting(&dir, "fast-2", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

#[test]
fn a_full_history_restore_without_electrum_keeps_the_016b_behaviour() {
    let dir = data_dir("no-ele");
    let chain_dir = dir.join("main");
    let base = new_wallet_base();
    assert_eq!(
        base, OLD_BASE,
        "constant drift — recompute the scenario heights"
    );
    let hashes = chain_hashes();
    build_store(&chain_dir, base, &hashes);
    let recovery = dir.join("recovery");
    build_genesis_store(&recovery);

    let core = mainnet_core(&dir); // Electrum OFF
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "fast-3".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: None,
    }))
    .expect("restore lands");
    assert_eq!(
        wallet_setting(&dir, "fast-3", "scan_from"),
        Some("1".to_string())
    );

    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    let coin = pay_tx(&payee, 7);
    let txid = coin.txid();

    // The round-1 extension attempt fails (a background fetch still
    // in flight) — `extend_ok` flips after the refusal, like the
    // failing-extension sibling.
    let extend_ok = Arc::new(AtomicBool::new(false));
    let side = Arc::new(RestoreSide {
        chain_dir: chain_dir.clone(),
        extended: Some(recovery),
        extend_ok: extend_ok.clone(),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin: Some((coin.clone(), COIN_H2)),
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");

    // As in 016b: a full-history restore asks for the GENESIS cover and
    // the gate refuses the uncovered start until the store extends
    // down — the new-wallet-base arming must not change this path.
    // ONE ask: the header pass asks it once; the gate re-asks only when
    // the fast restore is armed (its one-attempt-per-process flag), and
    // the live side's persistent cover atomic is what its background
    // passes keep working against — no re-ask needed.
    let err = spv_startup().expect_err("an uncovered start fails the startup");
    assert!(
        err.to_string().contains("below the stored headers"),
        "typed refusal, got: {err}"
    );
    assert_eq!(
        *side.cover_requests.lock().unwrap(),
        vec![0],
        "without Electrum the cover stays the 016b genesis cover"
    );
    let snap = core.snapshot();
    assert_ne!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, Some(base), "{snap:?}");
    assert!(side.scan_starts.lock().unwrap().is_empty());

    // The extension attempt finishes (the background fetch lands): the
    // NEXT background header pass consumes the pending genesis cover
    // and runs `extend_down` — base moves to 0.
    extend_ok.store(true, std::sync::atomic::Ordering::SeqCst);
    side.headers()
        .expect("the background header pass extends down");
    assert_eq!(side.store_base(), 0, "the extension reached genesis");

    // Covered (the driver's scan-only retry): the P2P scan runs from
    // genesis and books the coin.
    spv_startup().expect("startup: covered — the P2P scan runs from genesis");
    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    let starts = side.scan_starts.lock().unwrap();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == 1),
        "every scan pass starts at genesis (height 1), got {starts:?}"
    );
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the coin is booked");
    assert_eq!(row.height, Some(COIN_H2 as u32));
    assert_eq!(row.net_sats, COIN_SATS as i64);
    assert_eq!(
        wallet_setting(&dir, "fast-3", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

// ---------------------------------------------------------------------------
// P6-X34: a restore or import made WHILE THE APP RUNS (the GUI's normal
// order: the header store is warm before the wallet exists). Such a wallet
// is adopted by the steady round, not by the startup scan — and that path
// had no coverage gate: the live side raised the start to its base and the
// wallet settled, "Synced", with every older payment missing.
// ---------------------------------------------------------------------------

/// The first receive address of [`MNEMONIC`] — read from a throwaway
/// restore in its own data dir, so the scripted side can hold the coin
/// before the real wallet exists.
fn mnemonic_first_address(tag: &str) -> Hash160 {
    let dir = data_dir(tag);
    let core = mainnet_core(&dir);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "probe".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("probe restore lands");
    let payee = match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    };
    core.stop();
    payee
}

/// The wallet-less app: a store based at [`OLD_BASE`], the scripted side
/// wired, the startup sequence run to its steady state with no wallet.
fn running_app_without_a_wallet(
    tag: &str,
    coin: Option<(RawTx, u64)>,
    extend_ok: bool,
) -> (PathBuf, CoreOnly, Arc<RestoreSide>) {
    running_app(tag, coin, extend_ok, false)
}

/// [`running_app_without_a_wallet`]; `to_genesis` picks what a landed
/// extension leaves: a store based at genesis ([`build_genesis_store`])
/// instead of one based at [`COVER`].
fn running_app(
    tag: &str,
    coin: Option<(RawTx, u64)>,
    extend_ok: bool,
    to_genesis: bool,
) -> (PathBuf, CoreOnly, Arc<RestoreSide>) {
    let dir = data_dir(tag);
    let chain_dir = dir.join("main");
    let hashes = chain_hashes();
    build_store(&chain_dir, OLD_BASE, &hashes);
    let extended = dir.join("extended");
    if to_genesis {
        build_genesis_store(&extended);
    } else {
        build_store(&extended, COVER, &hashes);
    }
    let core = mainnet_core(&dir);
    let side = Arc::new(RestoreSide {
        chain_dir,
        extended: Some(extended),
        extend_ok: Arc::new(AtomicBool::new(extend_ok)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin,
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        // The tip's own hash: `chain_hashes` keeps each header's PARENT
        // at `height - COVER`, so the tip's hash is one further on. With
        // it the runtime's tip-header time check matches the stored
        // header (P6-X45 review: the hand-over's time note is exercised).
        tip_hash: hashes[(TIP - COVER + 1) as usize],
    });
    set_spv_side(side.clone()).expect("spv side wires");
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert!(
        side.scan_starts.lock().unwrap().is_empty(),
        "no wallet, no scan"
    );
    (dir, core, side)
}

/// Scenario 7 (P6-X34, red on 8f82d230): **a wallet restored while the
/// app runs finds the payment below the stored header base.** The steady
/// round that adopts the wallet must not scan until the store covers the
/// birthday: round 1 reports the range as not scanned and asks for the
/// cover; the next round's header pass extends the store down; the scan
/// then runs from the birthday height and books the coin at 1,400,000.
/// On 8f82d230 round 1 scans straight away, the side raises the start to
/// 1,460,000, the coin is never delivered and the wallet reads synced
/// at the tip.
#[test]
fn a_restore_while_the_app_runs_books_the_coin_below_the_stored_base() {
    let payee = mnemonic_first_address("appear-probe");
    let tx = pay_tx(&payee, 7);
    let txid = tx.txid();
    let (dir, core, side) = running_app_without_a_wallet("appear", Some((tx, COIN_HEIGHT)), true);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "appear-1".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("restore lands");
    match rt.block_on(core.receive_address(None)) {
        Address::P2pkh(h) => assert_eq!(h, payee, "the probe read this wallet's address"),
        other => panic!("expected a P2PKH receive address, got {other:?}"),
    }

    // Round 1: the wallet appears; its start sits below the base. No scan,
    // no resume marker, and the snapshot says the range is not scanned.
    spv_pump().expect("round 1");
    let snap = core.snapshot();
    assert_eq!(
        snap.sync.uncovered_below,
        Some(OLD_BASE),
        "the first round must report the history below the base as not scanned: {snap:?}"
    );
    assert!(
        side.scan_starts.lock().unwrap().is_empty(),
        "no scan may run before the store covers the wallet's start, got {:?}",
        side.scan_starts.lock().unwrap()
    );
    assert_eq!(
        wallet_setting(&dir, "appear-1", "scanned_height"),
        None,
        "a held scan stores no resume point"
    );
    assert_eq!(
        side.cover_requests.lock().unwrap().last(),
        Some(&COVER),
        "the round asks the side for the birthday's checkpoint"
    );

    // The next rounds: the header pass extends the store down, then the
    // scan runs from the birthday height.
    for round in 2..=4 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    let expected_start = COVER + (BIRTHDAY as u64 - T0) / 60;
    let starts = side.scan_starts.lock().unwrap().clone();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == expected_start),
        "every scan pass starts at the birthday height {expected_start}, got {starts:?}"
    );
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "no scan may be asked to start below the store's base: {:?}",
        side.warnings.lock().unwrap()
    );
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the payment below the old base is booked");
    assert_eq!(row.height, Some(COIN_HEIGHT as u32));
    assert_eq!(row.net_sats, COIN_SATS as i64);
    assert_eq!(
        wallet_setting(&dir, "appear-1", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

/// Scenario 8 (P6-X34, red on 8f82d230): **while the older headers cannot
/// be fetched, the wallet is never synced and nothing is scanned.** The
/// same restore with the extension scripted to fail: every round keeps
/// `uncovered_below` at the base (the pill and the CLI line read
/// "incomplete: history below 1460000 not scanned yet"), no scan runs, no
/// resume point is stored, nothing is booked — never a partial balance.
/// When the extension lands at last, the coin is booked.
#[test]
fn a_restore_while_the_app_runs_stays_incomplete_while_the_headers_cannot_be_fetched() {
    let payee = mnemonic_first_address("appear-fail-probe");
    let tx = pay_tx(&payee, 8);
    let txid = tx.txid();
    let (dir, core, side) =
        running_app_without_a_wallet("appear-fail", Some((tx, COIN_HEIGHT)), false);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "appear-2".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(BIRTHDAY),
    }))
    .expect("restore lands");

    for round in 1..=3 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
        let snap = core.snapshot();
        assert_eq!(
            snap.sync.uncovered_below,
            Some(OLD_BASE),
            "round {round}: the range below the base is reported as not scanned: {snap:?}"
        );
        assert!(
            side.scan_starts.lock().unwrap().is_empty(),
            "round {round}: no scan below the store's base, got {:?}",
            side.scan_starts.lock().unwrap()
        );
        assert_eq!(
            wallet_setting(&dir, "appear-2", "scanned_height"),
            None,
            "round {round}: a held scan stores no resume point"
        );
        assert!(
            rt.block_on(core.history(HistoryQuery::default()))
                .is_empty(),
            "round {round}: nothing is booked from a partial range"
        );
    }
    assert!(
        side.warnings.lock().unwrap().is_empty(),
        "no scan may be asked to start below the store's base"
    );

    // The peers answer at last: the extension lands and the coin is found.
    side.extend_ok.store(true, Ordering::SeqCst);
    for round in 4..=6 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().any(|t| t.txid == txid),
        "the payment below the old base is booked once the headers are in"
    );
    assert_eq!(
        wallet_setting(&dir, "appear-2", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

/// The restore of scenarios 7 to 12: [`MNEMONIC`] under `name`, with
/// `birthday`, made while the app runs.
fn restore_while_running(core: &CoreOnly, name: &str, birthday: i64) -> tokio::runtime::Runtime {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: name.into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: MNEMONIC.into(),
            passphrase: None,
        },
        birthday: Some(birthday),
    }))
    .expect("restore lands");
    rt
}

/// Review C1 (P6-X34): a restore made while the app runs, with a birthday
/// BEFORE the first checkpoint row (the genesis time, 1,614,369,600). No
/// row sits at or below such a birthday, and before the fix no cover was
/// asked at all: the store was never extended, the scan (from 1) stayed
/// held and the wallet read "incomplete" for good. It must ask for
/// genesis, extend, scan from 1 and book the coin below the old base.
fn a_birthday_before_genesis_asks_for_genesis(tag: &str, birthday: i64) {
    assert_eq!(
        checkpoint_at_or_below(Chain::Mainnet, (birthday as u64).saturating_sub(86_400)),
        None,
        "the birthday must predate every checkpoint row"
    );
    let payee = mnemonic_first_address(&format!("{tag}-probe"));
    let tx = pay_tx(&payee, 9);
    let txid = tx.txid();
    let (dir, core, side) = running_app(tag, Some((tx, COIN_HEIGHT)), true, true);
    let rt = restore_while_running(&core, "early-1", birthday);
    assert_eq!(
        wallet_setting(&dir, "early-1", "birthday"),
        Some(birthday.to_string())
    );

    // Round 1: held, and the side is asked for genesis.
    spv_pump().expect("round 1");
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, Some(OLD_BASE), "{snap:?}");
    assert!(side.scan_starts.lock().unwrap().is_empty());
    assert_eq!(
        side.cover_requests.lock().unwrap().last(),
        Some(&0),
        "a birthday before the first checkpoint row needs the genesis cover"
    );

    // The next rounds: the header pass extends to genesis, the scan runs
    // from 1 and books the coin.
    for round in 2..=4 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert_eq!(side.store_base(), 0, "the extension reached genesis");
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    let starts = side.scan_starts.lock().unwrap().clone();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == 1),
        "every scan pass starts at height 1, got {starts:?}"
    );
    assert!(side.warnings.lock().unwrap().is_empty());
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the payment below the old base is booked");
    assert_eq!(row.height, Some(COIN_HEIGHT as u32));
    assert_eq!(
        wallet_setting(&dir, "early-1", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

/// Scenario 9: a Core dump key stamped `nCreateTime = 1` gives birthday 0.
#[test]
fn a_restore_while_the_app_runs_with_birthday_zero_extends_to_genesis() {
    a_birthday_before_genesis_asks_for_genesis("early-zero", 0);
}

/// Scenario 10: the restore screen's oldest month row, "February 2021",
/// sends 1,612,051,200 (2021-01-31), before the genesis time.
#[test]
fn a_restore_while_the_app_runs_with_the_oldest_month_extends_to_genesis() {
    a_birthday_before_genesis_asks_for_genesis("early-month", 1_612_051_200);
}

/// Scenario 11 (review C2/C3): **a resume point below the store's base, on
/// a wallet the round already follows.** The wallet is synced; then its
/// file meets a store that starts later (this machine's store was rebuilt
/// at the newest checkpoint) while its `scanned_height` sits below that
/// base. The round holds it: "incomplete", no scan, the marker does not
/// move, and the side is asked for the resume point's cover. The round
/// whose header pass brings the headers scans from the marker, books what
/// it scanned and clears the incomplete state in the snapshot at once
/// (before the X34 fix it stayed until the next block's tip event; P6-X52a,
/// X34 review A-C2: before, that round's batches were dropped and the next
/// round scanned the range a second time).
#[test]
fn a_resume_point_below_the_base_is_held_then_cleared_at_once() {
    let payee = mnemonic_first_address("resume-probe");
    let tx = pay_tx(&payee, 11);
    let (dir, core, side) = running_app_without_a_wallet("resume", Some((tx, COIN_HEIGHT)), true);
    let _rt = restore_while_running(&core, "resume-1", BIRTHDAY);
    for round in 1..=4 {
        spv_pump().unwrap_or_else(|e| panic!("adopt round {round}: {e}"));
    }
    assert_eq!(
        wallet_setting(&dir, "resume-1", "scanned_height"),
        Some(TIP.to_string()),
        "the wallet is adopted and synced"
    );
    assert_eq!(side.store_base(), COVER);

    // The store is back at the newest checkpoint; the wallet's marker
    // sits below it.
    let marker = COIN_HEIGHT - 1;
    side.extend_ok.store(false, Ordering::SeqCst);
    let old = dir.join("old");
    build_store(&old, OLD_BASE, &chain_hashes());
    for f in ["headers.dat", "chain.sqlite"] {
        fs::copy(old.join(f), side.chain_dir.join(f)).expect("the store swaps back");
    }
    assert_eq!(side.store_base(), OLD_BASE);
    set_wallet_setting(&dir, "resume-1", "scanned_height", &marker.to_string());
    *side.step2_db.lock().unwrap() = Some(dir.join("main").join("wallets").join("resume-1.sqlite"));
    let scans_before = side.scan_starts.lock().unwrap().len();

    for round in 1..=3 {
        spv_pump().unwrap_or_else(|e| panic!("held round {round}: {e}"));
        let snap = core.snapshot();
        assert_eq!(
            snap.sync.uncovered_below,
            Some(OLD_BASE),
            "held round {round}: {snap:?}"
        );
        assert_eq!(
            side.scan_starts.lock().unwrap().len(),
            scans_before,
            "held round {round}: nothing is scanned below the base"
        );
        assert_eq!(
            wallet_setting(&dir, "resume-1", "scanned_height"),
            Some(marker.to_string()),
            "held round {round}: the marker does not move"
        );
        assert_eq!(
            side.cover_requests.lock().unwrap().last(),
            Some(&(marker + 1)),
            "held round {round}: the side is asked for the resume point"
        );
    }

    // The headers arrive: this round's header pass extends the store
    // BEFORE its scan step, so the side scans from the marker in this very
    // round. P6-X52a (X34 review A-C2): the hold is re-read after the
    // side's round, the batch is booked and the marker moves now; the
    // snapshot is clean without waiting for a block.
    side.extend_ok.store(true, Ordering::SeqCst);
    spv_pump().expect("the extension round");
    assert_eq!(side.store_base(), COVER);
    assert_eq!(
        side.scan_starts.lock().unwrap().last(),
        Some(&(marker + 1)),
        "the scan resumes from the marker, not from the base"
    );
    let scans_after = side.scan_starts.lock().unwrap().len();
    assert_eq!(scans_after, scans_before + 1, "one scan");
    assert_eq!(
        wallet_setting(&dir, "resume-1", "scanned_height"),
        Some(TIP.to_string()),
        "the extension round books what it scanned"
    );
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    // The next round has nothing left to scan: no second pass over the
    // range.
    spv_pump().expect("a quiet round");
    assert_eq!(
        side.scan_starts.lock().unwrap().len(),
        scans_after,
        "the range is not scanned a second time"
    );
    assert_eq!(
        wallet_setting(&dir, "resume-1", "scanned_height"),
        Some(TIP.to_string())
    );
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert!(side.warnings.lock().unwrap().is_empty());

    core.stop();
}

/// Scenario 12 (review merge note): **a wallet file that arrives while the
/// app runs with its own resume point below the store's base** (a backup
/// restored on a machine whose store starts later). The round that adopts
/// it holds it and asks for the resume point's cover; once the headers are
/// in, it scans from the marker and books the coin. It is never handed to
/// a scan that refuses it round after round.
#[test]
fn a_wallet_arriving_with_a_marker_below_the_base_is_held_and_extended() {
    let payee = mnemonic_first_address("marker-probe");
    let tx = pay_tx(&payee, 12);
    let txid = tx.txid();
    let (dir, core, side) = running_app_without_a_wallet("marker", Some((tx, COIN_HEIGHT)), false);
    let rt = restore_while_running(&core, "marker-1", BIRTHDAY);
    let marker = COIN_HEIGHT - 1;
    set_wallet_setting(&dir, "marker-1", "scanned_height", &marker.to_string());

    for round in 1..=3 {
        spv_pump().unwrap_or_else(|e| panic!("held round {round}: {e}"));
        let snap = core.snapshot();
        assert_eq!(
            snap.sync.uncovered_below,
            Some(OLD_BASE),
            "held round {round}: {snap:?}"
        );
        assert!(side.scan_starts.lock().unwrap().is_empty());
        assert_eq!(
            wallet_setting(&dir, "marker-1", "scanned_height"),
            Some(marker.to_string()),
            "held round {round}: the marker does not move"
        );
        assert_eq!(
            side.cover_requests.lock().unwrap().last(),
            Some(&(marker + 1))
        );
    }

    side.extend_ok.store(true, Ordering::SeqCst);
    for round in 4..=6 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let snap = core.snapshot();
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    let starts = side.scan_starts.lock().unwrap().clone();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == marker + 1),
        "every scan pass starts at the marker, got {starts:?}"
    );
    assert!(side.warnings.lock().unwrap().is_empty());
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().any(|t| t.txid == txid),
        "the payment above the marker and below the old base is booked"
    );
    assert_eq!(
        wallet_setting(&dir, "marker-1", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}

// ---------------------------------------------------------------------------
// P6-X45: a wallet that appears while the app runs books its coinbase coins
// against the header tip, not against "no tip".
// ---------------------------------------------------------------------------

/// The password of every wallet this section makes.
const X45_PASSWORD: &str = "Kp4!zW9#mQ2x";

/// [`pay_tx`] as a coinbase transaction (type 5): the ledger books its
/// output as a coinbase coin, under the maturity rule.
fn reward_tx(payee: &Hash160, tag: u8) -> RawTx {
    let mut tx = pay_tx(payee, tag);
    tx.tx_type = 5;
    tx
}

/// What a wallet's ledger stored for the tip header's time, as the
/// `ledger.header_times` setting holds it (`None`: no time was noted).
fn stored_header_times(dir: &Path, name: &str) -> Option<String> {
    wallet_setting(dir, name, "ledger.header_times")
}

/// The hand-over as the wallet file shows it: the tip height the send and
/// consolidation paths load (`ledger.tip_height`), and the tip header's
/// verified time (noted only when the tip hash matches the stored header).
fn assert_tip_handed_over(dir: &Path, name: &str) {
    assert_eq!(
        wallet_setting(dir, name, "ledger.tip_height"),
        Some(TIP.to_string()),
        "the wallet file holds the header tip"
    );
    let times = stored_header_times(dir, name).unwrap_or_default();
    assert!(
        times.contains(&TIP.to_string()) && times.contains(&time_at(TIP).to_string()),
        "the tip header's time is noted, got {times:?}"
    );
}

/// Restore [`MNEMONIC`] as `{tag}-1` into the running, wallet-less app and
/// pump until the scan has booked the scripted reward; returns the data
/// dir and the balances the snapshot then shows.
fn restore_reward_while_running(tag: &str, coin_height: u64) -> (PathBuf, rl_core::api::Balances) {
    let payee = mnemonic_first_address(&format!("{tag}-probe"));
    let tx = reward_tx(&payee, 9);
    let txid = tx.txid();
    let (dir, core, _side) = running_app_without_a_wallet(tag, Some((tx, coin_height)), true);
    let rt = restore_while_running(&core, &format!("{tag}-1"), BIRTHDAY);
    for round in 1..=4 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the reward is booked");
    assert_eq!(row.height, Some(coin_height as u32));
    let balances = core.snapshot().balances;
    core.stop();
    (dir, balances)
}

/// Scenario 13 (P6-X45, red on 21490235): **a reward far past maturity is
/// spendable as soon as the restore has booked it.** The wallet appears
/// while the app runs, so its ledger is opened after the header pass set
/// the tip; the scripted side sends no later tip. On 21490235 the ledger
/// then has no tip, the coin at 1,400,000 (60,100 blocks deep) is booked
/// as immature, and the snapshot reads confirmed 0 with the whole coin as
/// not spendable (the owner's stage 1 shot 34: Available 0 RTM). The wallet
/// file holds the tip too: send and consolidation open their own ledger
/// from it.
#[test]
fn a_restore_while_the_app_runs_books_an_old_reward_as_spendable() {
    let (dir, b) = restore_reward_while_running("reward-old", COIN_HEIGHT);
    assert_eq!(
        (b.confirmed_sats, b.maturing_sats, b.future_locked_sats),
        (COIN_SATS, 0, 0),
        "an old reward is spendable once booked: {b:?}"
    );
    assert_tip_handed_over(&dir, "reward-old-1");
}

/// Scenario 14 (P6-X45): **maturity is not loosened.** The same restore
/// with the reward 10 blocks below the tip: it has 11 of its 101
/// confirmations at the real tip, so it stays out of the spendable balance
/// and reads as a maturing reward (P6-X36), not as a future.
#[test]
fn a_restore_while_the_app_runs_keeps_a_young_reward_immature() {
    let (_dir, b) = restore_reward_while_running("reward-young", TIP - 10);
    assert_eq!(
        (
            b.confirmed_sats,
            b.unconfirmed_sats,
            b.maturing_sats,
            b.future_locked_sats
        ),
        (0, 0, COIN_SATS, 0),
        "a reward short of its confirmations stays immature: {b:?}"
    );
}

/// Scenario 15 (review C1): **a hand-over that fails is made again.** The
/// wallet db is write-locked by another connection while the first round
/// attaches the wallet: the ledger opens (reads pass a writer in WAL mode)
/// but the hand-over's write times out and the round fails. Before the fix
/// the tip-less ledger was kept, later rounds skipped the hand-over, and
/// the old reward was booked as immature after all. With the lock gone the
/// next round must hand the tip over and book the reward as spendable.
#[test]
fn a_failed_hand_over_is_made_again_on_the_next_round() {
    let payee = mnemonic_first_address("reward-retry-probe");
    let tx = reward_tx(&payee, 15);
    let txid = tx.txid();
    let (dir, core, _side) =
        running_app_without_a_wallet("reward-retry", Some((tx, COIN_HEIGHT)), true);
    let rt = restore_while_running(&core, "retry-1", BIRTHDAY);

    let db = dir.join("main").join("wallets").join("retry-1.sqlite");
    let blocker = rusqlite::Connection::open(&db).expect("the second connection opens");
    blocker
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the second connection takes the write lock");
    let err = spv_pump().expect_err("the round fails while the wallet db is write-locked");
    assert_eq!(
        wallet_setting(&dir, "retry-1", "ledger.tip_height"),
        None,
        "the failed round stored no tip ({err})"
    );
    blocker
        .execute_batch("ROLLBACK")
        .expect("the write lock is released");
    drop(blocker);

    for round in 2..=5 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().any(|t| t.txid == txid),
        "the reward is booked once the db can be written"
    );
    let b = core.snapshot().balances;
    assert_eq!(
        (b.confirmed_sats, b.maturing_sats),
        (COIN_SATS, 0),
        "the old reward is spendable after the retried hand-over: {b:?}"
    );
    assert_tip_handed_over(&dir, "retry-1");

    core.stop();
}

/// How many attach-failure warnings ([`ATTACH_FAILED_WARNING`]) were sent
/// since the last call (P6-X65).
fn attach_warnings(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> usize {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut seen = 0;
    loop {
        match rx.try_recv() {
            Ok(Event::Warning(CoreWarning::Message(m))) if m == ATTACH_FAILED_WARNING => seen += 1,
            Ok(_) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return seen,
            Err(TryRecvError::Lagged(n)) => panic!("the event stream dropped {n} events"),
        }
    }
}

/// Scenario 19 (P6-X65, X45-d1 review C2): **an attach that keeps failing
/// is said once, and the wallet never reads synced meanwhile.** The wallet
/// restored while the app runs cannot be written (another connection holds
/// its write lock) for two rounds, so each round's hand-over fails. Before
/// the card each failure was only a log line, and the snapshot kept the
/// wallet-less startup's `SteadyState`: the restored wallet read synced
/// with nothing scanned. Now the first failure sends one warning (not one
/// per round) and the snapshot reads `Scanning` with the reason in
/// `last_error`. Once the lock is gone the attach lands, the reward is
/// booked, the scan's report reaches the tip with no reason left, and no
/// warning follows.
#[test]
fn a_failing_attach_warns_once_and_never_reads_synced() {
    let payee = mnemonic_first_address("attach-warn-probe");
    let tx = reward_tx(&payee, 19);
    let txid = tx.txid();
    let (dir, core, _side) =
        running_app_without_a_wallet("attach-warn", Some((tx, COIN_HEIGHT)), true);
    let mut events = core.subscribe();
    let rt = restore_while_running(&core, "warn-1", BIRTHDAY);

    let db = dir.join("main").join("wallets").join("warn-1.sqlite");
    let blocker = rusqlite::Connection::open(&db).expect("the second connection opens");
    blocker
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the second connection takes the write lock");
    for round in 1..=2 {
        let err = spv_pump().expect_err("the round fails while the wallet db is write-locked");
        let snap = core.snapshot();
        assert_ne!(
            snap.sync.phase,
            SyncPhase::SteadyState,
            "round {round}: nothing is scanned, so nothing reads synced ({err}): {snap:?}"
        );
        assert_eq!(
            snap.sync.last_error.as_deref(),
            Some(ATTACH_FAILED_WARNING),
            "round {round}: the snapshot says why: {snap:?}"
        );
    }
    assert_eq!(
        attach_warnings(&mut events),
        1,
        "two failed rounds send one warning"
    );
    blocker
        .execute_batch("ROLLBACK")
        .expect("the write lock is released");
    drop(blocker);

    for round in 3..=6 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().any(|t| t.txid == txid),
        "the reward is booked once the db can be written"
    );
    // The appear scan's own report: its last batch at the tip, with no
    // reason (it says `Scanning` at the target until the next block's
    // `Tip`, as any wallet that appears mid-run does).
    let snap = core.snapshot();
    assert_eq!(
        (snap.sync.height, snap.sync.target_height),
        (TIP as u32, TIP as u32),
        "the scan reached the tip: {snap:?}"
    );
    assert_eq!(snap.sync.last_error, None, "the failure is over: {snap:?}");
    assert_eq!(
        attach_warnings(&mut events),
        0,
        "no warning once the attach has landed"
    );

    core.stop();
}

/// [`RestoreSide`] with three scripted extras for the hand-over tests: the
/// tip its header pass reports, a hook that runs once between the header
/// phase and the scan phase (in `sml`), and events for the next steady
/// round's step 1.
struct HandOverSide {
    inner: Arc<RestoreSide>,
    /// The tip the header pass reports (the store may hold more).
    tip: u64,
    tip_hash: BlockHash,
    after_headers: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    head: Mutex<Vec<SpvEvent>>,
    /// P6-X80: the steady rounds' mempool step fails (no look).
    mempool_fails: AtomicBool,
}

impl SpvSide for HandOverSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let mut h = self.inner.headers()?;
        h.tip = self.tip;
        h.hash = self.tip_hash;
        h.pow_verified_through = self.tip;
        Ok(h)
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        let hook = self.after_headers.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.inner.sml(tip)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        self.inner.sporks()
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        // No ChainLock: Final comes from depth and the PoW frontier only,
        // as on mainnet.
        Ok(ClPhase {
            chainlocked_height: None,
            live: false,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let mut ph = self.inner.scan(watch, start)?;
        ph.scanned = ph.scanned.min(self.tip);
        Ok(ph)
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        self.inner.mempool()
    }

    fn pump(&self) -> Vec<SpvEvent> {
        let mut events = self.inner.pump();
        events.append(&mut self.head.lock().unwrap());
        events
    }

    fn pump_round(&self) -> PumpRound {
        let mut round = self.inner.pump_round();
        round.head.append(&mut self.head.lock().unwrap());
        if self.mempool_fails.load(Ordering::SeqCst) {
            round.tail.clear();
            round.mempool_skipped = true;
        }
        round
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        self.inner.extend_watch(watch)
    }

    fn cover_from(&self, height: u64) {
        self.inner.cover_from(height);
    }

    fn covers(&self, height: u64) -> bool {
        self.inner.covers(height)
    }
}

/// A started core on a fresh data dir whose store covers
/// [`COVER`]`..=`[`TIP`] (no extension is ever needed), with a
/// [`HandOverSide`] wired that reports `tip`. The startup sequence has NOT
/// run: the caller decides when the wallet arrives.
fn hand_over_app(
    tag: &str,
    coin: Option<(RawTx, u64)>,
    tip: u64,
) -> (PathBuf, CoreOnly, Arc<HandOverSide>) {
    let dir = data_dir(tag);
    let chain_dir = dir.join("main");
    let hashes = chain_hashes();
    build_store(&chain_dir, COVER, &hashes);
    let core = mainnet_core(&dir);
    let inner = Arc::new(RestoreSide {
        chain_dir,
        extended: None,
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin,
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash: hashes[(TIP - COVER + 1) as usize],
    });
    let side = Arc::new(HandOverSide {
        inner,
        tip,
        tip_hash: hashes[(tip - COVER + 1) as usize],
        after_headers: Mutex::new(None),
        head: Mutex::new(Vec::new()),
        mempool_fails: AtomicBool::new(false),
    });
    set_spv_side(side.clone()).expect("spv side wires");
    (dir, core, side)
}

/// Scenario 16 (review, the startup attach site): **a wallet made while
/// the startup sequence runs gets the tip before the startup scan books
/// anything.** The restore lands after the header phase (the runtime was
/// built wallet-less, and the header phase's tip met no ledger); the scan
/// phase attaches the wallet and must hand it that tip first, so the old
/// reward the scan delivers is booked as spendable.
#[test]
fn a_wallet_made_during_startup_books_an_old_reward_as_spendable() {
    let payee = mnemonic_first_address("midseq-probe");
    let tx = reward_tx(&payee, 16);
    let txid = tx.txid();
    let (dir, core, side) = hand_over_app("midseq", Some((tx, COIN_HEIGHT)), TIP);

    let (at_hook, hook_reached) = std::sync::mpsc::channel::<()>();
    let (go, may_go_on) = std::sync::mpsc::channel::<()>();
    *side.after_headers.lock().unwrap() = Some(Box::new(move || {
        at_hook.send(()).expect("the test waits for the hook");
        may_go_on
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the wallet is restored in time");
    }));
    let startup = thread::spawn(spv_startup);
    hook_reached
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("the startup sequence passes its header phase");
    let rt = restore_while_running(&core, "midseq-1", BIRTHDAY);
    go.send(()).expect("the startup thread waits in the hook");
    startup
        .join()
        .expect("the startup thread ends")
        .expect("the startup sequence reaches its steady state");

    assert!(
        !side.inner.scan_starts.lock().unwrap().is_empty(),
        "the startup scan ran for the wallet made mid-sequence"
    );
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().any(|t| t.txid == txid),
        "the startup scan booked the reward"
    );
    let b = core.snapshot().balances;
    assert_eq!(
        (b.confirmed_sats, b.maturing_sats),
        (COIN_SATS, 0),
        "the old reward is spendable after the startup scan: {b:?}"
    );
    assert_tip_handed_over(&dir, "midseq-1");

    core.stop();
}

/// Scenario 17 (review C2): **a reorg that arrived while no wallet was
/// open does not leave the new ledger a PoW frontier above the fork.** The
/// wallet-less round's `Reorg` lowers the runtime's tip height only (no
/// ledger ran its own clamp). The wallet attached afterwards must get a
/// frontier no higher than that tip; before the fix it got the old one
/// (the abandoned tip), which could later show new-branch rows as Final
/// by depth too early.
#[test]
fn a_wallet_attached_after_a_walletless_reorg_gets_a_frontier_at_the_fork() {
    const FORK: u64 = TIP - 5;
    let (dir, core, side) = hand_over_app("reorg", None, TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    side.head
        .lock()
        .unwrap()
        .push(SpvEvent::Reorg { fork_height: FORK });
    spv_pump().expect("the wallet-less round takes the reorg");

    let _rt = restore_while_running(&core, "reorg-1", BIRTHDAY);
    spv_pump().expect("the round that attaches the wallet");
    assert_eq!(
        wallet_setting(&dir, "reorg-1", "ledger.tip_height"),
        Some(FORK.to_string()),
        "the wallet gets the tip the reorg left"
    );
    assert_eq!(
        wallet_setting(&dir, "reorg-1", "ledger.pow_verified_through"),
        Some(FORK.to_string()),
        "the PoW frontier handed over stops at that tip"
    );

    core.stop();
}

/// Every status `TxChanged` reported for `txid` since `rx` was taken.
fn status_changes(rx: &mut tokio::sync::broadcast::Receiver<Event>, txid: Txid) -> Vec<TxStatus> {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut seen = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(Event::TxChanged(t)) if t.txid == txid => seen.push(t.status),
            Ok(_) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return seen,
            Err(TryRecvError::Lagged(n)) => panic!("the event stream dropped {n} events"),
        }
    }
}

/// Scenario 18 (review): **an existing wallet file (a backup restored
/// while the app runs) gets the tip at attach, and its rows flip to Final
/// exactly as a normal startup flips them.** The backup is made where the
/// tip is 3 blocks lower: its payment has 3 confirmations (Confirmed) and
/// the file holds that old tip. Restored where the tip is [`TIP`] (6
/// confirmations, covered by the PoW frontier), the row must read Final:
/// once the wallet is there at startup, and once it arrives mid-run. The
/// scripted side sends no later tip, so before the fix the mid-run wallet
/// kept the backup's tip and the row stayed Confirmed.
#[test]
fn a_backup_restored_while_the_app_runs_flips_its_rows_like_a_startup() {
    const BACKUP_TIP: u64 = TIP - 3;
    const PAID_AT: u64 = TIP - 5;
    let payee = mnemonic_first_address("backup-probe");
    let tx = pay_tx(&payee, 18);
    let txid = tx.txid();
    let password = || SecretString::new(X45_PASSWORD.to_string());

    // The backup: made at the lower tip, with the payment Confirmed.
    let (src_dir, core, _side) = hand_over_app("backup-src", Some((tx, PAID_AT)), BACKUP_TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = restore_while_running(&core, "src-1", BIRTHDAY);
    for round in 1..=3 {
        spv_pump().unwrap_or_else(|e| panic!("backup round {round}: {e}"));
    }
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the payment is booked before the backup");
    assert_eq!(row.status, TxStatus::Confirmed, "3 confirmations: {row:?}");
    assert_eq!(
        wallet_setting(&src_dir, "src-1", "ledger.tip_height"),
        Some(BACKUP_TIP.to_string())
    );
    // A backup file may not sit inside the data folder.
    let backup = data_dir("backup-file").join("wallet.backup");
    rt.block_on(core.backup_wallet(backup.clone(), password(), None))
        .expect("the backup is written");
    core.stop();

    // A normal startup: the wallet file is there before the sequence runs.
    let (dir, core, _side) = hand_over_app("backup-startup", None, TIP);
    let mut events = core.subscribe();
    rt.block_on(core.restore_backup(backup.clone(), "bk-1".into(), password()))
        .expect("the backup restores before startup");
    spv_startup().expect("the startup sequence reaches its steady state");
    spv_pump().expect("the first steady round");
    let at_startup = status_changes(&mut events, txid);
    assert_eq!(
        wallet_setting(&dir, "bk-1", "ledger.tip_height"),
        Some(TIP.to_string())
    );
    core.stop();
    assert_eq!(
        at_startup,
        vec![TxStatus::Final],
        "a normal startup flips the row to Final once"
    );

    // The same file arriving while the app runs.
    let (dir, core, _side) = hand_over_app("backup-running", None, TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let mut events = core.subscribe();
    rt.block_on(core.restore_backup(backup, "bk-1".into(), password()))
        .expect("the backup restores while the app runs");
    for round in 1..=2 {
        spv_pump().unwrap_or_else(|e| panic!("attach round {round}: {e}"));
    }
    let while_running = status_changes(&mut events, txid);
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == txid)
        .expect("the backup's payment is in the history");
    assert_eq!(row.status, TxStatus::Final, "6 confirmations: {row:?}");
    assert_tip_handed_over(&dir, "bk-1");
    core.stop();
    assert_eq!(
        while_running, at_startup,
        "the mid-run attach reports the same Final flips as a startup"
    );
}

// ---- P6-X45b ----
// Own sends of a wallet that arrived while the app runs: a send made
// before the runtime has attached the wallet's ledger, and the unmined own
// sends a backup brings with it.

/// A broadcaster that takes every transaction, as a peer that relays it.
#[derive(Default)]
struct TakesAll {
    sent: Mutex<Vec<RawTx>>,
}

impl Broadcaster for TakesAll {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>>
    {
        self.sent.lock().unwrap().push(tx.clone());
        let id = tx.txid();
        Box::pin(async move { Ok(id) })
    }
}

/// Wire the production wrapper (the own send is recorded before it goes
/// out) over a [`TakesAll`].
fn x45b_broadcaster() -> Arc<TakesAll> {
    let peers = Arc::new(TakesAll::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(peers.clone())))
        .expect("the broadcaster wires");
    peers
}

fn x45b_password() -> SecretString {
    SecretString::new(X45_PASSWORD.to_string())
}

/// A payment of `sats` to an address that is not the wallet's.
fn x45b_pay(sats: u64) -> SendRequest {
    SendRequest {
        to: Address::p2pkh(Hash160::of(&[0xAB; 20])),
        amount: SendAmount::Sats(sats),
        label: None,
        fee_rate_sats_per_vb: None,
        future: None,
    }
}

/// How many coins of the wallet file are not spent or held by a send.
fn x45b_free_coins(dir: &Path, name: &str) -> i64 {
    let db = dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    rusqlite::Connection::open(db)
        .expect("the wallet file opens")
        .query_row(
            "SELECT COUNT(*) FROM utxos WHERE spent_by_txid IS NULL",
            [],
            |r| r.get(0),
        )
        .expect("the coin count reads")
}

/// A backup of a wallet that holds one confirmed [`COIN_SATS`] coin (6
/// confirmations at [`TIP`]); with `unmined_send`, also one own send of a
/// quarter of it that no block has taken. Returns the backup file and that
/// send's txid.
fn x45b_backup(tag: &str, unmined_send: bool) -> (PathBuf, Option<Txid>) {
    x80_backup(tag, unmined_send, 0)
}

/// [`x45b_backup`], with the unmined send's record moved `aged_secs` back in
/// the source wallet before the backup is written (P6-X80: an old backup).
fn x80_backup(tag: &str, unmined_send: bool, aged_secs: i64) -> (PathBuf, Option<Txid>) {
    let payee = mnemonic_first_address(&format!("{tag}-probe"));
    let coin = pay_tx(&payee, 45);
    let coin_id = coin.txid();
    let (src_dir, core, _side) = hand_over_app(&format!("{tag}-src"), Some((coin, TIP - 5)), TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = restore_while_running(&core, "src-1", BIRTHDAY);
    for round in 1..=3 {
        spv_pump().unwrap_or_else(|e| panic!("backup round {round}: {e}"));
    }
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().any(|t| t.txid == coin_id),
        "the coin is booked before the backup"
    );
    let send = unmined_send.then(|| {
        let _peers = x45b_broadcaster();
        rt.block_on(core.unlock(x45b_password()))
            .expect("the wallet unlocks");
        let draft = rt
            .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
            .expect("the send drafts");
        let txid = rt
            .block_on(core.confirm(draft.id, x45b_password()))
            .expect("the send goes out");
        assert!(spv_own_tracked(txid), "the source app rebroadcasts it");
        txid
    });
    if send.is_some() && aged_secs > 0 {
        let db = src_dir.join("main").join("wallets").join("src-1.sqlite");
        let aged = rusqlite::Connection::open(&db)
            .expect("the source wallet file opens")
            .execute(
                "UPDATE transactions SET time = time - ?1 WHERE is_own = 1",
                [aged_secs],
            )
            .expect("the send's time is moved back");
        assert_eq!(aged, 1, "one own send");
    }
    // A backup file may not sit inside the data folder.
    let backup = data_dir(&format!("{tag}-file")).join("wallet.backup");
    rt.block_on(core.backup_wallet(backup.clone(), x45b_password(), None))
        .expect("the backup is written");
    core.stop();
    (backup, send)
}

/// How many `BalanceChanged`, and how many `TxChanged` for `txid`, arrived
/// since `rx` was taken; the first `TxChanged` must follow a balance.
fn x45b_attach_events(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
    txid: Txid,
) -> (usize, usize) {
    use tokio::sync::broadcast::error::TryRecvError;
    let (mut balances, mut changes) = (0, 0);
    loop {
        match rx.try_recv() {
            Ok(Event::BalanceChanged(_)) => balances += 1,
            Ok(Event::TxChanged(t)) if t.txid == txid => {
                assert!(balances >= 1, "the balance comes before the row");
                changes += 1;
            }
            Ok(_) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return (balances, changes),
            Err(TryRecvError::Lagged(n)) => panic!("the event stream dropped {n} events"),
        }
    }
}

/// Scenario 19 (P6-X45b, X45 review C1): **a send made while the wallet is
/// there but the runtime has not attached its ledger is recorded like any
/// other.** A backup with a coin is restored while the app runs, and the
/// round that attaches it fails (the wallet db is write-locked, as in
/// scenario 15). The user then sends. Before the fix the runtime took the
/// send for one with no wallet: no history row, no hold on its inputs, and
/// the payment went out; a second send could pick the same coin. The row
/// and the hold must be on disk before the broadcast, the rebroadcast
/// registry must know the tx, and the next good attach must leave ONE row.
#[test]
fn a_send_before_the_ledger_is_attached_is_recorded_and_holds_its_inputs() {
    let (backup, _) = x45b_backup("x45b-own", false);
    let (dir, core, _side) = hand_over_app("x45b-own-run", None, TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_backup(backup, "bk-1".into(), x45b_password()))
        .expect("the backup restores while the app runs");
    // P6-X77-f1 (X77 Fable review C1): the backup came from a settled
    // wallet: its first-scan flag is already clear.
    set_wallet_setting(&dir, "bk-1", "first_scan_pending", "0");
    assert_eq!(x45b_free_coins(&dir, "bk-1"), 1, "the backup's coin");

    // The attach round fails: the wallet is in the slot, its ledger is not
    // attached to the runtime.
    let db = dir.join("main").join("wallets").join("bk-1.sqlite");
    let blocker = rusqlite::Connection::open(&db).expect("the second connection opens");
    blocker
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the second connection takes the write lock");
    spv_pump().expect_err("the round fails while the wallet db is write-locked");
    blocker
        .execute_batch("ROLLBACK")
        .expect("the write lock is released");
    drop(blocker);

    // (a) The send: its row and the hold on its inputs.
    let peers = x45b_broadcaster();
    rt.block_on(core.unlock(x45b_password()))
        .expect("the wallet unlocks");
    let draft = rt
        .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the send drafts");
    let txid = rt
        .block_on(core.confirm(draft.id, x45b_password()))
        .expect("the send goes out");
    let sent = peers.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "one broadcast");
    let rows = |core: &CoreOnly| {
        rt.block_on(core.history(HistoryQuery::default()))
            .into_iter()
            .filter(|t| t.txid == txid)
            .collect::<Vec<_>>()
    };
    let recorded = rows(&core);
    assert_eq!(recorded.len(), 1, "the send has its history row");
    assert_eq!(recorded[0].height, None, "not mined: {:?}", recorded[0]);
    // The coin is held; the one free coin is the send's change.
    assert_eq!(
        x45b_free_coins(&dir, "bk-1"),
        1,
        "the coin is held, the change is the wallet's"
    );
    let again = rt.block_on(core.draft_send(x45b_pay(COIN_SATS * 4 / 5)));
    assert!(
        again.is_err(),
        "a second send cannot pick the held coin (the change is too small): {again:?}"
    );
    assert!(
        spv_own_tracked(txid),
        "the rebroadcast registry learned the send"
    );

    // (b) The next good attach: one row, and a repeat of the same
    // transaction is known.
    let mut rx = core.subscribe();
    for round in 2..=4 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert_tip_handed_over(&dir, "bk-1");
    // Review C5: the send was recorded with no ledger attached, so no
    // event told the screens about it; the attach reports the balance and
    // the row (the scripted side delivers nothing, so no scan event does).
    let (balances, changes) = x45b_attach_events(&mut rx, txid);
    assert!(balances >= 1, "the attach reports the balance");
    assert_eq!(changes, 1, "the attach reports the send's row once");
    assert_eq!(rows(&core).len(), 1, "one row after the attach");
    assert!(spv_own_tracked(txid));
    let wrapper = rl_core::RecordingBroadcaster::new(peers.clone());
    rt.block_on(wrapper.broadcast(&sent[0]))
        .expect("the repeat goes out");
    assert_eq!(rows(&core).len(), 1, "a repeat books nothing new");
    assert_eq!(
        rt.block_on(core.history(HistoryQuery::default())).len(),
        2,
        "the coin and the send"
    );
    assert_eq!(x45b_free_coins(&dir, "bk-1"), 1, "the coin stays held");

    core.stop();
}

/// Scenario 20 (P6-X45b, X45 review, outside note 1): **a backup's unmined
/// own send is rebroadcast again without a restart.** The registry was
/// loaded from the ledger only at startup, so a backup attached while the
/// app runs kept its unconfirmed send out of the rebroadcast and the 48 h
/// rule until the app was started again.
#[test]
fn a_backup_attached_while_the_app_runs_brings_its_unmined_own_sends() {
    let (backup, send) = x45b_backup("x45b-unmined", true);
    let send = send.expect("the backup holds an unmined own send");
    let (_dir, core, _side) = hand_over_app("x45b-unmined-run", None, TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    assert!(!spv_own_tracked(send), "a fresh app tracks nothing");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_backup(backup, "bk-1".into(), x45b_password()))
        .expect("the backup restores while the app runs");
    spv_pump().expect("the round that attaches the wallet");
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    let row = hist
        .iter()
        .find(|t| t.txid == send)
        .expect("the backup's send is in the history");
    assert_eq!(row.height, None, "not mined: {row:?}");
    assert!(
        spv_own_tracked(send),
        "the attach put the unmined own send back into the rebroadcast registry"
    );

    core.stop();
}

/// The status of the wallet file's own sends, and how many coins a send
/// holds (`spent_by_txid` set).
fn x45b_own_sends_and_held(dir: &Path, name: &str) -> (Vec<String>, i64) {
    let db = dir
        .join("main")
        .join("wallets")
        .join(format!("{name}.sqlite"));
    let conn = rusqlite::Connection::open(db).expect("the wallet file opens");
    let status = conn
        .prepare("SELECT status FROM transactions WHERE is_own = 1")
        .expect("the status query prepares")
        .query_map([], |r| r.get::<_, String>(0))
        .expect("the status query runs")
        .collect::<Result<Vec<_>, _>>()
        .expect("the status rows read");
    let held = conn
        .query_row(
            "SELECT COUNT(*) FROM utxos WHERE spent_by_txid IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .expect("the held count reads");
    (status, held)
}

/// Scenario 21 (P6-X45b review C4): **the 48 h drop does not free a
/// restored backup's unmined send before the scan has read the blocks
/// since the backup.** The backup holds an unmined own send older than
/// 48 h and a resume point below the stored headers, so the round that
/// attaches it holds its scan. The attach reloads the send with its old
/// time, and the same round's tick (the driver runs pump, then tick) took
/// it for unseen for 48 h: the row went to Dropped and its coin was free
/// for the next send, though a block the scan had not read yet may spend
/// it. The drop must wait until the scan has reached the tip; then the
/// rule applies again (the scripted chain never mined the send).
#[test]
fn an_old_backups_unmined_send_is_not_dropped_before_the_scan_has_run() {
    let (backup, send) = x45b_backup("x45b-old", true);
    let send = send.expect("the backup holds an unmined own send");
    let (dir, core, side) = running_app_without_a_wallet("x45b-old-run", None, false);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_backup(backup, "bk-1".into(), x45b_password()))
        .expect("the backup restores while the app runs");
    // An old backup: the send was made three days ago, and the file's
    // resume point is below this machine's stored headers.
    let db = dir.join("main").join("wallets").join("bk-1.sqlite");
    let aged = rusqlite::Connection::open(&db)
        .expect("the wallet file opens")
        .execute(
            "UPDATE transactions SET time = time - 259200 WHERE is_own = 1",
            [],
        )
        .expect("the send's time is moved back");
    assert_eq!(aged, 1, "one own send");
    let marker = COIN_HEIGHT - 1;
    set_wallet_setting(&dir, "bk-1", "scanned_height", &marker.to_string());

    // The attach rounds: the scan is held, and the tick drops nothing.
    for round in 1..=2 {
        spv_pump().unwrap_or_else(|e| panic!("held round {round}: {e}"));
        assert_eq!(core.snapshot().sync.uncovered_below, Some(OLD_BASE));
        assert!(side.scan_starts.lock().unwrap().is_empty(), "no scan yet");
        assert!(spv_own_tracked(send), "the attach reloaded the send");
        let dropped = rl_core::spv_tick().expect("the tick runs");
        assert!(
            dropped.is_empty(),
            "held round {round}: nothing is dropped before the scan: {dropped:?}"
        );
        assert_eq!(
            x45b_own_sends_and_held(&dir, "bk-1"),
            (vec!["Pending".to_string()], 1),
            "held round {round}: the send stays pending and its coin held"
        );
        assert!(spv_own_tracked(send));
    }

    // The headers arrive and the scan reaches the tip: the rule is back.
    side.extend_ok.store(true, Ordering::SeqCst);
    for round in 3..=5 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert_eq!(
        wallet_setting(&dir, "bk-1", "scanned_height"),
        Some(TIP.to_string()),
        "the scan has run"
    );
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert_eq!(dropped, vec![send], "unseen for 48 h and not mined");
    let (status, held) = x45b_own_sends_and_held(&dir, "bk-1");
    assert_eq!(status, vec!["Dropped".to_string()]);
    assert_eq!(held, 0, "the drop released the coin");
    assert!(!spv_own_tracked(send));

    core.stop();
}

/// Two peers that refuse every transaction (`BroadcastRejected`). With
/// `relayed_on`, a peer is seen relaying the tx first: the wallet file's row
/// gets a relay count while the broadcast is out, as the X53 driver tests
/// write it. With `locks`, another connection takes the wallet file's write
/// lock while the broadcast is out and keeps it in `lock`.
#[derive(Default)]
struct RefusesAll {
    tried: Mutex<Vec<RawTx>>,
    relayed_on: Option<PathBuf>,
    locks: Option<PathBuf>,
    lock: Mutex<Option<rusqlite::Connection>>,
    /// P6-X56: while the broadcast is out, run this many pump rounds (the
    /// rounds that attach the wallet's ledger).
    pumps_first: u32,
    /// P6-X83: the peers accept the tx instead (the broadcast returns its
    /// txid), after the steps above.
    accepts: bool,
}

impl Broadcaster for RefusesAll {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>>
    {
        self.tried.lock().unwrap().push(tx.clone());
        if let Some(db) = &self.relayed_on {
            let rows = rusqlite::Connection::open(db)
                .expect("a second connection")
                .execute(
                    "UPDATE transactions SET relay_peer_count = 1 WHERE txid = ?1",
                    [tx.txid().as_bytes().to_vec()],
                )
                .expect("the relay count is written");
            assert_eq!(
                rows, 1,
                "the send's row is on the wallet db before it goes out"
            );
        }
        if let Some(db) = &self.locks {
            let conn = rusqlite::Connection::open(db).expect("a second connection");
            conn.execute_batch("BEGIN IMMEDIATE")
                .expect("the second connection takes the write lock");
            *self.lock.lock().unwrap() = Some(conn);
        }
        if self.pumps_first > 0 {
            // Its own thread: the pump builds a runtime of its own.
            let rounds = self.pumps_first;
            std::thread::spawn(move || {
                for round in 1..=rounds {
                    spv_pump().unwrap_or_else(|e| panic!("in-flight round {round}: {e}"));
                }
            })
            .join()
            .expect("the pump rounds ran");
        }
        let (accepts, txid) = (self.accepts, tx.txid());
        Box::pin(async move {
            if accepts {
                return Ok(txid);
            }
            Err(CoreError::BroadcastRejected {
                reason: "tx: bad-txns".into(),
                fee: false,
            })
        })
    }
}

/// A backup with one coin restored while the app runs, and the round that
/// would attach its ledger failed (the wallet db was write-locked, as in
/// scenarios 15 and 19): the wallet `bk-1` is in the slot, unlocked, and the
/// runtime has no ledger for it.
///
/// P6-X56 (X45b-d2 review C2): the peers are wired BEFORE the startup, as
/// `LiveDriver::start_prepared` wires them (a `RecordingBroadcaster` over
/// the P2P layer; `peers` builds that layer from the wallet db's path). The
/// runtime is built at the startup and keeps the broadcaster it finds then:
/// wired later, the runtime held none, `spv_rebroadcast_if_due` could send
/// nothing, and "nothing is sent again" could not fail.
fn x45b_unattached(
    tag: &str,
    peers: impl FnOnce(PathBuf) -> RefusesAll,
) -> (PathBuf, CoreOnly, tokio::runtime::Runtime, Arc<RefusesAll>) {
    let (backup, _) = x45b_backup(tag, false);
    let (dir, core, _side) = hand_over_app(&format!("{tag}-run"), None, TIP);
    let peers = Arc::new(peers(dir.join("main").join("wallets").join("bk-1.sqlite")));
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(peers.clone())))
        .expect("the broadcaster wires");
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_backup(backup, "bk-1".into(), x45b_password()))
        .expect("the backup restores while the app runs");
    // P6-X77-f1 (X77 Fable review C1): the backup came from a SETTLED
    // wallet and the fixture restarts it before attach — its first-scan
    // flag is already clear. Pin that here: these scenarios test the
    // attach window, not the first-scan block (it has its own
    // scenario below).
    set_wallet_setting(&dir, "bk-1", "first_scan_pending", "0");
    let db = dir.join("main").join("wallets").join("bk-1.sqlite");
    let blocker = rusqlite::Connection::open(&db).expect("the second connection opens");
    blocker
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the second connection takes the write lock");
    spv_pump().expect_err("the round fails while the wallet db is write-locked");
    blocker
        .execute_batch("ROLLBACK")
        .expect("the write lock is released");
    drop(blocker);
    rt.block_on(core.unlock(x45b_password()))
        .expect("the wallet unlocks");
    (dir, core, rt, peers)
}

/// Scenario 22 (P6-X45b review C1, money; X53 review C3): **a send the
/// network refused while the ledger was not attached leaves nothing
/// behind.** The record of such a send is on the wallet db (scenario 19),
/// but the undo still went to the runtime, which has no ledger: it wrote
/// nothing and said "done". The Pending row and the hold on the coin
/// stayed, the user was told the send failed, and the next good attach put
/// the row into the rebroadcast registry and sent it again (a double
/// payment if the user had paid again meanwhile). The undo must use the
/// store the record used: no row, the coin free, nothing tracked, nothing
/// sent again after the attach, and the refusal comes back as
/// `BroadcastRejected` (the screens add "Nothing was recorded" and the
/// Priority offer to that one only), since the row is provably gone.
#[test]
fn a_refused_send_before_the_ledger_is_attached_leaves_no_row_and_is_not_sent_again() {
    let (dir, core, rt, peers) = x45b_unattached("x45b-refused", |_| RefusesAll::default());

    let draft = rt
        .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the send drafts");
    let refused = rt.block_on(core.confirm(draft.id, x45b_password()));
    assert!(
        matches!(refused, Err(CoreError::BroadcastRejected { .. })),
        "the row is gone, so the refusal says the send was not recorded: {refused:?}"
    );
    let tried = peers.tried.lock().unwrap().clone();
    assert_eq!(tried.len(), 1, "one broadcast");
    let txid = tried[0].txid();
    let nothing_left = |when: &str| {
        assert_eq!(
            x45b_own_sends_and_held(&dir, "bk-1"),
            (Vec::<String>::new(), 0),
            "{when}: no own row, no held coin"
        );
        assert_eq!(x45b_free_coins(&dir, "bk-1"), 1, "{when}: the coin is free");
        assert!(!spv_own_tracked(txid), "{when}: the send is not tracked");
    };
    nothing_left("after the refusal");

    // The next good attach and the rebroadcast timer: nothing goes out.
    for round in 2..=4 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert_tip_handed_over(&dir, "bk-1");
    let resent = rl_core::spv::spv_rebroadcast_if_due(std::time::Instant::now())
        .expect("the rebroadcast runs");
    assert_eq!(resent, 0, "nothing to rebroadcast");
    assert_eq!(
        peers.tried.lock().unwrap().len(),
        1,
        "nothing is sent again"
    );
    nothing_left("after the attach");
    assert_eq!(
        rt.block_on(core.history(HistoryQuery::default())).len(),
        1,
        "the coin only"
    );
    // The coin can be spent again.
    rt.block_on(core.draft_send(x45b_pay(COIN_SATS * 4 / 5)))
        .expect("the freed coin drafts a new send");

    core.stop();
}

/// Scenario 23 (P6-X45b fix round item 2, a7 G1 / X53 T1 on the db store):
/// **a refused send the network had already shown, ledger not attached,
/// says it may still go through.** A peer relayed the transaction while the
/// broadcast was out, then two peers refused it. The ledger keeps such a
/// row, so the db-store undo must answer "not gone": the error is the
/// "may still go through" text, not `BroadcastRejected` (to which the
/// screens add "Nothing was recorded; you can send again"), and the row and
/// the hold on its coin stay. The attach then tracks it for the rebroadcast.
#[test]
fn a_refused_send_the_network_showed_before_the_attach_keeps_its_row_and_says_so() {
    let (dir, core, rt, peers) = x45b_unattached("x45b-kept", |db| RefusesAll {
        relayed_on: Some(db),
        ..RefusesAll::default()
    });

    let draft = rt
        .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the send drafts");
    match rt.block_on(core.confirm(draft.id, x45b_password())) {
        Err(CoreError::Other(m)) => assert_eq!(
            m,
            format!(
                "{} (tx: bad-txns). {}.",
                rl_core::broadcast::REFUSED_BY_TWO_PEERS,
                rl_core::broadcast::MAY_STILL_GO_THROUGH
            )
        ),
        other => panic!("a kept row is not reported as undone: {other:?}"),
    }
    let txid = peers.tried.lock().unwrap()[0].txid();
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1),
        "the row a peer relayed stays, its coin held"
    );
    let again = rt.block_on(core.draft_send(x45b_pay(COIN_SATS * 4 / 5)));
    assert!(again.is_err(), "the held coin is not offered: {again:?}");

    // The attach: one row, tracked for the rebroadcast and the 48 h rule.
    for round in 2..=4 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert_tip_handed_over(&dir, "bk-1");
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1),
        "the attach keeps the row and the hold"
    );
    assert!(spv_own_tracked(txid), "the attach tracks the kept send");

    // P6-X56 (C2), the positive control for scenarios 22 and 24: the
    // rebroadcast timer does reach these peers. The kept send goes out
    // again (and is refused again, which changes nothing).
    assert_eq!(peers.tried.lock().unwrap().len(), 1, "one broadcast so far");
    let resent = rl_core::spv::spv_rebroadcast_if_due(std::time::Instant::now())
        .expect("the rebroadcast runs");
    assert_eq!(resent, 0, "the peers refuse it again");
    let tried = peers.tried.lock().unwrap().clone();
    assert_eq!(tried.len(), 2, "the rebroadcast re-sent the kept send");
    assert_eq!(tried[1].txid(), txid);
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1),
        "a refused rebroadcast leaves the row and the hold"
    );

    core.stop();
}

/// Scenario 23b (P6-X56, X45b-d2 review C3): **a send refused right after
/// the attach leaves no row in Activity.** The ledger is attached while the
/// send's first broadcast is out; the attach's reload puts the send into the
/// registry, and the attach used to announce it (`TxChanged`, Pending).
/// Two peers then refuse it and the undo removes the row, with only a
/// `BalanceChanged` to follow: the screens kept a Pending row for a send
/// that was gone. A send in flight is not announced by the attach.
#[test]
fn a_send_refused_right_after_the_attach_is_never_announced() {
    let (dir, core, rt, peers) = x45b_unattached("x56-inflight", |_| RefusesAll {
        pumps_first: 3,
        ..RefusesAll::default()
    });
    let mut rx = core.subscribe();

    let draft = rt
        .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the send drafts");
    let refused = rt.block_on(core.confirm(draft.id, x45b_password()));
    assert!(
        matches!(refused, Err(CoreError::BroadcastRejected { .. })),
        "the row is gone, so the refusal says the send was not recorded: {refused:?}"
    );
    assert_tip_handed_over(&dir, "bk-1");
    let txid = peers.tried.lock().unwrap()[0].txid();
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (Vec::<String>::new(), 0),
        "no own row, no held coin"
    );
    assert!(!spv_own_tracked(txid), "the send is not tracked");

    let mut balances = 0;
    let mut announced = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Event::BalanceChanged(_) => balances += 1,
            Event::TxChanged(t) if t.txid == txid => announced.push(t.status),
            _ => {}
        }
    }
    assert!(balances > 0, "the attach and the undo report the balance");
    assert!(
        announced.is_empty(),
        "a send that was undone is never announced: {announced:?}"
    );

    core.stop();
}

/// Scenario 23c (P6-X83, X56 review): **a send in flight at the attach and
/// then accepted shows up once.** The ledger is attached while the send's
/// first broadcast is out; the attach leaves it out of its announcement
/// (scenario 23b) and the accepted broadcast announces it. Exactly one
/// `TxChanged` for it: none would leave Activity stale, two would mean the
/// attach announced a send whose outcome was still open.
#[test]
fn a_send_in_flight_at_the_attach_is_announced_once() {
    let (dir, core, rt, peers) = x45b_unattached("x83-inflight-ok", |_| RefusesAll {
        pumps_first: 3,
        accepts: true,
        ..RefusesAll::default()
    });
    let mut rx = core.subscribe();

    let draft = rt
        .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the send drafts");
    let txid = rt
        .block_on(core.confirm(draft.id, x45b_password()))
        .expect("the peers accept the send");
    assert_tip_handed_over(&dir, "bk-1");
    assert_eq!(peers.tried.lock().unwrap()[0].txid(), txid);
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1").0,
        vec!["Pending".to_string()],
        "the send's row stays"
    );
    assert!(spv_own_tracked(txid), "the send is tracked");

    let mut announced = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::TxChanged(t) = ev
            && t.txid == txid
        {
            announced.push(t.status);
        }
    }
    assert_eq!(
        announced.len(),
        1,
        "a send in flight at the attach is announced once: {announced:?}"
    );

    core.stop();
}

/// Scenario 24 (P6-X45b review C1, the failed-write leg): **an undo that
/// could not be written while the ledger was not attached is tried again
/// after the attach.** Two peers refuse the send and the wallet file is
/// write-locked, so the db-store undo fails: the row and the hold stay and
/// the refusal says the payment may still go through. The undo stays
/// queued. A put-back on a runtime that still has no ledger must not
/// settle it (that runtime can neither undo nor read the row; it would
/// only forget the id, and the attach's reload would then send the
/// transaction again). After the attach the queued undo removes the row.
#[test]
fn a_failed_undo_before_the_ledger_is_attached_is_retried_after_the_attach() {
    let (dir, core, rt, peers) = x45b_unattached("x45b-busy", |db| RefusesAll {
        locks: Some(db),
        ..RefusesAll::default()
    });

    let draft = rt
        .block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the send drafts");
    match rt.block_on(core.confirm(draft.id, x45b_password())) {
        Err(CoreError::Other(m)) => assert!(
            m.ends_with(&format!("{}.", rl_core::broadcast::MAY_STILL_GO_THROUGH)),
            "a failed undo is not reported as undone: {m}"
        ),
        other => panic!("a failed undo is not reported as undone: {other:?}"),
    }
    let txid = peers.tried.lock().unwrap()[0].txid();
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1),
        "the undo's write failed: the record is still there"
    );

    // A round whose attach fails again (the file is still locked): its
    // put-back leaves the queued undo alone.
    spv_pump().expect_err("the round fails while the wallet db is write-locked");
    let lock = peers.lock.lock().unwrap().take().expect("the lock is held");
    lock.execute_batch("ROLLBACK")
        .expect("the write lock is released");
    drop(lock);

    // The attach, then its put-back: the row is undone and nothing goes out.
    // P6-X83 (X56 review): the attach leaves the queued undo's send out of
    // its announcement, so Activity never shows a row the put-back removes.
    let mut rx = core.subscribe();
    for round in 3..=5 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    let mut announced = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::TxChanged(t) = ev
            && t.txid == txid
        {
            announced.push(t.status);
        }
    }
    assert!(
        announced.is_empty(),
        "a send whose undo is queued is never announced: {announced:?}"
    );
    assert_tip_handed_over(&dir, "bk-1");
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (Vec::<String>::new(), 0),
        "the queued undo removed the row and the hold"
    );
    assert_eq!(x45b_free_coins(&dir, "bk-1"), 1, "the coin is free");
    assert!(!spv_own_tracked(txid), "the send is not tracked");
    let resent = rl_core::spv::spv_rebroadcast_if_due(std::time::Instant::now())
        .expect("the rebroadcast runs");
    assert_eq!(resent, 0, "nothing to rebroadcast");
    assert_eq!(
        peers.tried.lock().unwrap().len(),
        1,
        "nothing is sent again"
    );

    core.stop();
}

/// P6-X77-f1 (X77 Fable review C1-C2): **the first-scan block reads the
/// saved per-wallet flag, not the live sync line.** A mnemonic restore
/// writes the flag; the round that fails to attach the wallet (as in
/// scenario 19) settles nothing, so a send is refused from the flag while
/// the first scan still runs; the one settled steady round the runtime
/// declares clears the flag to its settled marker (`rl sync` reaches that
/// point), and the same send drafts again. Both the refusal and the
/// release are on the saved bit.
#[test]
fn a_first_scan_pending_flag_refuses_until_the_settle_round_clears_it() {
    let payee = mnemonic_first_address("x77f1-probe");
    let coin = pay_tx(&payee, 46);
    let (dir, core, _side) = hand_over_app("x77f1-flag", Some((coin, TIP - 5)), TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = restore_while_running(&core, "src-1", BIRTHDAY);
    assert_eq!(
        wallet_setting(&dir, "src-1", "first_scan_pending").as_deref(),
        Some("1"),
        "the restore writes the flag"
    );

    // The round that would attach the wallet fails (the db is write-locked,
    // as in scenario 19): nothing settles, the flag stays.
    let db = dir.join("main").join("wallets").join("src-1.sqlite");
    let blocker = rusqlite::Connection::open(&db).expect("the second connection opens");
    blocker
        .execute_batch("BEGIN IMMEDIATE")
        .expect("the second connection takes the write lock");
    spv_pump().expect_err("the round fails while the wallet db is write-locked");
    blocker
        .execute_batch("ROLLBACK")
        .expect("the write lock is released");
    drop(blocker);

    rt.block_on(core.unlock(x45b_password()))
        .expect("the wallet unlocks");
    let refused = rt.block_on(core.draft_send(x45b_pay(COIN_SATS / 4)));
    assert!(
        matches!(refused, Err(CoreError::FirstScanPending)),
        "the flag-set wallet refuses from the saved bit, {refused:?}"
    );
    assert_eq!(
        wallet_setting(&dir, "src-1", "first_scan_pending").as_deref(),
        Some("1"),
        "the refusal clears nothing"
    );

    // The good rounds: the scan settles, and the one settled steady round
    // the runtime declares clears the flag to its settled marker.
    for round in 2..=8 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
        if wallet_setting(&dir, "src-1", "first_scan_pending").as_deref() == Some("0") {
            break;
        }
    }
    assert_eq!(
        wallet_setting(&dir, "src-1", "first_scan_pending").as_deref(),
        Some("0"),
        "the settle round cleared the flag"
    );
    rt.block_on(core.draft_send(x45b_pay(COIN_SATS / 4)))
        .expect("the settled wallet drafts the same send again");
    core.stop();
}

// ---- P6-X80 ----
// An OLD backup's unconfirmed own sends are not re-sent until the user
// says so, and a reloaded send waits for a mempool look before the 48 h
// drop.

/// Three days: an own send this old in a backup was dropped by the 48 h
/// rule on the copy the backup came from (if no block took it).
const X80_AGE: i64 = 3 * 24 * 60 * 60;

/// An app at [`TIP`] (wallet-less startup done, the [`TakesAll`] peers
/// wired before it, so the runtime holds them) that restored a backup whose
/// unmined own send was made `aged_secs` ago, then ran the attach rounds.
fn x80_restored(
    tag: &str,
    aged_secs: i64,
) -> (
    PathBuf,
    CoreOnly,
    tokio::runtime::Runtime,
    Arc<TakesAll>,
    Txid,
) {
    let (backup, send) = x80_backup(tag, true, aged_secs);
    let send = send.expect("the backup holds an unmined own send");
    let (dir, core, _side) = hand_over_app(&format!("{tag}-run"), None, TIP);
    let peers = x45b_broadcaster();
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_backup(backup, "bk-1".into(), x45b_password()))
        .expect("the backup restores while the app runs");
    (dir, core, rt, peers, send)
}

/// The attach rounds, then the steady rebroadcast; returns what it sent.
fn x80_attach_and_rebroadcast(peers: &TakesAll, send: Txid) -> Vec<Txid> {
    for round in 1..=3 {
        spv_pump().unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert!(spv_own_tracked(send), "the attach tracks the backup's send");
    rl_core::spv::spv_rebroadcast_if_due(std::time::Instant::now()).expect("the rebroadcast runs");
    peers.sent.lock().unwrap().iter().map(RawTx::txid).collect()
}

/// Scenario 25 (P6-X80 item 1, money): **an old backup's unconfirmed send
/// is not sent again until the user says "Send again".** The backup holds
/// an own send made three days ago. On the copy it came from, that send was
/// dropped by the 48 h rule, and the user may have paid again since; the
/// restored copy re-sent it at its first steady round, and if its coins
/// were still unspent it could confirm and pay twice. The restore now asks
/// (`held_sends`: how many, and since when) and the rebroadcast holds the
/// send until the answer. The 48 h drop waits for the answer too (X80
/// review C1): the send is due for it the moment it is reloaded, so the
/// first tick after the attach rounds dropped it, seconds after the
/// restore, and "Send again" then sent nothing. "Send again" needs the
/// unlocked wallet; it re-sends at once, and the send gets a fresh 48 h
/// clock (the next tick keeps it).
#[test]
fn an_old_backups_unconfirmed_send_is_not_sent_again_until_the_user_says_so() {
    let (dir, core, rt, peers, send) = x80_restored("x80-ask", X80_AGE);

    let asked = rt
        .block_on(core.held_sends())
        .expect("the question reads")
        .expect("the old send is held: the user is asked");
    assert_eq!(asked.count, 1, "one held send");
    let now = i64::try_from(now_secs()).expect("the clock fits");
    assert!(
        asked.since <= now - 48 * 60 * 60 && asked.since > now - X80_AGE - 3600,
        "the date is the send's own: {} (now {now})",
        asked.since
    );

    let sent = x80_attach_and_rebroadcast(&peers, send);
    assert!(sent.is_empty(), "the held send is not sent again: {sent:?}");
    // The driver's order: the round's tick. The scan is at the tip and the
    // mempool was looked at; the send is unseen for 48 h.
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert!(
        dropped.is_empty(),
        "an unanswered held send is not dropped: {dropped:?}"
    );
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1),
        "the send stays pending, its coin held"
    );
    assert_eq!(
        rt.block_on(core.held_sends())
            .expect("the question reads")
            .map(|h| h.count),
        Some(1),
        "the question stays until it is answered"
    );

    // "Send again" from the locked wallet (as a restore leaves it) is refused.
    let locked = rt.block_on(core.answer_held_sends(true));
    assert!(
        matches!(locked, Err(CoreError::WalletLocked)),
        "Send again needs the unlocked wallet: {locked:?}"
    );
    let sent = peers.sent.lock().unwrap().len();
    assert_eq!(sent, 0, "a refused answer sends nothing");

    rt.block_on(core.unlock(x45b_password()))
        .expect("the wallet unlocks");
    rt.block_on(core.answer_held_sends(true))
        .expect("Send again is taken");
    assert_eq!(
        rt.block_on(core.held_sends()).expect("the question reads"),
        None,
        "answered: nothing is asked any more"
    );
    let resent = rl_core::spv::spv_rebroadcast_if_due(std::time::Instant::now())
        .expect("the rebroadcast runs");
    assert_eq!(resent, 1, "the send goes out again at once");
    let sent: Vec<Txid> = peers.sent.lock().unwrap().iter().map(RawTx::txid).collect();
    assert_eq!(sent, vec![send]);

    // A fresh 48 h clock: the next tick does not drop the send just re-sent.
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert!(dropped.is_empty(), "the re-sent send is kept: {dropped:?}");
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1)
    );

    core.stop();
}

/// Scenario 26 (P6-X80 item 1, the default): **"Don't send" keeps an old
/// backup's send from going out, and the 48 h rule then drops it.** Until
/// the answer, the tick keeps the send and its coin (X80 review C1: the
/// question must still be there when the user unlocks). The answer works
/// on the locked wallet and is kept in the wallet file (a restart does not
/// ask again or re-send). The send stays unconfirmed until the next tick's
/// drop, which frees its coin as for any send unseen for 48 h.
#[test]
fn dont_send_keeps_an_old_backups_send_from_going_out() {
    let (dir, core, rt, peers, send) = x80_restored("x80-keep", X80_AGE);

    let sent = x80_attach_and_rebroadcast(&peers, send);
    assert!(sent.is_empty(), "the held send is not sent: {sent:?}");
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert!(
        dropped.is_empty(),
        "nothing is dropped before the answer: {dropped:?}"
    );
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Pending".to_string()], 1),
        "the question waits: the send stays pending, its coin held"
    );

    rt.block_on(core.answer_held_sends(false))
        .expect("Don't send is taken on the locked wallet");
    assert_eq!(
        rt.block_on(core.held_sends()).expect("the question reads"),
        None,
        "answered: nothing is asked any more"
    );
    let kept = wallet_setting(&dir, "bk-1", "old_sends_hold").unwrap_or_default();
    assert!(
        kept.starts_with("keep "),
        "the answer is in the wallet file: {kept:?}"
    );

    // Answered, ten minutes on: still nothing is sent.
    let later = std::time::Instant::now() + std::time::Duration::from_secs(11 * 60);
    rl_core::spv::spv_rebroadcast_if_due(later).expect("the rebroadcast runs");
    assert!(peers.sent.lock().unwrap().is_empty(), "never sent again");

    // The scan is at the tip and the mempool was looked at: the 48 h rule.
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert_eq!(dropped, vec![send], "unseen for 48 h and not mined");
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Dropped".to_string()], 0),
        "the drop released the coin"
    );

    core.stop();
}

/// Scenario 27 (P6-X80 item 1, must not change): **a recent backup's
/// unconfirmed send is sent again as before, with no question.**
#[test]
fn a_recent_backups_unconfirmed_send_is_sent_again_without_a_question() {
    let (dir, core, rt, peers, send) = x80_restored("x80-young", 0);

    assert_eq!(
        rt.block_on(core.held_sends()).expect("the question reads"),
        None,
        "a send younger than 48 h is not asked about"
    );
    assert_eq!(wallet_setting(&dir, "bk-1", "old_sends_hold"), None);
    let sent = x80_attach_and_rebroadcast(&peers, send);
    assert_eq!(sent, vec![send], "the restored copy keeps sending it");

    core.stop();
}

/// Scenario 28 (P6-X80 item 2, X45b-d1 review C2, money): **a reloaded send
/// older than 48 h is not dropped before a mempool look with the wallet's
/// watch.** The backup's resume point is at the tip, so the appear scan has
/// nothing to wait for; but the attach round's mempool step ran with the
/// old, empty watch, before the attach. The same round's tick dropped the
/// send: peers may still relay it, its coin was freed, and a second payment
/// could spend it while the first still confirms. The drop now waits for
/// the next round's mempool look (a round whose mempool step fails is no
/// look); then the 48 h rule applies (these peers never show the send).
#[test]
fn a_reloaded_old_send_is_not_dropped_before_a_mempool_look() {
    let (backup, send) = x45b_backup("x80-look", true);
    let send = send.expect("the backup holds an unmined own send");
    let (dir, core, side) = hand_over_app("x80-look-run", None, TIP);
    spv_startup().expect("the wallet-less startup reaches its steady state");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_backup(backup, "bk-1".into(), x45b_password()))
        .expect("the backup restores while the app runs");
    // The send was made three days ago (after the restore: no hold).
    let db = dir.join("main").join("wallets").join("bk-1.sqlite");
    let aged = rusqlite::Connection::open(&db)
        .expect("the wallet file opens")
        .execute(
            "UPDATE transactions SET time = time - ?1 WHERE is_own = 1",
            [X80_AGE],
        )
        .expect("the send's time is moved back");
    assert_eq!(aged, 1, "one own send");
    let pending = || {
        assert_eq!(
            x45b_own_sends_and_held(&dir, "bk-1"),
            (vec!["Pending".to_string()], 1),
            "the send stays pending and its coin held"
        );
    };

    // The attach round: the scan is at the tip, no mempool look yet.
    spv_pump().expect("the round that attaches the wallet");
    assert_tip_handed_over(&dir, "bk-1");
    assert_eq!(
        wallet_setting(&dir, "bk-1", "scanned_height"),
        Some(TIP.to_string()),
        "the scan has nothing to wait for"
    );
    assert!(spv_own_tracked(send), "the attach reloaded the send");
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert!(
        dropped.is_empty(),
        "the attach round drops nothing: {dropped:?}"
    );
    pending();

    // A round whose mempool step fails is no look.
    side.mempool_fails.store(true, Ordering::SeqCst);
    spv_pump().expect("a round without a mempool look");
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert!(dropped.is_empty(), "no look, no drop: {dropped:?}");
    pending();

    // The next round looks (the peers do not show the send): the rule is back.
    side.mempool_fails.store(false, Ordering::SeqCst);
    spv_pump().expect("a round with a mempool look");
    let dropped = rl_core::spv_tick().expect("the tick runs");
    assert_eq!(dropped, vec![send], "unseen for 48 h and not mined");
    assert_eq!(
        x45b_own_sends_and_held(&dir, "bk-1"),
        (vec!["Dropped".to_string()], 0),
        "the drop released the coin"
    );

    core.stop();
}

// P6-X63a: the fast path for every import source (WIF, dumpwallet file,
// xpub), on this module's scripted side and fake Electrum.
mod fast_import;
