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
//!    against, so the first scan starts exactly at the store's base and
//!    the live side's "range below … was not scanned" clamp warning is
//!    unreachable.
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
    Core, CoreConfig, CreateWallet, HistoryQuery, RestoreSource, RestoreWallet, SecretString,
    SyncPhase,
};
use rl_core::spv::{ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvSide};
use rl_core::{Address, Chain, set_spv_side, spv_startup};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::{checkpoint_at_or_below, shared_store::SharedStore};
use rl_spv::store::Store;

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
fn time_at(h: u64) -> u32 {
    (T0 + (h - COVER) * 60) as u32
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
}

impl SpvSide for RestoreSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        // The header pass is where the live side extends the store down
        // (P5-FX-016a): when the requested cover resolves below the
        // current base, fetch `[cover..base)` and swap. The script
        // decides whether that lands this round.
        if let Some(cover) = self.pending_cover.lock().unwrap().take()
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
        }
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
        if let Some((tx, height)) = &self.coin
            && !self.coin_emitted.swap(true, Ordering::SeqCst)
            && *height >= start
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
        Vec::new()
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
        password: SecretString::new("pw".to_string()),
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
    let core = match Arc::try_unwrap(core) {
        Ok(c) => c,
        Err(_) => panic!("an Arc<Core> handle is still held"),
    };
    rt.block_on(core.shutdown());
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
        password: SecretString::new("pw".to_string()),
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

    let core = match Arc::try_unwrap(core) {
        Ok(c) => c,
        Err(_) => panic!("an Arc<Core> handle is still held"),
    };
    rt.block_on(core.shutdown());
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
    rt.block_on(core.create_wallet(CreateWallet {
        name: "created-1".into(),
        password: SecretString::new("pw".to_string()),
        passphrase: None,
    }))
    .expect("create lands");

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
    assert_eq!(
        wallet_setting(&dir, "created-1", "birthday"),
        None,
        "a created wallet has no birthday"
    );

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
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![scan_from]);
    assert_eq!(
        wallet_setting(&dir, "created-1", "scanned_height"),
        Some(TIP.to_string())
    );

    let core = match Arc::try_unwrap(core) {
        Ok(c) => c,
        Err(_) => panic!("an Arc<Core> handle is still held"),
    };
    rt.block_on(core.shutdown());
}
