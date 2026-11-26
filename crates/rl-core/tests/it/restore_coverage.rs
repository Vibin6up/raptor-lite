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
    Core, CoreConfig, CreateWallet, HistoryQuery, RestoreSource, RestoreWallet, SecretString,
    SyncPhase,
};
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, PumpRound, PumpScanBatch, ScanPhase, SpvError, SpvEvent,
    SpvSide, spv_pump,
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

    fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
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
        if let Some(scanned) = resume
            && scanned < TIP
            && scanned + 1 >= self.store_base()
        {
            let ph = self
                .scan(&WatchSet::default(), scanned + 1)
                .expect("the scripted scan never fails");
            scan.push(PumpScanBatch {
                events: ph.events,
                resume: ph.scanned,
            });
        }
        PumpRound {
            head,
            scan,
            tail: Vec::new(),
        }
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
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
        tip_hash: hashes[(TIP - COVER) as usize],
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
