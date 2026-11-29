//! Ledger core tests (P3-B1-1; PLAN §6.3/§6.4).
//!
//! Covers each state transition, the Final rule (depth-6 PoW coverage and
//! ChainLock), balances, close/reopen persistence, and relevance.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::coinselect::Coin;
use rl_wallet::ledger::{
    Balances, COINBASE_MATURITY, COINBASE_SPENDABLE_CONFIRMATIONS, FINALITY_DEPTH, FLAG_IMMATURE,
    Ledger, LedgerEvent, TxStatus,
};

const NET: Params = Params::MAINNET;

// ── fixtures ──────────────────────────────────────────────────────────────

fn ext_hash() -> [u8; 20] {
    [1; 20]
}
fn chg_hash() -> [u8; 20] {
    [2; 20]
}
fn friend_hash() -> [u8; 20] {
    [9; 20]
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
    let dir = std::env::temp_dir().join(format!("rl-ledger-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn foreign_input(h: u8) -> TxIn {
    TxIn {
        prev_out: OutPoint {
            txid: rl_primitives::tx::Txid::from_stored([h; 32]),
            vout: 0,
        },
        script_sig: Vec::new(),
        sequence: 0xffff_ffff,
    }
}

fn out_p2pkh(h: [u8; 20], value: u64) -> TxOut {
    TxOut {
        script: p2pkh_script(h),
        value,
    }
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
    tx(vec![foreign_input(0xab)], vec![out_p2pkh(ext_hash(), 5000)])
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
        vec![out_p2pkh(friend_hash(), 3000), out_p2pkh(chg_hash(), 1900)],
    )
}

fn make_ledger(tag: &str) -> (PathBuf, Ledger) {
    let dir = temp_dir(tag);
    let path = dir.join("wallet.sqlite");
    let ledger = Ledger::create(&path, NET).unwrap();
    add_addresses(&ledger);
    (dir, ledger)
}

fn add_addresses(ledger: &Ledger) {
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
}

fn block_hash(n: u8) -> Hash256 {
    Hash256::of(&[n; 32])
}

fn seen(tx: &RawTx, peers: u32) -> LedgerEvent {
    LedgerEvent::SeenUnconfirmed {
        tx: tx.clone(),
        peers,
    }
}
fn own_broadcast(tx: &RawTx) -> LedgerEvent {
    LedgerEvent::OwnBroadcast { tx: tx.clone() }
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

fn balances_of(ledger: &Ledger) -> Balances {
    ledger.balances().unwrap()
}

// ── transitions ───────────────────────────────────────────────────────────

#[test]
fn single_peer_is_unverified() {
    let (_dir, mut ledger) = make_ledger("unverified");
    let a = incoming_tx();
    ledger.apply(&seen(&a, 1)).unwrap();

    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Unverified)
    );
    let utxo = ledger.utxos().unwrap().pop().expect("one utxo");
    assert_eq!(utxo.status, TxStatus::Unverified);
    // Fable F17: Unverified is one peer's word — it counts nowhere, not
    // even in `pending`.
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 0,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

#[test]
fn second_peer_promotes_to_pending() {
    let (_dir, mut ledger) = make_ledger("pending");
    let a = incoming_tx();
    ledger.apply(&seen(&a, 1)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Unverified)
    );

    ledger.apply(&seen(&a, 2)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    let utxo = ledger.utxos().unwrap().pop().unwrap();
    assert_eq!(utxo.status, TxStatus::Pending, "utxo follows its tx");
    // Still unmined: still pending, not available.
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 0,
            pending: 5000,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

#[test]
fn own_broadcast_promotes_to_pending() {
    let (_dir, mut ledger) = make_ledger("ownpromote");
    let a = incoming_tx();
    ledger.apply(&seen(&a, 1)).unwrap();
    ledger.apply(&own_broadcast(&a)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
}

#[test]
fn own_broadcast_fresh_is_pending() {
    let (_dir, mut ledger) = make_ledger("ownfresh");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap(); // A.0 confirmed, so B's input is one of our coins
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();

    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    // A.0 is HELD by our own broadcast (Fable F7: we authored and signed
    // it, so its inputs are marked spent at broadcast, not at mining);
    // only the own unconfirmed change (1900) is available.
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

#[test]
fn mined_moves_to_confirmed() {
    let (_dir, mut ledger) = make_ledger("mined");
    let a = incoming_tx();
    ledger.apply(&seen(&a, 1)).unwrap();
    ledger.apply(&mined(&a, 10)).unwrap();

    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(ledger.confirms(&a.txid()).unwrap(), Some(1));
    let utxo = ledger.utxos().unwrap().pop().unwrap();
    assert_eq!(utxo.status, TxStatus::Confirmed);
    assert_eq!(utxo.height, Some(10));
    assert_eq!(
        balances_of(&ledger),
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
fn mined_unknown_relevant_tx_inserts_confirmed() {
    let (_dir, mut ledger) = make_ledger("minednew");
    let a = incoming_tx(); // never seen unconfirmed
    ledger.apply(&mined(&a, 7)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(ledger.confirms(&a.txid()).unwrap(), Some(1));
}

#[test]
fn unconfirmed_conflicting_spend_does_not_mark_spent() {
    let (_dir, mut ledger) = make_ledger("conflict");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();
    let b = spend_tx(&a);
    // B stays unconfirmed (two peers): our coin must remain unspent.
    ledger.apply(&seen(&b, 2)).unwrap();
    let utxo = ledger.utxos().unwrap().pop().unwrap();
    assert!(
        utxo.spent_by.is_none(),
        "unconfirmed spend must not consume the coin"
    );
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 6900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

#[test]
fn mined_spend_marks_coin_spent() {
    let (_dir, mut ledger) = make_ledger("minedspend");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();
    let b = spend_tx(&a);
    ledger.apply(&own_broadcast(&b)).unwrap();
    ledger.apply(&mined(&b, 11)).unwrap();

    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    let coin = ledger
        .utxos()
        .unwrap()
        .into_iter()
        .find(|u| u.txid == a.txid())
        .unwrap();
    assert_eq!(coin.spent_by, Some((b.txid(), 0)));
    // Only the 1900 change remains (confirmed, height 11).
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 1900,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

// ── the Final rule ────────────────────────────────────────────────────────

#[test]
fn depth6_without_pow_coverage_stays_confirmed() {
    let (_dir, mut ledger) = make_ledger("powgap");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();

    // 6 confirmations, but the PoW frontier stops short of the 6th header.
    let need = 10 + FINALITY_DEPTH - 1; // 15
    ledger.apply(&tip(need, need - 1, None)).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Confirmed),
        "depth 6 without PoW coverage must stay Confirmed"
    );

    // Frontier advances to cover it: Final.
    ledger.apply(&tip(need, need, None)).unwrap();
    assert_eq!(ledger.status_of(&a.txid()).unwrap(), Some(TxStatus::Final));
}

#[test]
fn chainlock_finalizes_at_or_above_height() {
    let (_dir, mut ledger) = make_ledger("cl");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();

    // One confirmation only — no way to Final by depth.
    ledger.apply(&tip(10, 10, Some(10))).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Final),
        "CL at h"
    );
}

#[test]
fn chainlock_above_height_also_finalizes() {
    let (_dir, mut ledger) = make_ledger("clabove");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&tip(12, 12, Some(12))).unwrap();
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Final),
        "CL > h"
    );
}

#[test]
fn reorg_shrinks_confirms() {
    let (_dir, mut ledger) = make_ledger("reorg");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&tip(20, 20, None)).unwrap();
    assert_eq!(ledger.confirms(&a.txid()).unwrap(), Some(11));
    // Reorg: the tip rewinds to height 15 — confs shrink, but a mined tx
    // always keeps at least its own confirmation.
    ledger.apply(&tip(15, 15, None)).unwrap();
    assert_eq!(ledger.confirms(&a.txid()).unwrap(), Some(6));
}

#[test]
fn reorg_below_mine_keeps_one_conf() {
    let (_dir, mut ledger) = make_ledger("reorg2");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();
    // Deep tip but shallow PoW frontier: 11 confs, no Final (no coverage).
    ledger.apply(&tip(20, 5, None)).unwrap();
    // Extreme reorg below the tx's own height: the rollback to Conflicted is
    // B1-2's job; B1-1 only floors confirmations at 1.
    ledger.apply(&tip(9, 5, None)).unwrap();
    assert_eq!(ledger.confirms(&a.txid()).unwrap(), Some(1));
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
}

#[test]
fn no_chainlock_and_shallow_pow_stays_confirmed() {
    let (_dir, mut ledger) = make_ledger("shallow");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&tip(12, 12, None)).unwrap(); // 3 confs
    assert_eq!(
        ledger.status_of(&a.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
}

// ── balances ──────────────────────────────────────────────────────────────

#[test]
fn balance_combination() {
    let (_dir, mut ledger) = make_ledger("combo");
    let a = incoming_tx();
    // A: single peer → Unverified → counts nowhere (Fable F17).
    ledger.apply(&seen(&a, 1)).unwrap();
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 0,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );

    // B: stranger pays our CHANGE address; not our tx (no input of ours) →
    // incoming pending 2500. A (Unverified) still counts nowhere.
    let b = tx(vec![foreign_input(0xcd)], vec![out_p2pkh(chg_hash(), 2500)]);
    ledger.apply(&seen(&b, 2)).unwrap();
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 0,
            pending: 2500,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );

    // Mine A; mine B too.
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&mined(&b, 11)).unwrap();
    ledger.apply(&tip(11, 11, None)).unwrap();
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 7500,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );

    // Finalize both; balances unchanged, statuses Final.
    ledger.apply(&tip(16, 16, None)).unwrap();
    assert_eq!(ledger.status_of(&a.txid()).unwrap(), Some(TxStatus::Final));
    assert_eq!(ledger.status_of(&b.txid()).unwrap(), Some(TxStatus::Final));
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 7500,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

