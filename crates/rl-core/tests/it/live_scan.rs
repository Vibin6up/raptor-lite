//! P3-B4-7 acceptance (fake side): the scan start height and the gap-growth
//! rescan (PLAN §5.4, spec 13).
//!
//! - `scan_start_*` — a runtime with a wallet db resumes from
//!   `scanned_height + 1`; a restored wallet starts at 1; a created wallet
//!   starts at its network's newest checkpoint; an import's `birthday`
//!   resolves to the highest stored header with `time ≤ birthday` (beating
//!   `scan_from`).
//! - `payment_past_first_gap_window_triggers_rescan_and_is_found` — a
//!   delivered payment to a used index extends the gap window, so the scan
//!   runs again from the same start and finds a payment that sat just past
//!   the first window; `scanned_height` is persisted after the clean scan.
//! - `interrupted_*` (P4-A6-2) — a scripted scan interrupted after batch 2
//!   resumes at batch 3 with no duplicate rows, and its final ledger equals
//!   an uninterrupted run.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::{Core, CoreConfig, CreateWallet, SecretString};
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanBatch, ScanPhase, SpvError, SpvEvent, SpvRuntime,
    SpvSide, WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::scanner::p2pkh_hash160;
use rl_spv::store::Store;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};
use tokio::sync::broadcast;

use crate::core_guard::CoreOnly;

// ---------------------------------------------------------------------------
// fakes

/// An SPV side that records every `(watch, start)` pair each scan call saw
/// and delivers queued payment txs whose P2PKH payee is in the watch set of
/// *that* call — the BIP37 filtering semantics the growth loop relies on.
#[derive(Clone)]
struct ScanSide {
    inner: Arc<Mutex<ScanSideState>>,
}

struct ScanSideState {
    scans: Vec<(WatchSet, u64)>,
    delivered: Vec<Txid>,
    queued: Vec<RawTx>,
}

impl ScanSide {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ScanSideState {
                scans: Vec::new(),
                delivered: Vec::new(),
                queued: Vec::new(),
            })),
        }
    }

    fn queue_payment(&self, payee: &Hash160, tag: u8) -> Txid {
        let tx = pay_tx(payee, tag);
        let id = tx.txid();
        self.inner.lock().unwrap().queued.push(tx);
        id
    }

    fn scan_calls(&self) -> Vec<(usize, u64)> {
        self.inner
            .lock()
            .unwrap()
            .scans
            .iter()
            .map(|(w, s)| (w.hash160s.len(), *s))
            .collect()
    }

    fn delivered(&self) -> Vec<Txid> {
        self.inner.lock().unwrap().delivered.clone()
    }
}

impl SpvSide for ScanSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 100,
            hash: Hash256::of(&[1u8; 32]),
            pow_verified_through: 100,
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

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(100),
            live: true,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        let mut s = self.inner.lock().unwrap();
        s.scans.push((watch.clone(), start));
        let mut events = Vec::new();
        let mut i = 0;
        while i < s.queued.len() {
            let payees = s.queued[i]
                .outputs
                .iter()
                .filter_map(|o| p2pkh_hash160(&o.script))
                .collect::<Vec<_>>();
            if payees.iter().any(|p| watch.hash160s.contains(p)) {
                let tx = s.queued.remove(i);
                events.push({
                    let __x162 = tx.clone();
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        block_hash: Hash256::of(&[9u8; 32]),
                        height: 40,
                    }
                });
                s.delivered.push(tx.txid());
            } else {
                i += 1;
            }
        }
        Ok(ScanPhase {
            scanned: 100,
            events,
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase::default())
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// Fake wallet with real gap-policy arithmetic: a `mark_paid` for an index
/// inside the current window extends it to `max(gap, index + gap)`.
#[derive(Clone)]
struct GapWallet {
    inner: Arc<Mutex<GapWalletState>>,
}

struct GapWalletState {
    gap: u32,
    used_external: Vec<u32>,
}

impl GapWallet {
    fn new(gap: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(GapWalletState {
                gap,
                used_external: Vec::new(),
            })),
        }
    }

    /// The h160 of external index `i` (`i` in the low byte fills 20 bytes).
    fn address_at(i: u32) -> Hash160 {
        Hash160::of(&[i as u8; 20])
    }
}

