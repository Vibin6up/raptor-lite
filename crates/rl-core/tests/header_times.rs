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

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::Event;
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, ScanPhase, SpvError, SpvEvent, SpvRuntime, SpvSide,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_spv::store::Store;
use rl_wallet::ledger::{Ledger, TxStatus};
use rusqlite::OptionalExtension;
use tokio::sync::broadcast;

/// A 2021-style mocktime, far below this host's wall clock.
const T0: i64 = 1_614_369_600;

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
    rt.on_event(SpvEvent::ScanTx {
        tx: tx.clone(),
        height: 11,
        block_hash: hashes[1],
    })
    .unwrap();

    // The tip event records the tip header's time too.
    rt.on_event(SpvEvent::Tip {
        height: 13,
        hash: hashes[3],
        pow_verified_through: 13,
        chainlocked_height: None,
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
