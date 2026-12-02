//! P4-B1-F2 (decision 3): rl-core records verified header times.
//!
//! Before `LedgerEvent::Mined` (the `ScanTx` and `Gone` arms) and before
//! `LedgerEvent::Tip`, the runtime reads the stored header at the event's
//! height and — only when it hashes to the event's block id — records its
//! `nTime` in the ledger (`Ledger::note_header_times`). The futures time
//! trigger then follows the chain clock (`now` capped by the newest
//! recorded header time), so a regtest wallet under `setmocktime` matures
//! time-locked coins with the node's `validateFutureCoin`, and after a
//! restore a long-past lock does not re-lock for a full `lock_time`.
//!
//! P4-B1-F7 extends this: the TIP's verified time reaches the ledger every
//! sync — the startup Headers phase records it before `LedgerEvent::Tip`,
//! and each steady round retries the store read (`SpvRuntime::note_tip_time`)
//! for a `Tip` whose dat row lagged the event — so a wallet with NO wallet
//! activity still advances its clock and a time-only future unlocks by chain
//! clock (F5E found that without this, such a future never unlocked, on
//! mainnet too).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::Event;
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
    WalletWatch,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_wallet::ledger::{Ledger, TxStatus};
use rusqlite::OptionalExtension;
use tokio::sync::broadcast;

/// A 2021-style mocktime, far below this host's wall clock.
const T0: i64 = 1_614_369_600;

/// 10 RTM; the scale is irrelevant to the rule.
const AMT: u64 = 1_000_000_000;

// ── fakes / fixtures ───────────────────────────────────────────────────────

/// A side that is never exercised: the tests feed `on_event` directly.
struct Side;

impl SpvSide for Side {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 0,
            hash: Hash256::ZERO,
            pow_verified_through: 0,
            forked_at: None,
            peers: 0,
            agreed: false,
        })
    }
    fn sml(&self, _tip: u64) -> Result<u64, SpvError> {
        Ok(0)
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: None,
            live: false,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: 0,
            events: Vec::new(),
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
}

/// A side that reports `tip`/`hash` on startup (P4-B1-F7): drives
/// `startup()` through the Headers phase so the plain-sync tests run a
/// startup with NO wallet tx — exactly the shape where F5E found the
/// tip's time never reached the ledger.
struct StartupSide {
    tip: u64,
    hash: Hash256,
}

impl SpvSide for StartupSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: self.tip,
            hash: self.hash,
            pow_verified_through: self.tip,
            forked_at: None,
            peers: 3,
            agreed: true,
        })
    }
    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip.saturating_sub(8))
    }
    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }
    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: Some(self.tip),
            live: true,
        })
    }
    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: self.tip,
            events: Vec::new(),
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
}

/// No addresses: the scan and mempool phases are skipped — a plain sync
/// with no wallet activity.
#[derive(Clone)]
struct EmptyWallet;