impl WalletWatch for GapWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        let s = self.inner.lock().unwrap();
        let end = s.frontier();
        let hash160s: Vec<Hash160> = (0..end).map(Self::address_at).collect();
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
        // Resolve the paid h160 to its external index and mark it used —
        // that is what pushes the frontier out.
        let idx = (0..u8::MAX as u32).find(|&i| &Self::address_at(i) == hash);
        if let Some(idx) = idx {
            self.mark_used(false, idx)?;
        }
        Ok(())
    }
}

impl GapWalletState {
    fn frontier(&self) -> u32 {
        let m = self.used_external.last().copied();
        match m {
            Some(m) => m.saturating_add(self.gap),
            None => self.gap,
        }
    }
}

// ---------------------------------------------------------------------------
// helpers

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-b47-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn p2pkh_script(h: &Hash160) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// A synthetic payment paying 1 RTM to the P2PKH `payee`; `tag` keeps the
/// txid distinct.
fn pay_tx(payee: &Hash160, tag: u8) -> RawTx {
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
            value: 100_000_000,
            script: p2pkh_script(payee),
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// A fresh wallet db (through B1's `Ledger::create`) with `settings`
/// pre-seeded, plus the db path for [`SpvRuntime::with_wallet_db`].
fn make_wallet_db(tag: &str, settings: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    Ledger::create(&path, Params::REGTEST).unwrap();
    let db = WalletDb::open(&path).unwrap();
    for (k, v) in settings {
        db.settings_set(k, v).unwrap();
    }
    drop(db);
    (dir, path)
}

/// A chain directory whose `headers.dat` holds `times.len()` consecutive
/// headers at heights `base .. base+n`, with `time = times[0] + i`.
fn make_chain_dir(tag: &str, base: u64, times: &[u32]) -> PathBuf {
    let dir = temp_dir(tag);
    let mut store = Store::open_cold(&dir, base).unwrap();
    let mut prev = Hash256::ZERO;
    for (i, t) in times.iter().enumerate() {
        let h = BlockHeader {
            version: 0,
            prev_block: prev,
            merkle_root: Hash256::of(&[i as u8; 32]),
            time: *t,
            bits: 0,
            nonce: 0,
        };
        store.append(&h).unwrap();
        prev = h.hash();
    }
    store.dat.flush().unwrap();
    drop(store);
    dir
}

fn clock_fixed(v: u64) -> Box<dyn Fn() -> u64 + Send> {
    Box::new(move || v)
}

fn status_is(path: &Path, txid: &Txid, want: TxStatus) {
    let l = Ledger::open(path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    assert_eq!(l.status_of(txid).unwrap().unwrap(), want);
}

/// Register a derived address in the ledger's `addresses` table so a
/// payment to it is recorded (relevance check in `LedgerEvent::Mined`).
fn note_address(ledger: &Ledger, h: &Hash160, index: u32) {
    let addr = Address::p2pkh(*h).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address)\
             VALUES (0, 0, ?1, ?2)",
            rusqlite::params![index as i64, addr],
        )
        .unwrap();
}

/// Run a full startup against a `ScanSide` with `wallet_db`/`chain_dir`
/// wiring and return the recorded scan `(watch_len, start)` calls.
fn run_startup(
    chain: Chain,
    side: Arc<ScanSide>,
    wallet: impl WalletWatch,
    wallet_db: Option<PathBuf>,
    chain_dir: Option<PathBuf>,
    ledger: Option<Ledger>,
) -> Vec<(usize, u64)> {
    let (tx, _rx) = broadcast::channel::<rl_core::api::Event>(64);
    let mut rt = SpvRuntime::new(chain, side.clone(), None, tx, clock_fixed(0), ledger)
        .with_wallet_db(wallet_db);
    if let Some(dir) = chain_dir {
        rt = rt.with_chain_dir(dir);
    }
    rt.startup(&wallet).unwrap();
    side.scan_calls()
}

// ---------------------------------------------------------------------------
// scan start heights (card item 3)

