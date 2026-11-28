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
//! A mined spend OVERRIDES any unmined hold (P3-H5-F1): a competitor that
//! lands in a block takes the mark over a pending tx's hold, so the loser's
//! later conflict/drop release leaves the winner's mark untouched.
//!
//! The hold runs for an `Instant` row too (P6-BADGE-1, P6-FSHOTS-F2 repro):
//! a restart's reload or a queued replay can apply the `OwnBroadcast` after
//! peer echoes and a verified IS lock booked the row Pending → Instant
//! (since P6-X01 the first record is written before the broadcast). The
//! inputs are held whatever unmined state the row reached; a re-broadcast is
//! idempotent.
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

/// A competitor spending the SAME input as B (different outputs → different
/// txid): the double-spend race we lose on chain.
fn competitor(a: &RawTx) -> RawTx {
    tx(
        vec![TxIn {
            prev_out: OutPoint {
                txid: a.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        vec![TxOut {
            value: 4000,
            script: p2pkh_script([20; 20]),
        }],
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
            locked: 0,
            maturing: 0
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
            locked: 0,
            maturing: 0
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
            locked: 0,
            maturing: 0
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
            locked: 0,
            maturing: 0
        }
    );
}

// ── a mined spend overrides an unmined hold (P3-H5-F1) ────────────────────
//
// P3-H5-R finding 1: while an unmined tx held a coin, a mined competitor
// could not mark it (the old `IS NULL` guard), and the loser's later
// conflict/drop release then left the coin UNMARKED although a mined tx
// consumed it on chain — `available` over-reported and selection would
// pick the coin again. A mined spend now takes the mark over any unmined
// hold; the loser's release is then a no-op on that coin.

#[test]
fn mined_winner_spend_survives_the_loser_release() {
    let (_dir, mut ledger) = make_ledger("race");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "precondition: our broadcast holds the coin"
    );

    // A competitor spends the same input and is relayed, then MINED (the
    // miner picked C, not our B).
    let c = competitor(&a);
    ledger.apply(&seen(&c, 2)).unwrap();
    ledger.apply(&mined(&c, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();

    // A mined spend is final: the ledger must record C's spend even
    // though our pending broadcast was holding the coin.
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((c.txid(), 0)),
        "the mined winner must take the mark over the unmined hold"
    );

    // P6-X79: the same Mined apply settles B (Conflicted); its release must
    // not wipe the winner's mark. A re-delivered conflict is refused and
    // changes nothing.
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert!(
        ledger
            .apply(&LedgerEvent::Conflict {
                txid: b.txid(),
                by: c.txid(),
            })
            .is_err(),
        "a second conflict of a Conflicted row is refused"
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((c.txid(), 0)),
        "the release must not un-mark the mined winner's spend"
    );
    // A.0 is spent by C; B's change is Conflicted -> nothing spendable.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 0,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        },
        "no spendable coins remain"
    );
}

#[test]
fn mined_spend_survives_the_dropped_losers_release() {
    let (_dir, mut ledger) = make_ledger("drop-race");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "precondition: our broadcast holds the coin"
    );

    // A competitor spends the same input and is mined. P6-X79: B is
    // Conflicted by that apply, so it no longer waits for the 48 h sweep;
    // a late drop of it is refused.
    let c = competitor(&a);
    ledger.apply(&mined(&c, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((c.txid(), 0)),
        "the mined winner must take the mark over the unmined hold"
    );

    assert!(
        ledger
            .apply(&LedgerEvent::Dropped { txid: b.txid() })
            .is_err(),
        "a Conflicted row is not dropped"
    );
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((c.txid(), 0)),
        "the drop must not un-mark the mined winner's spend"
    );
}

