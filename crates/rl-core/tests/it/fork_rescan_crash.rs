//! P6-G02 (finding 056): after a reorg the fork rescan must STORE its
//! transactions before it moves `scanned_height`.
//!
//! Regression shape (pre-fix): in the fork branch of `SpvRuntime::pump`,
//! `persist_scanned_height(resume)` ran BEFORE the rescan's `mark_paid` +
//! `on_event`. A process death or a ledger error between the two left the
//! resume marker past blocks whose payments were never stored — on restart
//! the wallet resumes scanning FROM the marker, so the range is never
//! re-covered and a received payment goes missing until a restore.
//!
//! Fixed order (the same as the two batch loops: `apply_scan_batch` then
//! `persist_scanned_height`): `collect_paid` + `mark_paid`, then `on_event`
//! books every delivery, and only THEN `persist_scanned_height`. An error
//! from `mark_paid`/`on_event` returns before the marker moves; the capped
//! value `cap_scanned_height(f)` wrote earlier (the fork point) stays
//! persisted, so the next round re-asks from the fork point and re-covers
//! these blocks.
//!
//! The scripted-side setup is copied from
//! `fork_found_mid_round_is_rescanned_in_the_same_round` (`spv_startup.rs`):
//! a header store holding blocks 0..=42, a wallet whose PREVIOUS process
//! scanned to 42 (holding a payment mined at 41), fork point 40, and a new
//! branch 41..=44 carrying wallet tx B at 42. The helpers below are
//! re-declared here (sibling modules cannot see `spv_startup`'s private
//! items, and that file is not this card's to edit).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
    WalletWatch,
};
use rl_core::{Address, Chain, Params, api::Event};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_wallet::ledger::{Ledger, LedgerEvent, TxStatus};

/// A watched wallet: the gap window holds exactly `0`'s payee.
struct WatchedWallet(Hash160);

impl WalletWatch for WatchedWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet {
            hash160s: vec![self.0],
            outpoints: Vec::new(),
            keyed: Default::default(),
            pubkeys: Vec::new(),
        })
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
}

/// A wallet whose FIRST `mark_paid` fails — the crash of the card: the side
/// delivered a payment, the ledger's payee-row write died before it was
/// booked. Subsequent calls succeed, so a later round (or a restart onto the
/// same dir) recovers.
struct FlakyWatch {
    payee: Hash160,
    mark_paid_calls: Arc<AtomicU32>,
}

impl WalletWatch for FlakyWatch {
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
    fn mark_paid(&self, _hash: &Hash160) -> Result<(), SpvError> {
        if self.mark_paid_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(SpvError::Watch(
                "simulated crash: the payee row write died".into(),
            ))
        } else {
            Ok(())
        }
    }
}

