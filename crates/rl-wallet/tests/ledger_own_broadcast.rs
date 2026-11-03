//! Own-broadcast spend marking (P3-H5; Fable F7).
//!
//! An own broadcast is authored and signed by us, so its spends are known
//! valid: the moment it is broadcast (Pending), the inputs it consumes are
//! marked `spent_by` — no longer waiting for the mining confirmation. Peer
//! -seen spends keep the mined-only rule (a forged peer relay must not
//! fake-spend our coins). A losing (Conflicted) or dropped (Dropped) tx
//! releases what it held; a reorg rolls a tx back to Pending WITHOUT
//! releasing (it was proven mined once — valid and signed — and holds its
//! inputs until a conflict lands or it re-mines).
//!
//! Without the fix: until the block arrived, `balances` counted the spent
//! coins plus the change, and a second `send` selected the same coins and
//! was rejected.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Balances, Ledger, LedgerEvent, TxStatus};

const NET: Params = Params::MAINNET;

// ── fixtures ──────────────────────────────────────────────────────────────

fn ext_hash() -> [u8; 20] {
    [11; 20]
}
fn chg_hash() -> [u8; 20] {
    [12; 20]
}
fn friend_hash() -> [u8; 20] {
    [13; 20]
}

fn p2pkh_script(h: [u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(&h);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

fn p2pkh_addr(h: [u8; 20]) -> String {
    Address::p2pkh(Hash160::from_stored(h)).display(&NET)
}

fn temp_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rl-ledger-own-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn tx(inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs,
        outputs,
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

/// Incoming tx A: one foreign input, pays our external address 5000 sat.
fn incoming_tx() -> RawTx {
    tx(
        vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([0xab; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        vec![TxOut {
            value: 5000,
            script: p2pkh_script(ext_hash()),
        }],
    )
}

/// Spend tx B: consumes A's coin, pays a friend 3000 + change 1900 (fee 100).
fn spend_tx(a: &RawTx) -> RawTx {
    tx(
        vec![TxIn {
            prev_out: OutPoint {
                txid: a.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        vec![
            TxOut {
                value: 3000,
                script: p2pkh_script(friend_hash()),
            },
            TxOut {
                value: 1900,
                script: p2pkh_script(chg_hash()),
            },
        ],
    )
}

fn make_ledger(tag: &str) -> (PathBuf, Ledger) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ledger = Ledger::create(&path, NET).unwrap();
    let conn = ledger.db().conn();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
        rusqlite::params![p2pkh_addr(ext_hash())],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 1, 0, ?1)",
        rusqlite::params![p2pkh_addr(chg_hash())],
    )
    .unwrap();
    (dir, ledger)
}

fn block_hash(n: u8) -> Hash256 {
    Hash256::of(&[n; 32])
}

fn own_broadcast(tx: &RawTx) -> LedgerEvent {
    LedgerEvent::OwnBroadcast { tx: tx.clone() }
}

fn seen(tx: &RawTx, peers: u32) -> LedgerEvent {
    LedgerEvent::SeenUnconfirmed {
        tx: tx.clone(),
        peers,
    }
}

fn mined(tx: &RawTx, height: u64) -> LedgerEvent {
    LedgerEvent::Mined {
        tx: tx.clone(),
        height,
        block_hash: block_hash(height as u8),
    }
}

fn tip(height: u64, pow: u64, cl: Option<u64>) -> LedgerEvent {
    LedgerEvent::Tip {
        height,
        pow_verified_through: pow,
        chainlocked_height: cl,
    }
}

/// Fund the wallet: A mined at 100, tip there. Available = 5000.
fn fund(ledger: &mut Ledger) -> RawTx {
    let a = incoming_tx();
    ledger.apply(&mined(&a, 100)).unwrap();
    ledger.apply(&tip(100, 100, None)).unwrap();
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 5000,
            pending: 0,
            instant: 0,
            locked: 0
        }
    );
    a
}

/// The spend state of A's coin: `None` = unspent, else `(spender, vin)`.
fn spent_by_of(ledger: &Ledger, a: &RawTx) -> Option<(Txid, u32)> {
    let view = ledger
        .utxos()
        .unwrap()
        .into_iter()
        .find(|v| v.txid == a.txid() && v.vout == 0)
        .expect("A's coin row");
    view.spent_by
}

// ── broadcast holds, mined stays idempotent ───────────────────────────────

#[test]
fn own_broadcast_holds_its_inputs() {
    let (_dir, mut ledger) = make_ledger("hold");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);

    ledger.apply(&own_broadcast(&b)).unwrap();

    // A's coin is held by the broadcast itself — no mining wait (F7).
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "the broadcast must mark its own inputs spent"
    );
    // The spent coin drops out of the balance; the own change (1900,
    // Pending) is available.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0
        }
    );

    // A re-broadcast is a no-op (idempotent, no double-marking).
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "re-broadcast must not clobber the mark"
    );
    assert_eq!(ledger.balances().unwrap().available, 1900);

    // Mining the already-held tx keeps the mark (idempotent spend).
    ledger.apply(&mined(&b, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "mining must not move the mark"
    );
    assert_eq!(ledger.balances().unwrap().available, 1900);
}