#[test]
fn coinbase_maturity_gates_available() {
    let (_dir, mut ledger) = make_ledger("maturity");
    // Coinbase tx paying us 10000 at height 100.
    let c = RawTx {
        version: 2,
        tx_type: 5, // TxType::Coinbase
        inputs: vec![foreign_input(0xee)],
        outputs: vec![out_p2pkh(ext_hash(), 10000)],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    ledger.apply(&mined(&c, 100)).unwrap();
    assert_eq!(
        ledger.status_of(&c.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );

    // 51 confirmations: deep enough to be Final, still immature.
    ledger.apply(&tip(150, 150, None)).unwrap();
    assert_eq!(ledger.status_of(&c.txid()).unwrap(), Some(TxStatus::Final));
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 0,
            pending: 0,
            instant: 0,
            locked: 10000,
            maturing: 10000
        },
        "immature coinbase is Locked (B1-2) and Maturing (P6-X36), not Available"
    );

    // P6-X36: at COINBASE_SPENDABLE_CONFIRMATIONS (101) it matures into
    // Available.
    let mature_tip = 100 + COINBASE_SPENDABLE_CONFIRMATIONS - 1;
    ledger.apply(&tip(mature_tip, mature_tip, None)).unwrap();
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 10000,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

/// P6-X36-R C1: a wallet last run on a build with the old 100-confirmation
/// rule keeps the stored Immature bit CLEAR on a reward that had exactly 100
/// confirmations at the stored tip. Opening it applies no event, so the
/// spend paths (which read the bit off the selectable list) must still see
/// the reward as immature until the first tip moves it to 101.
#[test]
fn a_stale_clear_immature_bit_at_100_confirmations_is_not_spendable_after_reopen() {
    let (dir, mut ledger) = make_ledger("maturity-stale-bit");
    let c = RawTx {
        version: 2,
        tx_type: 5, // TxType::Coinbase
        inputs: vec![foreign_input(0xee)],
        outputs: vec![out_p2pkh(ext_hash(), 10000)],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    ledger.apply(&mined(&c, 100)).unwrap();
    // Tip 199: 100 confirmations.
    ledger.apply(&tip(199, 199, None)).unwrap();
    // What the old build stored: the bit clear at 100 confirmations.
    let changed = ledger
        .db()
        .conn()
        .execute(
            "UPDATE utxos SET flags = flags & ~1 WHERE is_coinbase = 1",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(ledger);

    let mut ledger = Ledger::open(dir.join("wallet.sqlite"), NET).unwrap();
    let stored: i64 = ledger
        .db()
        .conn()
        .query_row("SELECT flags FROM utxos WHERE is_coinbase = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(stored & 1, 0, "the stored bit is stale (clear) after open");
    assert_eq!(ledger.chain().tip_height, Some(199));
    let spendable = |ledger: &Ledger| {
        let rows = ledger.selectable_utxos().unwrap();
        let row = rows
            .iter()
            .find(|r| r.txid == c.txid())
            .expect("the selectable list keeps the reward row");
        (
            row.flags & FLAG_IMMATURE != 0,
            Coin::from(row).is_spendable(),
        )
    };
    assert_eq!(
        spendable(&ledger),
        (true, false),
        "100 confirmations with a stale clear bit: still not spendable"
    );
    assert_eq!(balances_of(&ledger).maturing, 10000);

    // The first tip event: 101 confirmations, spendable.
    ledger.apply(&tip(200, 200, None)).unwrap();
    assert_eq!(spendable(&ledger), (false, true));
    assert_eq!(balances_of(&ledger).available, 10000);
}

/// P6-X36 (the owner, 11-26): a coinbase coin — mining reward, smartnode
/// reward, operator fee — is spendable at 101 confirmations, as Core's
/// wallet counts (`GetBlocksToMaturity = (COINBASE_MATURITY + 1) -
/// depth`), not at consensus's 100. At 100 it is Maturing and flagged
/// Immature in the selectable list (Send, Send all, the sweep and Input
/// consolidation all skip a flagged coin); at 101 it is Available and
/// selectable. A one-block reorg moves it back; the next tip forward again.
#[test]
fn coinbase_spendable_at_101_confirmations_not_100() {
    assert_eq!(COINBASE_MATURITY, 100, "consensus maturity stays 100");
    assert_eq!(COINBASE_SPENDABLE_CONFIRMATIONS, 101);
    let (_dir, mut ledger) = make_ledger("maturity-101");
    let c = RawTx {
        version: 2,
        tx_type: 5, // TxType::Coinbase
        inputs: vec![foreign_input(0xed)],
        outputs: vec![out_p2pkh(ext_hash(), 10000)],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    ledger.apply(&mined(&c, 100)).unwrap();
    let maturing = Balances {
        available: 0,
        pending: 0,
        instant: 0,
        locked: 10000,
        maturing: 10000,
    };
    let spendable = Balances {
        available: 10000,
        pending: 0,
        instant: 0,
        locked: 0,
        maturing: 0,
    };
    // The coin as Send / consolidation see it: the selectable list's row,
    // turned into a coin-selection `Coin`.
    let coin = |ledger: &Ledger| {
        let rows = ledger.selectable_utxos().unwrap();
        let row = rows
            .iter()
            .find(|r| r.txid == c.txid())
            .expect("the selectable list keeps the reward row");
        (
            row.flags & FLAG_IMMATURE != 0,
            row.is_immature(ledger.chain().tip_height),
            Coin::from(row).is_spendable(),
        )
    };

    // Tip 199: 199 - 100 + 1 = 100 confirmations. Consensus would take the
    // spend in the next block; the wallet waits.
    ledger.apply(&tip(199, 199, None)).unwrap();
    assert_eq!(
        balances_of(&ledger),
        maturing,
        "100 confirmations: Maturing"
    );
    assert_eq!(
        coin(&ledger),
        (true, true, false),
        "100 confirmations: flagged Immature, not spendable"
    );

    // Tip 200: 101 confirmations — Available and spendable.
    ledger.apply(&tip(200, 200, None)).unwrap();
    assert_eq!(
        balances_of(&ledger),
        spendable,
        "101 confirmations: Available"
    );
    assert_eq!(
        coin(&ledger),
        (false, false, true),
        "101 confirmations: the flag clears, the coin is spendable"
    );

    // A one-block reorg: the tip falls back to 199 → 100 confirmations again.
    ledger
        .apply(&LedgerEvent::Reorg { fork_height: 199 })
        .unwrap();
    assert_eq!(ledger.chain().tip_height, Some(199));
    assert_eq!(
        balances_of(&ledger),
        maturing,
        "a one-block reorg moves it back"
    );
    assert_eq!(coin(&ledger), (true, true, false));

    // The new branch's next block: 101 again.
    ledger.apply(&tip(200, 200, None)).unwrap();
    assert_eq!(balances_of(&ledger), spendable);
    assert_eq!(coin(&ledger), (false, false, true));
}

// ── relevance ─────────────────────────────────────────────────────────────

#[test]
fn relevant_over_addresses_and_outpoints() {
    let (_dir, mut ledger) = make_ledger("relevant");
    let a = incoming_tx();
    ledger.apply(&mined(&a, 10)).unwrap();

    // Pays our address → relevant.
    assert!(ledger.relevant(&a).unwrap());
    // Stranger → stranger: irrelevant.
    let s = tx(
        vec![foreign_input(0x01)],
        vec![out_p2pkh(friend_hash(), 100)],
    );
    assert!(!ledger.relevant(&s).unwrap());
    // Spends our outpoint (pays a stranger) → relevant via outpoints.
    let b = spend_tx(&a);
    assert!(ledger.relevant(&b).unwrap());
}

#[test]
fn irrelevant_tx_is_ignored() {
    let (_dir, mut ledger) = make_ledger("irrelevant");
    let s = tx(
        vec![foreign_input(0x01)],
        vec![out_p2pkh(friend_hash(), 100)],
    );
    ledger.apply(&seen(&s, 5)).unwrap();
    assert_eq!(ledger.status_of(&s.txid()).unwrap(), None);
    assert!(ledger.utxos().unwrap().is_empty());
    assert_eq!(
        balances_of(&ledger),
        Balances {
            available: 0,
            pending: 0,
            instant: 0,
            locked: 0,
            maturing: 0
        }
    );
}

// ── persistence ───────────────────────────────────────────────────────────

#[test]
fn close_reopen_keeps_state() {
    let (dir, mut ledger) = make_ledger("reopen");
    let a = incoming_tx();
    let b = spend_tx(&a);
    ledger.apply(&seen(&a, 2)).unwrap();
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&own_broadcast(&b)).unwrap();
    ledger.apply(&mined(&b, 11)).unwrap();
    ledger.apply(&tip(16, 16, None)).unwrap();

    let pre_bal = balances_of(&ledger);
    let pre_a = ledger.status_of(&a.txid()).unwrap();
    let pre_b = ledger.status_of(&b.txid()).unwrap();
    let pre_conf_a = ledger.confirms(&a.txid()).unwrap();
    drop(ledger);

    let mut reopened = Ledger::open(dir.join("wallet.sqlite"), NET).unwrap();
    assert_eq!(reopened.status_of(&a.txid()).unwrap(), pre_a);
    assert_eq!(reopened.status_of(&b.txid()).unwrap(), pre_b);
    assert_eq!(reopened.confirms(&a.txid()).unwrap(), pre_conf_a);
    assert_eq!(balances_of(&reopened), pre_bal);
    assert_eq!(reopened.chain().tip_height, Some(16));

    // The reopened ledger keeps accepting events.
    let c = tx(vec![foreign_input(0x22)], vec![out_p2pkh(ext_hash(), 777)]);
    reopened.apply(&seen(&c, 2)).unwrap();
    let after = balances_of(&reopened);
    assert_eq!(after.pending, pre_bal.pending + 777);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── encode/decode round trip of stored raw (sanity for is_own_change) ─────

#[test]
fn stored_raw_round_trips() {
    let (_dir, mut ledger) = make_ledger("roundtrip");
    let a = incoming_tx();
    ledger.apply(&seen(&a, 1)).unwrap();
    let raw: Vec<u8> = ledger
        .db()
        .conn()
        .query_row(
            "SELECT raw FROM transactions WHERE txid = ?1",
            rusqlite::params![a.txid().as_bytes().to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    let decoded = RawTx::decode(&mut Decoder::new(&raw)).unwrap();
    assert_eq!(decoded.txid(), a.txid());
    let mut e = Encoder::new();
    decoded.encode(&mut e).unwrap();
    assert_eq!(e.finish(), raw);
}

// ── the InstantSend lock fact (P6-BADGE-1) ────────────────────────────────

/// The stored `transactions.instant_locked` flag for a txid.
fn instant_locked_of(ledger: &Ledger, txid: &Txid) -> i64 {
    ledger
        .db()
        .conn()
        .query_row(
            "SELECT instant_locked FROM transactions WHERE txid = ?1",
            rusqlite::params![txid.as_bytes().to_vec()],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn lock_fact_survives_mining_and_restart() {
    let (dir, mut ledger) = make_ledger("islock-survive");
    let a = incoming_tx();
    let b = spend_tx(&a);

    // The spend is seen (Pending), then a verified IS lock.
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&tip(10, 10, None)).unwrap();
    ledger.apply(&seen(&b, 2)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Pending)
    );
    ledger
        .apply(&LedgerEvent::InstantLocked { txid: b.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Instant)
    );
    assert_eq!(
        instant_locked_of(&ledger, &b.txid()),
        1,
        "a verified lock sets the flag"
    );

    // Mined: Instant → Confirmed — the flag must stay true.
    ledger.apply(&mined(&b, 11)).unwrap();
    ledger.apply(&tip(11, 11, None)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(
        instant_locked_of(&ledger, &b.txid()),
        1,
        "the flag survives the move to Confirmed"
    );

    // A restart (close/reopen) must keep it: the row comes back Confirmed
    // and still marked locked, so history can badge it.
    drop(ledger);
    let ledger = Ledger::open(dir.join("wallet.sqlite"), NET).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(
        instant_locked_of(&ledger, &b.txid()),
        1,
        "the flag survives a restart"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lock_arriving_after_mining_sets_flag_only() {
    let (_dir, mut ledger) = make_ledger("islock-after-mine");
    let a = incoming_tx();
    let b = spend_tx(&a);

    // A block books the tx first; no lock has arrived yet.
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&tip(10, 10, None)).unwrap();
    ledger.apply(&mined(&b, 11)).unwrap();
    ledger.apply(&tip(11, 11, None)).unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed)
    );
    assert_eq!(instant_locked_of(&ledger, &b.txid()), 0);

    // The verified lock arrives AFTER the merkle proof booked the tx: it
    // must not error (it used to be `InvalidTransition`), must keep the
    // row Confirmed, and must set the flag.
    ledger
        .apply(&LedgerEvent::InstantLocked { txid: b.txid() })
        .unwrap();
    assert_eq!(
        ledger.status_of(&b.txid()).unwrap(),
        Some(TxStatus::Confirmed),
        "flag only: no transition off a mined row"
    );
    assert_eq!(
        instant_locked_of(&ledger, &b.txid()),
        1,
        "a late lock sets the flag"
    );

    // Same once the row has reached Final: still flag-only, still no
    // error, still idempotent.
    ledger.apply(&tip(17, 17, None)).unwrap();
    assert_eq!(ledger.status_of(&b.txid()).unwrap(), Some(TxStatus::Final));
    ledger
        .apply(&LedgerEvent::InstantLocked { txid: b.txid() })
        .unwrap();
    assert_eq!(ledger.status_of(&b.txid()).unwrap(), Some(TxStatus::Final));
    assert_eq!(instant_locked_of(&ledger, &b.txid()), 1);
}

#[test]
fn never_locked_tx_stays_unflagged() {
    let (_dir, mut ledger) = make_ledger("islock-none");
    let a = incoming_tx();
    let b = spend_tx(&a);

    // B goes straight from unseen to mined to Final, with no lock event
    // anywhere in between.
    ledger.apply(&mined(&a, 10)).unwrap();
    ledger.apply(&tip(10, 10, None)).unwrap();
    ledger.apply(&seen(&b, 2)).unwrap();
    ledger.apply(&mined(&b, 11)).unwrap();
    ledger.apply(&tip(17, 17, None)).unwrap();
    assert_eq!(ledger.status_of(&b.txid()).unwrap(), Some(TxStatus::Final));
    assert_eq!(
        instant_locked_of(&ledger, &a.txid()),
        0,
        "A was never locked"
    );
    assert_eq!(
        instant_locked_of(&ledger, &b.txid()),
        0,
        "B was never locked either"
    );
}