fn p2pkh_script(h: &Hash160) -> Vec<u8> {
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// A synthetic payment paying 1 RTM to the P2PKH `payee`; `tag` keeps the
/// prev-out txid distinct.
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

/// Synthetic header (the A4-2 shape): the nonce drives both the merkle root
/// and the nonce field, so distinct nonces give distinct hashes; the prev
/// link is what the store verifies.
fn synth_header(prev: BlockHash, nonce: u64) -> BlockHeader {
    BlockHeader {
        version: 4,
        prev_block: prev,
        merkle_root: Hash256::of(&nonce.to_le_bytes()),
        time: 1_700_000_000,
        bits: 0x2000_1fff,
        nonce: (nonce % 0x100_000_000) as u32,
    }
}

/// Append `n` headers linked from `from` (nonces from `start_nonce`);
/// returns their hashes.
fn build_chain(store: &mut Store, from: BlockHash, n: usize, start_nonce: u64) -> Vec<BlockHash> {
    let mut hs = Vec::with_capacity(n);
    let mut cur = from;
    for i in 0..n {
        let h = synth_header(cur, start_nonce.wrapping_add(i as u64));
        store.append(&h).expect("append links");
        hs.push(h.hash());
        cur = h.hash();
    }
    hs
}

/// A scripted side that follows ONE fork: `headers()` reports the OLD tip
/// during startup, then `pump()`'s step 1 delivers the scripted events (a
/// fork round is `Reorg` + `Tip`), and `scan` reports the branch txs once
/// `forked`. `forked` is seeded `false` for the in-round fork shape (step 1
/// flips it) and `true` for the post-fork restart shape (the chain is
/// already on the new branch; `headers()` reports the new tip directly).
struct ForkSide {
    old_tip: u64,
    old_tip_hash: Hash256,
    step1: Vec<SpvEvent>,
    branch_txs: Vec<(RawTx, u64, Hash256)>,
    new_tip: u64,
    resume: u64,
    scan_calls: Arc<AtomicU32>,
    last_start: Arc<Mutex<Option<u64>>>,
    forked: Arc<AtomicBool>,
}

impl SpvSide for ForkSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.old_tip,
            hash: self.old_tip_hash,
            pow_verified_through: self.old_tip,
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
            chainlocked_height: Some(40),
            live: true,
        })
    }

    fn scan(&self, _watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_start.lock().unwrap() = Some(start);
        let forked = self.forked.load(Ordering::SeqCst);
        let events = self
            .branch_txs
            .iter()
            .filter(|(_, h, _)| forked && *h >= start && *h <= self.new_tip)
            .map(|(tx, h, bh)| {
                let __x162 = tx.clone();
                SpvEvent::ScanTx {
                    txid: __x162.txid(),
                    tx: __x162,
                    height: *h,
                    block_hash: *bh,
                }
            })
            .collect();
        let scanned = if forked { self.new_tip } else { self.old_tip };
        Ok(ScanPhase {
            scanned,
            events,
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        self.forked.store(true, Ordering::SeqCst);
        let mut events = self.step1.clone();
        if let Ok(ph) = self.scan(&WatchSet::default(), self.resume.saturating_add(1)) {
            events.extend(ph.events);
        }
        events
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// The scenario: a header store holding blocks 0..=42 (base record 0), a
/// wallet whose PREVIOUS process scanned to 42 and holds a payment mined at
/// 41, plus the block hashes 40 (the fork point) and 42 (the current tip).
/// Returns the data dir, the header-store dir, h40, h42, the mined payment's
/// txid, the ledger path, the wallet-db path, and the old-chain payee.
fn a4f2_setup(
    tag: &str,
) -> (
    PathBuf,
    PathBuf,
    Hash256,
    Hash256,
    Txid,
    PathBuf,
    PathBuf,
    Hash160,
) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-g02-{tag}-{ts}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chain_dir = dir.join("headers");
    std::fs::create_dir_all(&chain_dir).unwrap();
    let (h40, h42) = {
        let mut store = Store::open_cold(&chain_dir, 0).expect("store opens cold");
        let hs = build_chain(&mut store, BlockHash::ZERO, 43, 100);
        store.close().expect("chain flushes");
        (hs[40], hs[42])
    };

    let ledger_path = dir.join("ledger.sqlite");
    Ledger::create(&ledger_path, Params::REGTEST).unwrap();
    let db_path = dir.join("wallet.sqlite");
    {
        let db = rl_store::WalletDb::create(&db_path).unwrap();
        db.settings_set("scanned_height", "42").unwrap();
    }

    let payee = Hash160::from_stored([0x51; 20]);
    let tx = pay_tx(&payee, 0x51);
    {
        let mut l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
        let addr = Address::p2pkh(payee).display(&Params::REGTEST);
        l.db()
            .conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
                rusqlite::params![addr],
            )
            .unwrap();
        l.apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height: 41,
            block_hash: Hash256::of(&[0x51; 32]),
        })
        .unwrap();
    }
    let txid = tx.txid();
    (dir, chain_dir, h40, h42, txid, ledger_path, db_path, payee)
}

/// Precompute the new branch's hashes: fork 40 → tip 44 (nonces 900..), the
/// shape `fork_found_mid_round_is_rescanned_in_the_same_round` uses. `n42`
/// is block 42's hash (the branch tx's confirming block) and `n44` the tip.
fn branch_hashes(h40: Hash256) -> (Hash256, Hash256) {
    let mut cur = h40;
    let mut hs = Vec::new();
    for i in 0..4u64 {
        let h = synth_header(cur, 900 + i);
        hs.push(h.hash());
        cur = h.hash();
    }
    (hs[1], hs[3])
}

/// Register payee B's address row in the ledger so the rescan delivery is
/// the FIRST sight of it (P5-A0-F3's mark-before-book shape).
fn register_payee_b(ledger_path: &Path, payee_b: Hash160) {
    let l = Ledger::open(ledger_path, Params::REGTEST).unwrap();
    let addr = Address::p2pkh(payee_b).display(&Params::REGTEST);
    l.db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
            rusqlite::params![addr],
        )
        .unwrap();
}