#[test]
fn scan_start_restored_wallet_starts_at_one() {
    let (_dir, db) = make_wallet_db("restored", &[("scan_from", "1")]);
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(Chain::Regtest, side.clone(), wallet, Some(db), None, None);
    assert_eq!(calls, vec![(50, 1)], "a restore scans from height 1");
}

#[test]
fn scan_start_created_wallet_starts_at_newest_checkpoint() {
    let cp = rl_spv::params::MAINNET.newest_checkpoint_height;
    assert!(cp > 1, "the mainnet table carries a real newest checkpoint");
    let (_dir, db) = make_wallet_db("created", &[("scan_from", &cp.to_string())]);
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(Chain::Mainnet, side.clone(), wallet, Some(db), None, None);
    assert_eq!(
        calls,
        vec![(50, cp)],
        "a created wallet scans from its newest checkpoint"
    );
}

#[test]
fn scan_start_resumes_after_last_clean_scan() {
    // `scanned_height` wins over `scan_from`: the next start is +1.
    let (_dir, db) = make_wallet_db("resumed", &[("scanned_height", "42"), ("scan_from", "1")]);
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(Chain::Regtest, side.clone(), wallet, Some(db), None, None);
    assert_eq!(
        calls,
        vec![(50, 43)],
        "resume = scanned_height + 1, above scan_from"
    );
}

#[test]
fn scan_start_birthday_beats_scan_from() {
    // Headers at 10..19 with times 100..109: birthday 105 resolves to the
    // highest stored header with time ≤ 105 → height 15 — and beats the
    // persisted `scan_from`.
    let chain_dir = make_chain_dir(
        "bday",
        10,
        &[100, 101, 102, 103, 104, 105, 106, 107, 108, 109],
    );
    let (_dir, db) = make_wallet_db("bday-wdb", &[("birthday", "105"), ("scan_from", "1")]);
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(
        Chain::Regtest,
        side.clone(),
        wallet,
        Some(db),
        Some(chain_dir),
        None,
    );
    assert_eq!(
        calls,
        vec![(50, 15)],
        "birthday resolves to the newest header with time ≤ birthday"
    );
}

#[test]
fn scan_start_without_wallet_db_keeps_ledger_fallback() {
    // No wallet db at all: the pre-P3-B4-7 fallback (no utxos ⇒ newest
    // embedded checkpoint, clamped to 1) still applies. Regtest's
    // checkpoint table is empty (newest_checkpoint_height == 0), so the
    // clamp yields 1 — mirrors scan_start's fallback in spv.rs.
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(Chain::Regtest, side.clone(), wallet, None, None, None);
    let expected = 1u64;
    assert_eq!(calls, vec![(50, expected)]);
}

#[tokio::test]
async fn created_wallet_scans_from_its_birthday() {
    // P6-A2n (a): a brand-new wallet's birthday IS its creation —
    // persisted at creation as the creation time minus the two-hour
    // TIMESTAMP_WINDOW. Against a mainnet-paced chain (120 s blocks)
    // whose tip is the creation moment, the start resolves to the
    // newest header with `time ≤ birthday` — two hours before the tip,
    // ~60 blocks back — so the first scan covers fewer than 100
    // blocks, not the whole checkpoint → tip range (13.8k blocks, 28
    // batches pre-fix). Fails on main twice over: `create_wallet`
    // writes no `birthday`, and the start falls through to `scan_from`
    // (1460000).
    let dir = temp_dir("a2n-created");
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Mainnet,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));
    let t0 = now_secs();
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    core.stop();
    let t1 = now_secs();

    // The creation time minus two hours is persisted as the birthday...
    let wdb = dir.join("main").join("wallets").join("w.sqlite");
    let stored = WalletDb::open(&wdb)
        .unwrap()
        .settings_get("birthday")
        .unwrap();
    let birth = stored
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            panic!("create_wallet did not persist a `birthday` setting (stored {stored:?})")
        });
    assert!(
        birth >= t0.saturating_sub(7_200) && birth <= t1.saturating_sub(7_200),
        "the persisted birthday is the creation time − 2 h \
         (stored {birth}, created in [{t0}, {t1}])"
    );

    // ...so against a chain whose tip is the creation moment, the start
    // is the header at the birthday: 60 blocks below the tip (fewer
    // than 100, not 1460000 → tip).
    let t0hdr = birth.saturating_sub(4_680); // header 40 carries time == birth
    let times: Vec<u32> = (0..100u32)
        .map(|i| (t0hdr + (i * 120) as u64) as u32)
        .collect();
    let chain_dir = make_chain_dir("a2n-created-hdr", 1, &times);
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(
        Chain::Mainnet,
        side.clone(),
        wallet,
        Some(wdb),
        Some(chain_dir),
        None,
    );
    assert_eq!(
        calls,
        vec![(50, 40)],
        "a created wallet scans from its birthday height (~60 blocks < 100), not the checkpoint"
    );
}