#[test]
fn peer_seen_spend_keeps_the_mined_only_rule() {
    let (_dir, mut ledger) = make_ledger("peer");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);

    // Two peers relayed it: Pending — but a peer-fed tx never marks the
    // coin (a forged relay could fake-spend our coins).
    ledger.apply(&seen(&b, 2)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        None,
        "peer-seen spends must not hold our coins"
    );
    assert_eq!(ledger.balances().unwrap().available, 5000 + 1900);

    // Until it is mined, nothing is held.
    ledger.apply(&mined(&b, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "mining marks the peer-seen spend"
    );
    assert_eq!(ledger.balances().unwrap().available, 1900);
}

// ── losing / dropped releases ─────────────────────────────────────────────

#[test]
fn conflict_releases_the_held_inputs() {
    let (_dir, mut ledger) = make_ledger("conflict");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "precondition: the broadcast holds the coin"
    );

    let winner = Txid::from_stored([0xcd; 32]);
    ledger
        .apply(&LedgerEvent::Conflict {
            txid: b.txid(),
            by: winner,
        })
        .unwrap();

    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        None,
        "the loser must release the coin it held"
    );
    // The coin is usable again; B's change is Conflicted and counts nowhere.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 5000,
            pending: 0,
            instant: 0,
            locked: 0
        }
    );
}

#[test]
fn drop_releases_the_held_inputs() {
    let (_dir, mut ledger) = make_ledger("drop");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "precondition: the broadcast holds the coin"
    );

    ledger
        .apply(&LedgerEvent::Dropped { txid: b.txid() })
        .unwrap();

    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Dropped)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        None,
        "the dropped tx must release the coin it held"
    );
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 5000,
            pending: 0,
            instant: 0,
            locked: 0
        }
    );
}

// ── reorg keeps, then conflict releases or re-mining re-holds ─────────────

/// Fund at 100, broadcast + mine the spend at 101, tip, then reorg above
/// 100. Returns the ledger with the spend rolled back to Pending.
fn reorg_above_spend(ledger: &mut Ledger) -> (RawTx, RawTx) {
    let a = fund(ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    ledger.apply(&mined(&b, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    ledger
        .apply(&LedgerEvent::Reorg { fork_height: 100 })
        .unwrap();
    (a, b)
}

#[test]
fn reorg_keeps_the_held_inputs() {
    let (_dir, mut ledger) = make_ledger("reorg-keep");
    let (a, b) = reorg_above_spend(&mut ledger);

    // The rolled-back tx is Pending again...
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending),
        "reorg rolls the tx back to Pending"
    );
    // ...but it was proven mined once, so it is valid and signed and keeps
    // holding its inputs (no un-spend on rollback).
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "a reorg must NOT release the inputs a rolled-back tx holds"
    );
    // The coin is held: not available; the rolled-back change (own,
    // Pending) is.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0
        }
    );

    // Re-mined in the new branch: the mark stands, idempotent.
    ledger.apply(&mined(&b, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "re-mining must not move the mark"
    );
    assert_eq!(ledger.balances().unwrap().available, 1900);
}

#[test]
fn reorg_then_conflict_releases() {
    let (_dir, mut ledger) = make_ledger("reorg-conflict");
    let (a, b) = reorg_above_spend(&mut ledger);
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "precondition: still held after the reorg"
    );

    // A conflicting tx mined in the new branch settles the coin: the loser
    // moves to Conflicted and releases what it held.
    let winner = Txid::from_stored([0xef; 32]);
    ledger
        .apply(&LedgerEvent::Conflict {
            txid: b.txid(),
            by: winner,
        })
        .unwrap();

    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        None,
        "the conflict must release the inputs the loser held"
    );
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 5000,
            pending: 0,
            instant: 0,
            locked: 0
        }
    );
}