/// Build the runtime on a dir, start it, drain the startup event noise, then
/// switch the header store onto the new branch (what the side's step 1
/// header pass does: truncate the old tail, append the branch).
fn start_and_fork(
    side: Arc<ForkSide>,
    payee_b: Hash160,
    chain_dir: &Path,
    ledger_path: &Path,
    db_path: &Path,
) -> SpvRuntime {
    let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel::<Event>(64);
    let mut rt = SpvRuntime::new(
        Chain::Regtest,
        side,
        None,
        ev_tx,
        Box::new(|| 1_700_000_000u64),
        Some(Ledger::open(ledger_path, Params::REGTEST).unwrap()),
    )
    .with_wallet_db(Some(db_path.to_path_buf()))
    .with_chain_dir(chain_dir.to_path_buf());
    rt.startup(&WatchedWallet(payee_b))
        .expect("startup reaches steady state");
    while let Ok(_ev) = ev_rx.try_recv() {} // startup noise
    rt
}

/// Apply the fork to the on-disk header store (truncate below 41, append the
/// 41..=44 branch built from `h40`).
fn switch_store_to_branch(chain_dir: &Path, h40: Hash256, n42: Hash256, n44: Hash256) {
    let mut store = Store::open(chain_dir).expect("store reopens");
    store.truncate_below(41).expect("the old tail truncates");
    let hs = build_chain(&mut store, h40, 4, 900);
    assert_eq!(hs[1], n42, "the branch matches the precomputed hashes");
    assert_eq!(hs[3], n44, "the branch tip matches the precomputed hash");
    store.close().expect("the branch flushes");
}

/// Read the persisted `scanned_height` as a `u64` (None if unset).
fn scanned_height(db_path: &Path) -> Option<u64> {
    let db = rl_store::WalletDb::open(db_path).unwrap();
    db.settings_get("scanned_height")
        .unwrap()
        .as_deref()
        .map(str::parse::<u64>)
        .transpose()
        .unwrap()
}

/// The in-round fork `ForkSide`: `headers()` reports the OLD tip (42); step 1
/// delivers `Reorg{40}` + `Tip{44}`; the branch carries tx B at 42.
fn in_round_fork_side(h42: Hash256, n44: Hash256, b_tx: RawTx, n42: Hash256) -> Arc<ForkSide> {
    Arc::new(ForkSide {
        old_tip: 42,
        old_tip_hash: h42,
        step1: vec![
            SpvEvent::Reorg { fork_height: 40 },
            SpvEvent::Tip {
                height: 44,
                hash: n44,
                pow_verified_through: 44,
                chainlocked_height: Some(40),
                agreed: true,
            },
        ],
        branch_txs: vec![(b_tx, 42, n42)],
        new_tip: 44,
        resume: 42,
        scan_calls: Arc::new(AtomicU32::new(0)),
        last_start: Arc::new(Mutex::new(None)),
        forked: Arc::new(AtomicBool::new(false)),
    })
}

/// The POST-fork restart side: the chain is already on the new branch (the
/// fork was followed in the dead process), so `headers()` reports the NEW tip
/// directly (44), there is NO pending `Reorg`, and `forked` starts true so
/// `scan` serves the branch txs. Recovery now depends purely on the persisted
/// resume point.
fn postfork_side(n44: Hash256, b_tx: RawTx, n42: Hash256) -> Arc<ForkSide> {
    Arc::new(ForkSide {
        old_tip: 44,
        old_tip_hash: n44,
        step1: vec![SpvEvent::Tip {
            height: 44,
            hash: n44,
            pow_verified_through: 44,
            chainlocked_height: Some(40),
            agreed: true,
        }],
        branch_txs: vec![(b_tx, 42, n42)],
        new_tip: 44,
        resume: 44,
        scan_calls: Arc::new(AtomicU32::new(0)),
        last_start: Arc::new(Mutex::new(None)),
        forked: Arc::new(AtomicBool::new(true)),
    })
}