#[test]
fn reorg_competitor_mined_dropped_releases_winner_mark() {
    let (_dir, mut ledger) = make_ledger("reorg-drop");
    let a = fund(&mut ledger);
    // Peer-seen spend S, mined in the old branch.
    let s = spend_tx(&a);
    ledger.apply(&seen(&s, 2)).unwrap();
    ledger.apply(&mined(&s, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((s.txid(), 0)),
        "precondition: mined spend recorded"
    );

    // Reorg above 100: S rolls back to Pending, still holding A.0.
    ledger
        .apply(&LedgerEvent::Reorg { fork_height: 100 })
        .unwrap();
    assert_eq!(
        ledger.status_of(&s.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((s.txid(), 0)),
        "reorg keeps the hold (F7 companion rule)"
    );

    // New branch: a competitor C spends A.0 and is mined. S is now
    // unmined (height NULL), so C's mined spend takes the mark over.
    let c = competitor(&a);
    ledger.apply(&mined(&c, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((c.txid(), 0)),
        "the MINED winner's spend must be recorded over the rolled-back hold"
    );

    // P6-X79: S lost to C in the new branch: Conflicted by the same apply
    // (no 48 h wait), and a late drop is refused.
    assert_eq!(
        ledger.status_of(&s.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert!(
        ledger
            .apply(&LedgerEvent::Dropped { txid: s.txid() })
            .is_err(),
        "a Conflicted row is not dropped"
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((c.txid(), 0)),
        "the drop must not un-mark the mined winner's spend"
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
            locked: 0,
            maturing: 0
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
            locked: 0,
            maturing: 0
        }
    );
}

// ── an own send holds its inputs whatever unmined state the row reached ──
//
// P6-FSHOTS-F2 repro (P6-BADGE-1 item 4): the second send was rejected by
// the network with `tx-txlock-conflict`. `RecordingBroadcaster` records the
// `OwnBroadcast` only after `broadcast()` returns, which can take the whole
// echo budget (30 s seen); meanwhile peer echoes and a verified IS lock can
// book the row Pending → Instant. The hold must then run for the `Instant`
// row too — otherwise the consumed coins stay selectable and the balance
// double-counts them plus the change, so the next `send` picks them again.

#[test]
fn instant_row_holds_its_inputs_on_own_broadcast() {
    let (_dir, mut ledger) = make_ledger("instant-hold");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);

    // The row reaches Instant BEFORE our own broadcast is recorded: two
    // peers relayed it (Pending), then a verified IS lock.
    ledger.apply(&seen(&b, 2)).unwrap();
    ledger
        .apply(&LedgerEvent::InstantLocked { txid: b.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Instant)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        None,
        "precondition: peer-seen spends never hold"
    );
    // While the inputs are unheld the balance double-counts: the 5000 coin
    // B consumes is still Available, on top of B's own change (1900,
    // Instant) — the state that let the second send reuse the coin.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 6900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
    assert!(
        ledger
            .selectable_utxos()
            .unwrap()
            .iter()
            .any(|v| v.txid == a.txid()),
        "repro: while the row is unheld, the coin is selectable"
    );

    // Our own broadcast lands — the row is `Instant`, not `Pending`. The
    // hold must still mark the inputs (Fable F7; same `IS NULL` update, so
    // it stays idempotent and never clobbers a competing spend).
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Instant),
        "the row keeps its Instant status"
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "an own send must hold its inputs whatever unmined state the row reached"
    );
    assert!(
        ledger
            .selectable_utxos()
            .unwrap()
            .iter()
            .all(|v| v.txid != a.txid()),
        "a second send must no longer select the same coin"
    );
    // The spent coin leaves every balance; only the own change remains.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );

    // A second `OwnBroadcast` changes nothing: the row stays Instant, the
    // mark stands, the balances hold.
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Instant)
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "re-broadcast must not clobber the mark"
    );
    assert!(
        ledger
            .selectable_utxos()
            .unwrap()
            .iter()
            .all(|v| v.txid != a.txid()),
        "re-broadcast keeps the coin out of selection"
    );
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

// ── P6-X01 (finding 103): the provisional own record and its undo ─────────

/// An own send is recorded before its broadcast. When the network provably
/// did not take it, `OwnBroadcastUndone` removes the row, its change coin
/// and the input hold: the ledger reads exactly as before the send, and the
/// same transaction can be recorded again.
#[test]
fn p6_x01_undo_removes_the_provisional_own_row() {
    let (_dir, mut ledger) = make_ledger("x01-undo");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);

    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(spent_by_of(&ledger, &a), Some((b.txid(), 0)));

    ledger
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: b.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        None,
        "the row is gone"
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        None,
        "the coin is spendable again"
    );
    assert!(
        ledger.utxos().unwrap().iter().all(|v| v.txid != b.txid()),
        "its change coin is gone"
    );
    assert_eq!(ledger.balances().unwrap().available, 5000);

    // The same transaction sent again is recorded like a first send.
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(spent_by_of(&ledger, &a), Some((b.txid(), 0)));
}