impl WalletWatch for EmptyWallet {
    fn watch(&self) -> Result<WatchSet, SpvError> {
        Ok(WatchSet::default())
    }
    fn mark_used(&self, _internal: bool, _index: u32) -> Result<(), SpvError> {
        Ok(())
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rl-header-times-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Headers at `base..=base+len(times)` with the given times; returns the
/// per-height hashes in the same order (index `i` → height `base + i`).
fn make_chain(tag: &str, base: u64, times: &[u32]) -> (PathBuf, Vec<Hash256>) {
    let dir = temp_dir(tag);
    let mut store = Store::open_cold(&dir, base).unwrap();
    let mut prev = Hash256::ZERO;
    let mut hashes = Vec::new();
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
        hashes.push(prev);
    }
    store.dat.flush().unwrap();
    drop(store);
    (dir, hashes)
}

/// A plain payment to a p2pkh hash (relevant to a ledger that knows the
/// address).
fn pay_tx(h: &Hash160) -> RawTx {
    let script: Vec<u8> = vec![0x76, 0xa9, 0x14]
        .into_iter()
        .chain(h.as_bytes().to_vec())
        .chain([0x88, 0xac])
        .collect();
    RawTx {
        version: 2,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([7; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs: vec![TxOut {
            script,
            value: 1_000_000,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn new_ledger(tag: &str, h: &Hash160) -> (PathBuf, Ledger) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ledger = Ledger::create(&path, Params::REGTEST).unwrap();
    let addr = Address::p2pkh(*h).display(&Params::REGTEST);
    ledger
        .db()
        .conn()
        .execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
            rusqlite::params![addr],
        )
        .unwrap();
    (path, ledger)
}

/// The persisted `ledger.header_times` settings row (or `None`).
fn header_times_row(l: &Ledger) -> Option<String> {
    l.db()
        .conn()
        .query_row(
            "SELECT value FROM settings WHERE key = 'ledger.header_times'",
            rusqlite::params![],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}

/// A fresh runtime over `dir` with `ledger` attached.
fn runtime(dir: &Path, ledger: Ledger) -> SpvRuntime {
    let (tx, _rx) = broadcast::channel::<Event>(16);
    SpvRuntime::new(
        Chain::Regtest,
        Arc::new(Side),
        None,
        tx,
        Box::new(|| 0),
        Some(ledger),
    )
    .with_chain_dir(dir.to_path_buf())
}

/// A fresh runtime over `dir` driven by `side` (the startup-sync tests).
fn startup_runtime(dir: &Path, ledger: Ledger, side: StartupSide) -> SpvRuntime {
    let (tx, _rx) = broadcast::channel::<Event>(16);
    SpvRuntime::new(
        Chain::Regtest,
        Arc::new(side),
        None,
        tx,
        Box::new(|| 0),
        Some(ledger),
    )
    .with_chain_dir(dir.to_path_buf())
}

/// A p2pkh output to `h` (the same script shape as `pay_tx`).
fn out_p2pkh(h: &Hash160, value: u64) -> TxOut {
    TxOut {
        script: vec![0x76, 0xa9, 0x14]
            .into_iter()
            .chain(h.as_bytes().to_vec())
            .chain([0x88, 0xac])
            .collect(),
        value,
    }
}

/// A type-7 future tx: one foreign input, `outputs` as given, and a payload
/// locking `lock_vout` after `maturity` blocks / `lock_time` seconds
/// (same shape as rl-wallet's `tests/future_spend.rs`; `maturity: -1` is a
/// TIME-only lock — the block trigger disabled).
fn future_tx(maturity: i32, lock_time: i32, lock_vout: u16, outputs: Vec<TxOut>) -> RawTx {
    let f = FutureTx {
        version: 1,
        maturity,
        lock_time,
        lock_output_index: lock_vout,
        fee: 1,
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: Vec::new(),
        external_txid: Txid::from_stored([0; 32]),
        external_confirmations: 0,
        inputs_hash: Hash256::of(&[0; 32]),
    };
    let mut e = Encoder::new();
    f.encode(&mut e).unwrap();
    RawTx {
        version: 3,
        tx_type: 7,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([0xcd; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        outputs,
        nlocktime: 0,
        extra_payload: e.finish(),
    }
}

// ── the tests ──────────────────────────────────────────────────────────────

#[test]
fn scan_tx_then_tip_records_verified_header_times() {
    // Chain 10..13 under a mocked 2021 clock.
    let (dir, hashes) = make_chain(
        "scan-tip",
        10,
        &[T0 as u32, T0 as u32 + 601, T0 as u32 + 700, T0 as u32 + 800],
    );
    let h160 = Hash160::from_stored([9; 20]);
    let (path, ledger) = new_ledger("scan-tip-w", &h160);
    let tx = pay_tx(&h160);
    let txid = tx.txid();

    let mut rt = runtime(&dir, ledger);

    // A scan-delivered tx at height 11: its confirming block's time (not
    // the ingest wall clock) must reach the ledger BEFORE the `Mined`.
    rt.on_event({
        let __x162 = tx.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 11,
            block_hash: hashes[1],
        }
    })
    .unwrap();

    // The tip event records the tip header's time too.
    rt.on_event(SpvEvent::Tip {
        height: 13,
        hash: hashes[3],
        pow_verified_through: 13,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();

    drop(rt);
    let l = Ledger::open(&path, Params::REGTEST).unwrap();

    // The row holds exactly the mined height plus the newest entry —
    // bounded storage (decision 2) pruned the in-between headers.
    assert_eq!(
        header_times_row(&l).as_deref(),
        Some(format!("11:{},13:{}", T0 + 601, T0 + 800).as_str()),
        "mined height + newest tip are recorded"
    );

    // The confirming block's header time landed in `transactions.time`.
    let stored: i64 = l
        .db()
        .conn()
        .query_row(
            "SELECT time FROM transactions WHERE txid = ?1",
            rusqlite::params![txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, T0 + 601, "block time recorded at mining");
    assert_eq!(l.status_of(&txid).unwrap().unwrap(), TxStatus::Confirmed);
}

#[test]
fn a_header_that_does_not_hash_to_the_event_is_not_recorded() {
    let h160 = Hash160::from_stored([9; 20]);

    // A tip claiming height 12 with a hash that is NOT the stored header's
    // (an abandoned/stale tip): nothing may be recorded — only a header we
    // verified may lead the wallet's clock.
    let (dir, _hashes) = make_chain(
        "wrong-hash-a",
        10,
        &[T0 as u32, T0 as u32 + 601, T0 as u32 + 700, T0 as u32 + 800],
    );
    let (_path, ledger) = new_ledger("wrong-hash-a-w", &h160);
    let mut rt = runtime(&dir, ledger);
    rt.on_event(SpvEvent::Tip {
        height: 12,
        hash: Hash256::of(&[0xff; 32]),
        pow_verified_through: 12,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();
    drop(rt);
    let l = Ledger::open(&_path, Params::REGTEST).unwrap();
    assert_eq!(header_times_row(&l).as_deref(), None);

    // The SAME height with the stored header's real hash IS recorded.
    let (dir, hashes) = make_chain(
        "wrong-hash-b",
        10,
        &[T0 as u32, T0 as u32 + 601, T0 as u32 + 700, T0 as u32 + 800],
    );
    let (_path, ledger) = new_ledger("wrong-hash-b-w", &h160);
    let mut rt = runtime(&dir, ledger);
    rt.on_event(SpvEvent::Tip {
        height: 12,
        hash: hashes[2],
        pow_verified_through: 12,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();
    drop(rt);
    let l = Ledger::open(&_path, Params::REGTEST).unwrap();
    assert_eq!(
        header_times_row(&l).as_deref(),
        Some(format!("12:{}", T0 + 700).as_str()),
        "the verified header's time is recorded"
    );
}

// ── P4-B1-F7: the tip's verified time reaches the ledger every sync ────────

/// Decision 1: a plain sync (startup only, no wallet tx) records the tip's
/// time — the F5E hole: without this the ledger's clock (capped by the
/// newest recorded header time) never advances past the newest block that
/// carried a wallet tx.
#[test]
fn a_plain_startup_sync_records_the_tip_time() {
    // Chain 10..13 under a mocked 2021 clock.
    let (dir, hashes) = make_chain(
        "f7-startup",
        10,
        &[T0 as u32, T0 as u32 + 601, T0 as u32 + 700, T0 as u32 + 800],
    );
    let h160 = Hash160::from_stored([9; 20]);
    let (path, ledger) = new_ledger("f7-startup-w", &h160);

    // Startup only: headers → sml → sporks → chainlock → (empty watch: scan
    // and mempool skipped) → steady. No wallet tx anywhere.
    let mut rt = startup_runtime(
        &dir,
        ledger,
        StartupSide {
            tip: 13,
            hash: hashes[3],
        },
    );
    rt.startup(&EmptyWallet).unwrap();
    drop(rt);
    let l = Ledger::open(&path, Params::REGTEST).unwrap();

    // The tip's verified time is recorded even though nothing wallet-relevant
    // ever mined: the `effective_now` cap can now advance.
    assert_eq!(
        header_times_row(&l).as_deref(),
        Some(format!("13:{}", T0 + 800).as_str()),
        "the startup sync records the tip header's time"
    );
}

/// Decision 2: a `Tip` whose stored header isn't readable at event time (the
/// dat row lags the event — F5E's silent no-op) records nothing, but the
/// next steady round retries the store read and records it once the row
/// lands. The hash check stays on both rounds.
#[test]
fn a_lagging_tip_is_recorded_on_the_next_round() {
    // Chain 10..11 in headers.dat; height 12's header exists on the side
    // but is NOT stored yet.
    let (dir, hashes) = make_chain("f7-lag", 10, &[T0 as u32, T0 as u32 + 601]);
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("f7-lag-w", &h160);

    let h12 = BlockHeader {
        version: 0,
        prev_block: hashes[1],
        merkle_root: Hash256::of(&[3u8; 32]),
        time: T0 as u32 + 700,
        bits: 0,
        nonce: 0,
    };
    let hash12 = h12.hash();

    let mut rt = runtime(&dir, ledger);

    // The Tip event arrives before the dat row: the arm's store read misses
    // (silent no-op), and this sync's steady round misses too.
    rt.on_event(SpvEvent::Tip {
        height: 12,
        hash: hash12,
        pow_verified_through: 12,
        chainlocked_height: None,
        agreed: true,
    })
    .unwrap();
    rt.note_tip_time().unwrap();
    assert_eq!(
        header_times_row(rt.ledger().as_ref().unwrap()).as_deref(),
        None,
        "an unreadable header records nothing, on the event or the round"
    );

    // The side's dat row lands ...
    let mut store = Store::open(&dir).unwrap();
    store.append(&h12).unwrap();
    store.dat.flush().unwrap();
    drop(store);

    // ... and the NEXT steady round retries the store read and records it.
    rt.note_tip_time().unwrap();
    drop(rt);
    let l = Ledger::open(&_path, Params::REGTEST).unwrap();
    assert_eq!(
        header_times_row(&l).as_deref(),
        Some(format!("12:{}", T0 + 700).as_str()),
        "the lagging tip's time is recorded on the next round"
    );
}

/// The money path: a time-only future whose lock has passed by the TIP's
/// time is spendable after a sync with no wallet activity — the recorded
/// tip time (not a wallet-relevant block) moves `effective_now` past
/// `confirmed_time + lock_time`.
#[test]
fn a_time_only_future_matures_when_a_plain_sync_records_the_tip() {
    // The wall clock must sit well past the mocked chain (2021).
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(wall > T0 + 600, "the test needs a post-2021 wall clock");

    // Chain 10..12: the coin confirms at 10 (time T0), the sync's tip is 12
    // (time T0+600 — the 600s lock passes exactly at the boundary).
    let (dir, hashes) = make_chain(
        "f7-mature",
        10,
        &[T0 as u32, T0 as u32 + 300, T0 as u32 + 600],
    );
    let h160 = Hash160::from_stored([9; 20]);
    let (path, ledger) = new_ledger("f7-mature-w", &h160);

    // A TIME-only future (maturity −1: no block trigger; lock_time 600s)
    // paying the wallet's own address, mined at height 10.
    let tx = future_tx(-1, 600, 0, vec![out_p2pkh(&h160, AMT)]);
    let mut rt = runtime(&dir, ledger);
    rt.on_event({
        let __x162 = tx.clone();
        SpvEvent::ScanTx {
            txid: __x162.txid(),
            tx: __x162,
            height: 10,
            block_hash: hashes[0],
        }
    })
    .unwrap();

    // Confirmed time T0, recorded times end at the coin's own block:
    // `effective_now = min(wall, T0) = T0` → elapsed 0 < 600 → locked.
    let b = rt.ledger().as_ref().unwrap().balances().unwrap();
    assert_eq!(b.locked, AMT, "the coin sits in Locked: {b:?}");
    assert_eq!(b.available, 0, "{b:?}");
    assert!(
        rt.ledger()
            .as_ref()
            .unwrap()
            .selectable_utxos()
            .unwrap()
            .is_empty(),
        "nothing selectable while the lock holds"
    );

    // The sync: startup only, NO wallet tx — the Headers phase records the
    // tip's verified time (12 → T0+600) and applies the tip.
    let mut rt = startup_runtime(
        &dir,
        Ledger::open(&path, Params::REGTEST).unwrap(),
        StartupSide {
            tip: 12,
            hash: hashes[2],
        },
    );
    rt.startup(&EmptyWallet).unwrap();
    drop(rt);

    // elapsed = (T0+600) − T0 = 600 ≥ 600 → the lock fires: the coin joins
    // available and selectable, exactly one coin.
    let l = Ledger::open(&path, Params::REGTEST).unwrap();
    let b = l.balances().unwrap();
    assert_eq!(b.available, AMT, "matured: the coin is available: {b:?}");
    assert_eq!(b.locked, 0, "matured: nothing stays locked: {b:?}");
    let s = l.selectable_utxos().unwrap();
    assert_eq!(s.len(), 1, "exactly one selectable coin: {s:?}");
    assert_eq!(s[0].amount_sat, AMT);
}

/// Decisions 1+2 with the hash check on: a tip that does NOT hash to the
/// stored header is never trusted — neither the startup note nor the steady
/// round records it (never trust an unverified header).
#[test]
fn a_mismatched_tip_hash_records_nothing() {
    let (dir, _hashes) = make_chain(
        "f7-mismatch",
        10,
        &[T0 as u32, T0 as u32 + 601, T0 as u32 + 700],
    );
    let h160 = Hash160::from_stored([9; 20]);
    let (_path, ledger) = new_ledger("f7-mismatch-w", &h160);

    // Startup reports a tip whose hash is NOT the stored header's.
    let mut rt = startup_runtime(
        &dir,
        ledger,
        StartupSide {
            tip: 12,
            hash: Hash256::of(&[0xff; 32]),
        },
    );
    rt.startup(&EmptyWallet).unwrap();

    // The steady round retries the same mismatched header: still nothing.
    rt.note_tip_time().unwrap();
    assert_eq!(
        header_times_row(rt.ledger().as_ref().unwrap()).as_deref(),
        None,
        "an unverified header never leads the wallet's clock"
    );
}