/// Test 1: the fork rescan delivers payment B, but the wallet's first
/// `mark_paid` dies (the crash). `pump` returns `Err`, and — the regression —
/// the persisted `scanned_height` must stay AT OR BELOW the fork point (40),
/// not leap to the rescan's tip (44). Pre-fix it leaps to 44, past block 42
/// where B was never stored: on a restart the wallet would resume from 44 and
/// never re-cover B.
#[test]
fn fork_rescan_crash_keeps_the_marker_at_the_fork_point() {
    let (_dir, chain_dir, h40, h42, _a_txid, ledger_path, db_path, _payee_a) = a4f2_setup("crash");
    let (n42, n44) = branch_hashes(h40);

    let payee_b = Hash160::from_stored([0x52; 20]);
    let b_tx = pay_tx(&payee_b, 0x52);
    let b_txid = b_tx.txid();
    register_payee_b(&ledger_path, payee_b);

    let mut rt = start_and_fork(
        in_round_fork_side(h42, n44, b_tx.clone(), n42),
        payee_b,
        &chain_dir,
        &ledger_path,
        &db_path,
    );
    switch_store_to_branch(&chain_dir, h40, n42, n44);

    // The rescan delivers B; the wallet's first mark_paid dies mid-delivery.
    let fw = FlakyWatch {
        payee: payee_b,
        mark_paid_calls: Arc::new(AtomicU32::new(0)),
    };
    assert!(
        rt.pump(&fw).is_err(),
        "the round fails when the rescan's mark_paid dies"
    );
    assert_eq!(
        fw.mark_paid_calls.load(Ordering::SeqCst),
        1,
        "exactly one mark_paid ran: the rescan's (step 1 carried no tx)"
    );

    // B was not booked (the crash hit before its `on_event` booking).
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&b_txid).unwrap(),
        None,
        "B is unbooked after the crash — fine, as long as the marker does not pass it"
    );
    drop(l);

    // The regression: pre-fix the marker was already at the rescan's tip (44),
    // past block 42. Fixed: it stays at the capped fork point (40), so a
    // restart re-covers [41..].
    let h = scanned_height(&db_path).expect("scanned_height is persisted");
    assert!(
        h <= 40,
        "scanned_height stayed at/below the fork point (got {h}); pre-fix it is the rescan's tip (44)"
    );
}

/// Test 2: the same crash, then a KILL (drop the runtime) and a RESTART onto
/// the same dir with a working wallet. The restarted side reports the
/// already-followed chain (no pending `Reorg`), so recovery depends purely on
/// the persisted resume point. Pre-fix the crash left the marker at 44 (past
/// B at 42) → B is never re-covered → it is still unbooked after the restart
/// (missing until a restore). Fixed: the marker is at 40 → the restart's scan
/// re-covers [41..44], books B (Confirmed), and the marker reaches 44.
#[test]
fn fork_rescan_crash_restarts_and_recovers_the_payment() {
    let (_dir, chain_dir, h40, h42, _a_txid, ledger_path, db_path, _payee_a) =
        a4f2_setup("crashrestart");
    let (n42, n44) = branch_hashes(h40);

    let payee_b = Hash160::from_stored([0x52; 20]);
    let b_tx = pay_tx(&payee_b, 0x52);
    let b_txid = b_tx.txid();
    register_payee_b(&ledger_path, payee_b);

    // --- Phase 1: the fork round crashes on the rescan's mark_paid. ---
    {
        let mut rt = start_and_fork(
            in_round_fork_side(h42, n44, b_tx.clone(), n42),
            payee_b,
            &chain_dir,
            &ledger_path,
            &db_path,
        );
        switch_store_to_branch(&chain_dir, h40, n42, n44);
        let fw = FlakyWatch {
            payee: payee_b,
            mark_paid_calls: Arc::new(AtomicU32::new(0)),
        };
        assert!(
            rt.pump(&fw).is_err(),
            "the fork round crashes on the rescan's mark_paid"
        );
        // rt drops here: the process dies between the store and the persist.
    }

    // --- Phase 2: restart onto the same dir with a working wallet. ---
    let rt2 = start_and_fork(
        postfork_side(n44, b_tx.clone(), n42),
        payee_b,
        &chain_dir,
        &ledger_path,
        &db_path,
    );
    drop(rt2);

    // The payment was re-covered from the persisted resume point and booked.
    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&b_txid).unwrap(),
        Some(TxStatus::Confirmed),
        "after a kill+restart the rescan re-covers the payment and books it (pre-fix: unbooked, missing until a restore)"
    );
    drop(l);

    // The marker then reaches the rescan's tip.
    assert_eq!(
        scanned_height(&db_path),
        Some(44),
        "the marker reaches the rescan's tip after the restart"
    );
}