/// The undo never removes a transaction the network knows: a peer relayed
/// it, a block mined it, or it is not an own row. An unknown txid is a no-op.
#[test]
fn p6_x01_undo_keeps_a_row_the_network_knows() {
    // A peer relayed it back.
    let (_dir, mut ledger) = make_ledger("x01-keep-seen");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    ledger.apply(&seen(&b, 1)).unwrap();
    ledger
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: b.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending),
        "a relayed own tx stays"
    );
    assert_eq!(spent_by_of(&ledger, &a), Some((b.txid(), 0)));

    // It was mined.
    let (_dir, mut ledger) = make_ledger("x01-keep-mined");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    ledger.apply(&mined(&b, 101)).unwrap();
    ledger
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: b.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(spent_by_of(&ledger, &a), Some((b.txid(), 0)));

    // A peer's transaction (never our own broadcast) and an unknown txid.
    let (_dir, mut ledger) = make_ledger("x01-keep-peer");
    let a = fund(&mut ledger);
    ledger
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: a.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    let b = spend_tx(&a);
    ledger
        .apply(&LedgerEvent::OwnBroadcastUndone { txid: b.txid() })
        .unwrap();
    assert_eq!(ledger.balances().unwrap().available, 5000);
}

// ── P6-X79: a send that lost a double spend ───────────────────────────────
//
// A competing spend of one input of our own unmined send is mined. Before
// P6-X79 nothing marked the loser: it stayed Pending, kept its other inputs
// held and its change listed, for 48 h. Now the `Mined` apply marks it
// Conflicted at once (the refuter's shape: inside the ledger, in the same
// savepoint).

/// A second incoming coin: pays our external address 3000 sat.
fn incoming_tx2() -> RawTx {
    tx(
        vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::from_stored([0xac; 32]),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        vec![TxOut {
            value: 3000,
            script: p2pkh_script(ext_hash()),
        }],
    )
}

/// Our send over BOTH coins: pays a friend 6000, change 1900 (fee 100).
fn spend_both(a: &RawTx, a2: &RawTx) -> RawTx {
    let input = |t: &RawTx| TxIn {
        prev_out: OutPoint {
            txid: t.txid(),
            vout: 0,
        },
        script_sig: Vec::new(),
        sequence: 0xffff_ffff,
    };
    tx(
        vec![input(a), input(a2)],
        vec![
            TxOut {
                value: 6000,
                script: p2pkh_script(friend_hash()),
            },
            TxOut {
                value: 1900,
                script: p2pkh_script(chg_hash()),
            },
        ],
    )
}

/// The coin `(txid, vout)`'s spend state: `None` = unspent.
fn spent_by_coin(ledger: &Ledger, txid: Txid, vout: u32) -> Option<(Txid, u32)> {
    ledger
        .utxos()
        .unwrap()
        .into_iter()
        .find(|v| v.txid == txid && v.vout == vout)
        .expect("coin row")
        .spent_by
}

fn selectable(ledger: &Ledger, txid: Txid, vout: u32) -> bool {
    ledger
        .selectable_utxos()
        .unwrap()
        .iter()
        .any(|v| v.txid == txid && v.vout == vout)
}

