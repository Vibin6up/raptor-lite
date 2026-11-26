//! P3-H6 (Fable F17): coin selection takes no foreign unconfirmed coins.
//!
//! Two mempool peers can deliver an unsigned tx paying us — it lands
//! `Pending`, and the old `is_spendable` accepted it, so largest-first
//! picked the fake coin for every send; each such send is rejected by the
//! network and burns a change index. One peer alone (an `Unverified` coin)
//! could inflate the balance the same way.
//!
//! The fix: `Ledger::selectable_utxos` — unspent rows only; `Pending` only
//! when it is our own change (P3-H5); `Instant` kept (quorum-verified lock);
//! `Unverified` never; mined states as before. And in `balances` an
//! `Unverified` coin counts nowhere — it is one peer's word.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Balances, Ledger, LedgerEvent, TxStatus};

const NET: Params = Params::MAINNET;

// ── fixtures (mirror ledger_own_broadcast.rs) ─────────────────────────────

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
    let dir = std::env::temp_dir().join(format!("rl-ledger-f17-{tag}-{}-{ts}", std::process::id()));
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
            locked: 0,
            maturing: 0
        }
    );
    a
}

fn outpoints(ledger: &Ledger) -> Vec<(Txid, u32, u64, TxStatus)> {
    ledger
        .selectable_utxos()
        .unwrap()
        .into_iter()
        .map(|v| (v.txid, v.vout, v.amount_sat, v.status))
        .collect()
}

// ── foreign Pending: not selectable, still shown in `pending` ────────────

#[test]
fn foreign_pending_coin_is_not_selectable() {
    let (_dir, mut ledger) = make_ledger("foreign");
    let a = incoming_tx();
    // Two peers relay the unsigned spend → Pending. Its input is foreign
    // (not a coin we hold) and its output pays our EXTERNAL address — it is
    // not our own change.
    ledger.apply(&seen(&a, 2)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Pending)
    );

    // Not selectable: selection must never build on a peer-delivered
    // unsigned spend. The watch history (`utxos`) still keeps the row.
    assert!(
        outpoints(&ledger).is_empty(),
        "a foreign Pending coin must not be selectable"
    );
    assert_eq!(
        ledger.utxos().unwrap().len(),
        1,
        "the watch keeps the full history"
    );

    // Balances: a foreign Pending coin is still honest `pending` money
    // (two peers saw it) — but nothing is available.
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 0,
            pending: 5000,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

// ── Unverified: one peer's word — counts nowhere ─────────────────────────

#[test]
fn unverified_coin_counts_nowhere() {
    let (_dir, mut ledger) = make_ledger("unverified");
    let a = incoming_tx();
    // Exactly one peer relayed it → Unverified.
    ledger.apply(&seen(&a, 1)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Unverified)
    );

    // Not selectable, and it inflates NO balance — not even `pending`.
    assert!(outpoints(&ledger).is_empty());
    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 0,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

/// The forged-spend variant: a single peer delivers an unsigned spend of a
/// Mined coin of ours whose change output lands on our internal (chain 1)
/// address — so it even trips `is_own_change`. Pre-F17 it counted in
/// `available` and was selectable; now it counts nowhere.
#[test]
fn unverified_forged_own_change_counts_nowhere() {
    let (_dir, mut ledger) = make_ledger("forged");
    let a = fund(&mut ledger);
    let forged = spend_tx(&a);
    ledger.apply(&seen(&forged, 1)).unwrap();
    assert_eq!(
        ledger.status_of(&forged.txid()).unwrap(),
        Some(TxStatus::Unverified)
    );

    // A is still ours and spendable (peer-seen spends mark at mining —
    // P3-H5); the forged change coin counts nowhere.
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
    assert_eq!(
        outpoints(&ledger),
        vec![(a.txid(), 0, 5000, TxStatus::Confirmed)],
        "only the mined coin is selectable"
    );
}

// ── own change (Pending): stays selectable ────────────────────────────────

#[test]
fn own_change_pending_is_selectable() {
    let (_dir, mut ledger) = make_ledger("ownchange");
    let a = fund(&mut ledger);
    let b = spend_tx(&a);
    // Our own broadcast: proven signed; its inputs are held at broadcast
    // (P3-H5) and its change output is Pending own change.
    ledger.apply(&own_broadcast(&b)).unwrap();

    assert_eq!(
        ledger.balances().unwrap(),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        },
        "own change stays in available"
    );
    assert_eq!(
        outpoints(&ledger),
        vec![(b.txid(), 1, 1900, TxStatus::Pending)],
        "own-change Pending is selectable; the spent coin A is not"
    );
}