#[tokio::test]
async fn created_wallet_with_an_ahead_clock_still_scans_the_first_payment() {
    // P6-A2n (a-margin): the −2 h margin is what keeps a created
    // wallet's birthday safe when the creating clock ran AHEAD. The
    // clock read `clock` at creation, so the TRUE creation sat one
    // hour earlier; a payment mined 1 minute after the true creation
    // must still sit at/after the birthday-resolved start. Without the
    // margin (a birthday written as the raw clock reading) the start
    // would resolve at the tip and miss the payment forever.
    let dir = temp_dir("a2n-clock");
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Mainnet,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    core.stop();

    // The fast clock's reading at creation = stored birthday + 2 h.
    let wdb = dir.join("main").join("wallets").join("w.sqlite");
    let stored = WalletDb::open(&wdb)
        .unwrap()
        .settings_get("birthday")
        .unwrap();
    let birth = stored
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            panic!("create_wallet did not persist a `birthday` setting (stored {stored:?})")
        });
    let clock = birth + 7_200;
    let true_creation = clock.saturating_sub(3_600);
    assert_eq!(
        true_creation,
        birth + 3_600,
        "the true creation sits 1 h before the clock reading"
    );

    // A 120-s-spaced chain from the birthday to the clock reading (the
    // tip). The payment (true creation + 60 s) lands in the first block
    // that closes after it: height 71, time birth + 3720 (= true
    // creation + 120; height 70 closes exactly AT the true creation).
    const PAYMENT_H: u64 = 71;
    assert!(
        birth + 3_720 > true_creation + 60,
        "block 71 closes after the payment arrives (1 min after the true creation)"
    );
    let times: Vec<u32> = (0..61u32)
        .map(|i| (birth + (i * 120) as u64) as u32)
        .collect();
    let chain_dir = make_chain_dir("a2n-clock-hdr", 40, &times);
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(
        Chain::Mainnet,
        side.clone(),
        wallet,
        Some(wdb),
        Some(chain_dir.clone()),
        None,
    );
    assert_eq!(
        calls,
        vec![(50, 40)],
        "the birthday (true creation − 1 h) resolves 1 h before the payment"
    );
    assert!(
        calls[0].1 <= PAYMENT_H,
        "the payment at height {PAYMENT_H} (mined 1 min after the true creation) \
         is inside the first scan (start {})",
        calls[0].1
    );

    // Counterfactual: a birthday written as the raw clock reading (no
    // margin) resolves to the tip — past the payment, which the scan
    // then never reaches again.
    let (raw_dir, raw_db) = make_wallet_db(
        "a2n-clock-raw",
        &[("birthday", &clock.to_string()), ("scan_from", "1460000")],
    );
    drop(raw_dir);
    let side2 = Arc::new(ScanSide::new());
    let calls2 = run_startup(
        Chain::Mainnet,
        side2,
        GapWallet::new(50),
        Some(raw_db),
        Some(chain_dir.clone()),
        None,
    );
    assert_eq!(
        calls2,
        vec![(50, 100)],
        "a raw-now birthday resolves to the tip (100 > {PAYMENT_H}): the payment is missed"
    );
}