fn memo_of(ledger: &Ledger, txid: Txid) -> Option<String> {
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT memo FROM transactions WHERE txid = ?1",
            rusqlite::params![txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .unwrap()
}

/// Funds A (5000) and A2 (3000), records our send T over both, and returns
/// (A, A2, T). Available = T's own change 1900.
fn fund_two_and_send(ledger: &mut Ledger) -> (RawTx, RawTx, RawTx) {
    let a = fund(ledger);
    let a2 = incoming_tx2();
    ledger.apply(&mined(&a2, 100)).unwrap();
    let t = spend_both(&a, &a2);
    ledger.apply(&own_broadcast(&t)).unwrap();
    assert_eq!(spent_by_coin(ledger, a.txid(), 0), Some((t.txid(), 0)));
    assert_eq!(spent_by_coin(ledger, a2.txid(), 0), Some((t.txid(), 1)));
    assert_eq!(ledger.balances().unwrap().available, 1900);
    (a, a2, t)
}

/// Item 1: the mined competitor of ONE input settles our send at once:
/// Conflicted (by the winner), its other input free and selectable, its
/// change out of the balances and the selectable list. Red before P6-X79:
/// T stays Pending, A2 stays held by T, the change stays Available.
#[test]
fn x79_a_mined_competitor_marks_the_loser_conflicted_at_once() {
    let (_dir, mut ledger) = make_ledger("x79-conflict");
    let (a, a2, t) = fund_two_and_send(&mut ledger);
    let c = competitor(&a);
    assert_eq!(
        ledger.unmined_holders(&c).unwrap(),
        vec![t.txid()],
        "the competitor's input is held by our send"
    );

    ledger.apply(&mined(&c, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();

    assert_eq!(
        ledger.status_of(&t.txid()).unwrap(),
        Some(TxStatus::Conflicted),
        "the loser is Conflicted by the Mined apply itself"
    );
    assert_eq!(
        memo_of(&ledger, t.txid()),
        Some(format!("conflicted-by:{}", c.txid().to_display_hex()))
    );
    assert_eq!(
        spent_by_coin(&ledger, a.txid(), 0),
        Some((c.txid(), 0)),
        "the winner keeps the coin it spent"
    );
    assert_eq!(
        spent_by_coin(&ledger, a2.txid(), 0),
        None,
        "the loser's other input is free at once, not after 48 h"
    );
    assert!(selectable(&ledger, a2.txid(), 0), "and selectable");
    assert!(
        !selectable(&ledger, t.txid(), 1),
        "the loser's change is never offered"
    );
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 3000,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        },
        "only A2 is spendable; the loser's change counts nowhere"
    );
    assert!(
        ledger.unmined_holders(&c).unwrap().is_empty(),
        "nothing holds the winner's input any more"
    );

    // A reorg that unmines the winner leaves the loser Conflicted (until a
    // block holds it) and the winner Pending, still holding its coin.
    ledger
        .apply(&LedgerEvent::Reorg { fork_height: 100 })
        .unwrap();
    assert_eq!(
        ledger.status_of(&t.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert_eq!(
        ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert_eq!(spent_by_coin(&ledger, a.txid(), 0), Some((c.txid(), 0)));
    assert_eq!(spent_by_coin(&ledger, a2.txid(), 0), None);

    // Review C1 (fix round 1): the new branch's block holds OUR send instead
    // (in a double-spend race the two competing blocks each hold a different
    // spend). The chain is the proof: T is Confirmed, its `conflicted-by:`
    // note goes, the old winner is now the loser (Conflicted by T), both
    // inputs are T's again, and T's change is back in the balance and the
    // selectable list. Red before the fix: T stayed Conflicted and its
    // change counted nowhere (Available 0), until a rebuild from the seed.
    ledger.apply(&mined(&t, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        ledger.status_of(&t.txid()).unwrap(),
        Some(TxStatus::Confirmed),
        "a Conflicted send that a block holds is Confirmed"
    );
    assert_eq!(memo_of(&ledger, t.txid()), None, "its conflict note goes");
    assert_eq!(
        ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Conflicted),
        "the old winner lost now"
    );
    assert_eq!(
        memo_of(&ledger, c.txid()),
        Some(format!("conflicted-by:{}", t.txid().to_display_hex()))
    );
    assert_eq!(spent_by_coin(&ledger, a.txid(), 0), Some((t.txid(), 0)));
    assert_eq!(spent_by_coin(&ledger, a2.txid(), 0), Some((t.txid(), 1)));
    assert!(!selectable(&ledger, a2.txid(), 0), "A2 is spent by T");
    assert!(selectable(&ledger, t.txid(), 1), "T's change is spendable");
    let settled = Balances {
        available: 1900,
        pending: 0,
        instant: 0,
        locked: 0,
        maturing: 0,
    };
    assert_eq!(
        ledger.balances().unwrap(),
        settled,
        "Available is T's change"
    );
    assert!(ledger.unmined_holders(&t).unwrap().is_empty());

    // A rescan re-applies the same block: nothing moves.
    ledger.apply(&mined(&t, 101)).unwrap();
    assert_eq!(
        ledger.status_of(&t.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(
        ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Conflicted)
    );
    assert_eq!(ledger.balances().unwrap(), settled);
}

/// Item 1, the normal path untouched: our own send mined conflicts nothing,
/// and keeps both its inputs and its change.
#[test]
fn x79_a_normal_mined_send_conflicts_nothing() {
    let (_dir, mut ledger) = make_ledger("x79-normal");
    let (a, a2, t) = fund_two_and_send(&mut ledger);
    assert!(ledger.unmined_holders(&t).unwrap().is_empty());
    ledger.apply(&mined(&t, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert_eq!(
        ledger.status_of(&t.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(spent_by_coin(&ledger, a.txid(), 0), Some((t.txid(), 0)));
    assert_eq!(spent_by_coin(&ledger, a2.txid(), 0), Some((t.txid(), 1)));
    assert_eq!(ledger.balances().unwrap().available, 1900);
    assert!(selectable(&ledger, t.txid(), 1));
}

/// Item 3: while a send a peer reported as a double spend stays Pending, its
/// own change is not offered to new sends. The send and its holds stay (a
/// peer's word never undoes it); the mark survives a reopen; the send mined
/// makes the change spendable again, and a reorg back to Pending does not
/// hide it again. Red before P6-X79: `selectable_utxos` keeps every Pending
/// own change.
#[test]
fn x79_the_change_of_a_reported_double_spend_is_not_selectable() {
    let (dir, mut ledger) = make_ledger("x79-reported");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    assert!(selectable(&ledger, b.txid(), 1), "precondition: own change");

    assert!(ledger.note_conflict_reported(&b.txid()).unwrap());
    assert!(ledger.conflict_reported(&b.txid()).unwrap());
    // Review C2: each steady rebroadcast reports the conflict again; that
    // changes nothing, so it marks nothing new and the change counter (the
    // readers' cache key) stays. Red before: `true`, and the counter moved.
    let counter = |l: &Ledger| rl_wallet::ledger::change_counter(l.db().conn()).unwrap();
    let before = counter(&ledger);
    assert!(
        !ledger.note_conflict_reported(&b.txid()).unwrap(),
        "a repeated report marks nothing new"
    );
    assert_eq!(counter(&ledger), before, "and bumps no counter");
    assert!(
        ledger.conflict_reported(&b.txid()).unwrap(),
        "the mark stays"
    );
    assert!(
        !selectable(&ledger, b.txid(), 1),
        "the change of a reported double spend is not offered"
    );
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending),
        "the send stays"
    );
    assert_eq!(
        spent_by_of(&ledger, &a),
        Some((b.txid(), 0)),
        "its hold stays"
    );

    // The mark is on disk.
    drop(ledger);
    let mut ledger = Ledger::open(dir.join("wallet.sqlite"), NET).unwrap();
    assert!(!selectable(&ledger, b.txid(), 1), "after a reopen too");

    // The send confirms after all: its change is spendable.
    ledger.apply(&mined(&b, 101)).unwrap();
    ledger.apply(&tip(101, 101, None)).unwrap();
    assert!(selectable(&ledger, b.txid(), 1), "a mined send's change");
    assert!(!ledger.conflict_reported(&b.txid()).unwrap());
    ledger
        .apply(&LedgerEvent::Reorg { fork_height: 100 })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    assert!(
        selectable(&ledger, b.txid(), 1),
        "proven mined once: the mark is gone"
    );
}

/// Item 3: only an own, unmined, Pending send takes the mark: never a
/// peer's tx, a mined one or an unknown txid.
#[test]
fn x79_only_an_own_pending_send_takes_the_reported_mark() {
    let (_dir, mut ledger) = make_ledger("x79-mark-scope");
    let a = fund(&mut ledger);
    assert!(
        !ledger.note_conflict_reported(&a.txid()).unwrap(),
        "a mined incoming tx"
    );
    let b = spend_tx(&a);
    assert!(
        !ledger.note_conflict_reported(&b.txid()).unwrap(),
        "an unknown txid"
    );
    ledger.apply(&seen(&b, 2)).unwrap();
    assert!(
        !ledger.note_conflict_reported(&b.txid()).unwrap(),
        "a peer's Pending tx"
    );
    assert!(!ledger.conflict_reported(&b.txid()).unwrap());
}