/// Test 3: the CLEAN fork rescan (a working wallet) still books the payment
/// and persists the tip — unchanged behaviour. This pins that moving
/// `persist_scanned_height` to the end of the fork branch did not disturb the
/// happy path.
#[test]
fn clean_fork_rescan_books_the_payment_and_persists_the_tip() {
    let (_dir, chain_dir, h40, h42, a_txid, ledger_path, db_path, _payee_a) = a4f2_setup("clean");
    let (n42, n44) = branch_hashes(h40);

    let payee_b = Hash160::from_stored([0x52; 20]);
    let b_tx = pay_tx(&payee_b, 0x52);
    let b_txid = b_tx.txid();
    register_payee_b(&ledger_path, payee_b);

    let mut rt = start_and_fork(
        in_round_fork_side(h42, n44, b_tx.clone(), n42),
        payee_b,
        &chain_dir,
        &ledger_path,
        &db_path,
    );
    switch_store_to_branch(&chain_dir, h40, n42, n44);

    rt.pump(&WatchedWallet(payee_b))
        .expect("the fork round completes");

    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&b_txid).unwrap(),
        Some(TxStatus::Confirmed),
        "the branch tx is booked from the new branch after ONE round"
    );
    assert_eq!(
        l.status_of(&a_txid).unwrap(),
        Some(TxStatus::Pending),
        "the orphaned row rolls back to Pending"
    );
    drop(l);

    assert_eq!(
        scanned_height(&db_path),
        Some(44),
        "the resume point reaches the new tip"
    );
    assert_eq!(rt.tip().height, 44, "the tip is the new branch's");
}

/// P6-X27 (a4F F5, a4G F2; design T1): the side followed the fork at 40 in
/// a round's header step (its note on disk, then the store on the new
/// branch) and the process was killed before the round returned: nothing
/// was booked. The restarted side reports no fork. The note makes the
/// startup roll the ledger back to 40 and scan from 41: the orphaned row A
/// goes back to Pending and the branch's payment B is booked. Before X27,
/// A stayed Confirmed at a block that no longer exists, the scan started
/// at 43 and B was missing.
#[test]
fn followed_fork_survives_a_kill_mid_round() {
    let (_dir, chain_dir, h40, h42, a_txid, ledger_path, db_path, _payee_a) = a4f2_setup("killmid");
    let (n42, n44) = branch_hashes(h40);

    let payee_b = Hash160::from_stored([0x52; 20]);
    let b_tx = pay_tx(&payee_b, 0x52);
    let b_txid = b_tx.txid();
    register_payee_b(&ledger_path, payee_b);

    {
        let rt = start_and_fork(
            in_round_fork_side(h42, n44, b_tx.clone(), n42),
            payee_b,
            &chain_dir,
            &ledger_path,
            &db_path,
        );
        // The round's header step: the note first, then the truncation.
        rl_store::WalletDb::open(&db_path)
            .unwrap()
            .settings_set(rl_spv::live::FORK_FOLLOWED_SETTING, "40")
            .unwrap();
        switch_store_to_branch(&chain_dir, h40, n42, n44);
        drop(rt); // the kill: the round never returned
    }

    let side = postfork_side(n44, b_tx.clone(), n42);
    let last_start = Arc::clone(&side.last_start);
    let rt2 = start_and_fork(side, payee_b, &chain_dir, &ledger_path, &db_path);
    drop(rt2);

    let l = Ledger::open(&ledger_path, Params::REGTEST).unwrap();
    assert_eq!(
        l.status_of(&a_txid).unwrap(),
        Some(TxStatus::Pending),
        "the orphaned row rolled back"
    );
    assert_eq!(
        l.status_of(&b_txid).unwrap(),
        Some(TxStatus::Confirmed),
        "the branch payment is booked"
    );
    drop(l);
    assert_eq!(
        *last_start.lock().unwrap(),
        Some(41),
        "the scan starts above the fork"
    );
    assert_eq!(scanned_height(&db_path), Some(44));
    let note = rl_store::WalletDb::open(&db_path)
        .unwrap()
        .settings_get(rl_spv::live::FORK_FOLLOWED_SETTING)
        .unwrap();
    assert_eq!(note.as_deref(), Some(""), "the note is cleared");
}