#[test]
fn young_birthday_starts_a_month_before_the_tip() {
    // P6-A2n (b): a restore whose birthday is a month younger than the
    // store's tip still starts at its month — the highest stored header
    // not newer than the birthday — even though `scan_from = 1` asks for
    // genesis. 3000 hourly blocks (≈125 days); birthday = tip time − 30 d.
    const T0: u32 = 1_700_000_000;
    let times: Vec<u32> = (0..3000u32).map(|i| T0 + i * 3600).collect();
    let chain_dir = make_chain_dir("a2n-young", 1, &times);
    let birthday = T0 + 2999 * 3600 - 30 * 24 * 3600;
    let (_dir, db) = make_wallet_db(
        "a2n-young-wdb",
        &[("birthday", &birthday.to_string()), ("scan_from", "1")],
    );
    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let calls = run_startup(
        Chain::Regtest,
        side.clone(),
        wallet,
        Some(db),
        Some(chain_dir),
        None,
    );
    // T0 + 2279 h → the highest header with time ≤ birthday is 1 + 2279.
    assert_eq!(
        calls,
        vec![(50, 2280)],
        "a 1-month-old birthday starts at its month, beating scan_from"
    );
}

// ---------------------------------------------------------------------------
// gap growth rescan (card item 4)

#[test]
fn payment_past_first_gap_window_triggers_rescan_and_is_found() {
    // Initial window 0..50. A payment to index 40 is delivered by the
    // first pass and marks index 40 used → the window extends to 0..90.
    // The rescan (same start) then delivers a payment to index 60 — past
    // the first window — into the real ledger.
    let (wallet_dir, db_path) = make_wallet_db("growth", &[("scan_from", "7")]);
    let ledger_path = wallet_dir.join("wallet.sqlite");
    let ledger = Ledger::open(&ledger_path, Params::REGTEST).unwrap();

    let side = Arc::new(ScanSide::new());
    let wallet = GapWallet::new(50);
    let in_window = GapWallet::address_at(40); // delivered on pass 1
    let past_window = GapWallet::address_at(60); // past 0..50, found on pass 2
    note_address(&ledger, &in_window, 40);
    note_address(&ledger, &past_window, 60);
    let id_in = side.queue_payment(&in_window, 1);
    let id_past = side.queue_payment(&past_window, 2);

    let calls = run_startup(
        Chain::Regtest,
        side.clone(),
        wallet.clone(),
        Some(db_path.clone()),
        None,
        Some(ledger),
    );

    // Two growth passes plus one empty stop pass — all from the same start:
    //   pass 1: window 0..50, delivers the idx-40 payment → mark_used(40)
    //           → frontier 90
    //   pass 2: window 0..90, delivers the idx-60 payment (past the first
    //           window) → mark_used(60) → frontier 110
    //   pass 3: window 0..110, delivers nothing → no growth → stop
    assert_eq!(
        calls,
        vec![(50, 7), (90, 7), (110, 7)],
        "each delivered payment grows the window; the loop rescans the same \
         start until a pass grows nothing"
    );
    let got = side.delivered();
    assert!(got.contains(&id_in), "the in-window payment was delivered");
    assert!(
        got.contains(&id_past),
        "the past-window payment is found by the rescan"
    );
    status_is(&ledger_path, &id_past, TxStatus::Confirmed);
    assert_eq!(
        wallet.watch().unwrap().hash160s.len(),
        110,
        "the wallet's window grew to 0..110 (last used idx 60 + gap 50)"
    );

    // The clean scan persisted its resume point.
    let db = WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("100")
    );
}

// ---------------------------------------------------------------------------
// P4-A6-2: per-batch events; an interrupted restore resumes

/// A scripted batch side (P4-A6-2): delivers queued payments in height
/// batches of `batch_blocks` — a payment lands in the batch covering its
/// height, when its payee is in that call's watch — and simulates a
/// crashed restore by erroring on a given call number. One instance per
/// process run: the resume point lives in the wallet db, never in the
/// side (a restarted run gets a fresh side and the db's
/// `scanned_height`).
#[derive(Clone)]
struct BatchSide {
    inner: Arc<Mutex<BatchSideState>>,
}

struct BatchSideState {
    tip: u64,
    batch_blocks: u64,
    /// Payments with their block height (delivered once, in the batch
    /// that covers the height).
    queued: Vec<(u64, RawTx)>,
    /// The `start` of every `scan_batch` call, in order.
    starts: Vec<u64>,
    /// Error on this 1-indexed call number — the scripted crash.
    fail_on_call: Option<usize>,
    delivered: Vec<Txid>,
}

