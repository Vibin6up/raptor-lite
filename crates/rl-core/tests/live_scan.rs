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

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
    WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::scan::scanner::p2pkh_hash160;
use rl_spv::store::Store;
use rl_store::WalletDb;
use rl_wallet::ledger::{Ledger, TxStatus};
use tokio::sync::broadcast;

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
                events.push(SpvEvent::ScanTx {
                    block_hash: Hash256::of(&[9u8; 32]),
                    height: 40,
                    tx: tx.clone(),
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