impl BatchSide {
    fn new(tip: u64, batch_blocks: u64, fail_on_call: Option<usize>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BatchSideState {
                tip,
                batch_blocks,
                queued: Vec::new(),
                starts: Vec::new(),
                fail_on_call,
                delivered: Vec::new(),
            })),
        }
    }

    fn queue(&self, height: u64, payee: &Hash160, tag: u8) -> Txid {
        let tx = pay_tx(payee, tag);
        let id = tx.txid();
        self.inner.lock().unwrap().queued.push((height, tx));
        id
    }

    fn starts(&self) -> Vec<u64> {
        self.inner.lock().unwrap().starts.clone()
    }

    fn delivered(&self) -> Vec<Txid> {
        self.inner.lock().unwrap().delivered.clone()
    }
}

impl SpvSide for BatchSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let tip = self.inner.lock().unwrap().tip;
        Ok(HeaderPhase {
            tip,
            hash: Hash256::of(&[1u8; 32]),
            pow_verified_through: tip,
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

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        let tip = self.inner.lock().unwrap().tip;
        Ok(ClPhase {
            chainlocked_height: Some(tip),
            live: true,
        })
    }

    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        let mut s = self.inner.lock().unwrap();
        s.starts.push(start);
        if let Some(n) = s.fail_on_call
            && s.starts.len() >= n
        {
            return Err(SpvError::Phase {
                phase: "scan",
                message: "scripted crash".into(),
            });
        }
        if start > s.tip {
            return Ok(ScanBatch {
                scanned: s.tip,
                events: Vec::new(),
                withheld: Vec::new(),
                done: true,
            });
        }
        let end = (start + s.batch_blocks - 1).min(s.tip);
        let mut events = Vec::new();
        let mut i = 0;
        while i < s.queued.len() {
            let h = s.queued[i].0;
            let payees = s.queued[i]
                .1
                .outputs
                .iter()
                .filter_map(|o| p2pkh_hash160(&o.script))
                .collect::<Vec<_>>();
            if (start..=end).contains(&h) && payees.iter().any(|p| watch.hash160s.contains(p)) {
                let tx = s.queued[i].1.clone();
                let id = s.queued[i].1.txid();
                s.queued.remove(i);
                events.push({
                    let __x162 = tx;
                    SpvEvent::ScanTx {
                        txid: __x162.txid(),
                        tx: __x162,
                        block_hash: Hash256::of(&[9u8; 32]),
                        height: h,
                    }
                });
                s.delivered.push(id);
            } else {
                i += 1;
            }
        }
        Ok(ScanBatch {
            scanned: end,
            events,
            withheld: Vec::new(),
            done: end == s.tip,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        // One-shot convenience over the batched scan (the runtime uses
        // `scan_batch`; this keeps the trait's other entry point honest).
        let mut batch = self.scan_batch(watch, start)?;
        let mut events = Vec::new();
        let mut withheld = Vec::new();
        let mut scanned = batch.scanned;
        events.extend(batch.events);
        withheld.extend(batch.withheld);
        while !batch.done {
            batch = self.scan_batch(watch, batch.scanned + 1)?;
            scanned = batch.scanned;
            events.extend(batch.events);
            withheld.extend(batch.withheld);
        }
        Ok(ScanPhase {
            scanned,
            events,
            withheld,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase::default())
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// Like `run_startup`, but returns the startup result instead of
/// panicking — an interrupted run is an expected failure here.
fn run_startup_res(
    chain: Chain,
    side: Arc<dyn SpvSide>,
    wallet: impl WalletWatch,
    wallet_db: Option<PathBuf>,
    chain_dir: Option<PathBuf>,
    ledger: Option<Ledger>,
) -> Result<(), rl_core::api::CoreError> {
    let (tx, _rx) = broadcast::channel::<rl_core::api::Event>(64);
    let mut rt =
        SpvRuntime::new(chain, side, None, tx, clock_fixed(0), ledger).with_wallet_db(wallet_db);
    if let Some(dir) = chain_dir {
        rt = rt.with_chain_dir(dir);
    }
    rt.startup(&wallet)
}

/// The `transactions` row count for one txid (a redelivered tx upserts,
/// so exactly one row is the no-duplicate proof).
fn tx_rows(ledger: &Ledger, txid: &Txid) -> i64 {
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT count(*) FROM transactions WHERE txid = ?1",
            rusqlite::params![txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .unwrap()
}

/// Queue the four standard payments (one per batch of the 9,000-block
/// chain: heights 1500/3500/5500/8500 → batches 1/2/3/4), all paying
/// index 0 — marking index 0 paid keeps the 50-address window at
/// 0+50, so no growth rescan passes.
fn queue_payments(side: &BatchSide) -> [Txid; 4] {
    let idx0 = GapWallet::address_at(0);
    [
        side.queue(1500, &idx0, 1),
        side.queue(3500, &idx0, 2),
        side.queue(5500, &idx0, 3),
        side.queue(8500, &idx0, 4),
    ]
}

/// A fresh wallet dir + ledger with the two payee addresses noted (the
/// relevance check records a payment only to a known address).
fn make_dir_with_payees(tag: &str) -> (PathBuf, PathBuf, Ledger) {
    let (dir, _path) = make_wallet_db(tag, &[("scan_from", "1")]);
    let ledger_path = dir.join("wallet.sqlite");
    let ledger = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    note_address(&ledger, &GapWallet::address_at(0), 0);
    note_address(&ledger, &GapWallet::address_at(1), 1);
    (dir, ledger_path, ledger)
}

#[test]
fn interrupted_restore_resumes_at_next_batch_no_duplicate_rows() {
    // 9,000-block chain, 2,000-block batches → five batches:
    // 1–2000, 2001–4000, 4001–6000, 6001–8000, 8001–9000.
    let (dir, db_path, ledger_a) = make_dir_with_payees("p4a62-resume");

    // Run A: the restore crashes on its third batch (start 4001) —
    // batches 1 and 2 were applied to the ledger and persisted first.
    let side_a = Arc::new(BatchSide::new(9000, 2000, Some(3)));
    let ids = queue_payments(&side_a);
    let r = run_startup_res(
        Chain::Regtest,
        side_a.clone(),
        GapWallet::new(50),
        Some(db_path.clone()),
        None,
        Some(ledger_a),
    );
    assert!(r.is_err(), "the scripted crash fails the startup");
    assert_eq!(
        side_a.starts(),
        vec![1, 2001, 4001],
        "batches 1 and 2 ran; the crash hit the third call"
    );
    assert_eq!(
        side_a.delivered(),
        vec![ids[0], ids[1]],
        "only batches 1 and 2's payments were delivered before the crash"
    );
    let db = WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("4000"),
        "the resume point persisted at batch 2's boundary"
    );

    // Run B: a restarted process — fresh side and ledger handle, same
    // wallet db. It must resume at batch 3 and book only the payments
    // the first run missed.
    let ledger_b = Ledger::open(&db_path, Params::REGTEST).unwrap();
    let side_b = Arc::new(BatchSide::new(9000, 2000, None));
    let ids_b = queue_payments(&side_b);
    assert_eq!(ids, ids_b, "same tags → same txids across the restart");
    let r = run_startup_res(
        Chain::Regtest,
        side_b.clone(),
        GapWallet::new(50),
        Some(db_path.clone()),
        None,
        Some(ledger_b),
    );
    assert!(r.is_ok(), "the resumed run completes: {r:?}");
    assert_eq!(
        side_b.starts(),
        vec![4001, 6001, 8001],
        "the resume starts at batch 3 — batches 1 and 2 are not re-scanned"
    );
    assert_eq!(
        side_b.delivered(),
        vec![ids[2], ids[3]],
        "the resume delivers only the payments the first run missed"
    );

    // Every payment booked exactly once across both runs, and confirmed
    // (a row booked by the first run is re-tipped by the second startup's
    // headers phase and promoted Confirmed → Final — both are the
    // confirmed class here; the depth/ChainLock rule is PLAN §5.13).
    let ledger = Ledger::open(&db_path, Params::REGTEST).unwrap();
    for id in ids {
        assert_eq!(
            tx_rows(&ledger, &id),
            1,
            "{id}: exactly one row after resume (no duplicates)"
        );
        match ledger.status_of(&id).unwrap().unwrap() {
            TxStatus::Confirmed | TxStatus::Final => {}
            other => panic!("{id}: {other:?} is not a confirmed status"),
        }
    }
    let db = WalletDb::open(&db_path).unwrap();
    assert_eq!(
        db.settings_get("scanned_height").unwrap().as_deref(),
        Some("9000"),
        "the clean finish persisted the tip"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn interrupted_restore_final_ledger_equals_uninterrupted() {
    // Uninterrupted: five batches in one run.
    let (dir_u, _db_u, _l_u) = make_dir_with_payees("p4a62-cont");
    let side_u = Arc::new(BatchSide::new(9000, 2000, None));
    let ids = queue_payments(&side_u);
    let ledger_u = Ledger::open(dir_u.join("wallet.sqlite"), Params::REGTEST).unwrap();
    let r = run_startup_res(
        Chain::Regtest,
        side_u.clone(),
        GapWallet::new(50),
        Some(dir_u.join("wallet.sqlite")),
        None,
        Some(ledger_u),
    );
    assert!(r.is_ok(), "the uninterrupted run completes: {r:?}");
    assert_eq!(
        side_u.starts(),
        vec![1, 2001, 4001, 6001, 8001],
        "the uninterrupted scan drives all five batches"
    );

    // Interrupted: crash after batch 2, restart, resume at batch 3.
    let (dir_i, db_i, ledger_i1) = make_dir_with_payees("p4a62-int");
    let side_i1 = Arc::new(BatchSide::new(9000, 2000, Some(3)));
    let _ = queue_payments(&side_i1);
    let r = run_startup_res(
        Chain::Regtest,
        side_i1.clone(),
        GapWallet::new(50),
        Some(db_i.clone()),
        None,
        Some(ledger_i1),
    );
    assert!(r.is_err(), "the scripted crash fails the startup");
    let ledger_i2 = Ledger::open(&db_i, Params::REGTEST).unwrap();
    let side_i2 = Arc::new(BatchSide::new(9000, 2000, None));
    let _ = queue_payments(&side_i2);
    let r = run_startup_res(
        Chain::Regtest,
        side_i2.clone(),
        GapWallet::new(50),
        Some(db_i.clone()),
        None,
        Some(ledger_i2),
    );
    assert!(r.is_ok(), "the resumed run completes: {r:?}");

    // The final ledgers are indistinguishable. One more `Tip` brings
    // both to the same state (the interrupted run saw two startups'
    // headers phases — its first run's rows were already promoted
    // Confirmed → Final by the second one; PLAN §5.13 depth/ChainLock
    // rule), exactly as the next sync would.
    let mut lu = Ledger::open(dir_u.join("wallet.sqlite"), Params::REGTEST).unwrap();
    let mut li = Ledger::open(&db_i, Params::REGTEST).unwrap();
    for l in [&mut lu, &mut li] {
        l.apply(&LedgerEvent::Tip {
            height: 9000,
            pow_verified_through: 8992,
            chainlocked_height: Some(9000),
        })
        .unwrap();
    }
    for id in ids {
        assert_eq!(
            lu.status_of(&id).unwrap(),
            li.status_of(&id).unwrap(),
            "{id}: same status"
        );
        assert_eq!(
            tx_rows(&lu, &id),
            1,
            "{id}: one row in the uninterrupted ledger"
        );
        assert_eq!(
            tx_rows(&li, &id),
            1,
            "{id}: one row in the interrupted-then-resumed ledger"
        );
    }
    assert_eq!(
        lu.balances().unwrap(),
        li.balances().unwrap(),
        "identical balances"
    );
    assert_eq!(
        lu.utxos().unwrap(),
        li.utxos().unwrap(),
        "identical UTXO sets"
    );
    let _ = std::fs::remove_dir_all(&dir_u);
    let _ = std::fs::remove_dir_all(&dir_i);
}
