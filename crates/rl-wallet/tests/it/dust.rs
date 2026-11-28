//! P6-X81 (dust): incoming dust is booked frozen; own change never is;
//! frozen coins are excluded from sends and the default consolidation, and
//! the include-dust option joins them.
//!
//! Dust is the existing uneconomic rule at the wallet's default rate —
//! `is_economic(v, INPUT_SIZE_P2PKH, FeeRate::MINIMUM)` fails, i.e. a
//! payment that cannot pay the fee of moving itself — not a new threshold.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::coinselect::consolidate::{
    ConsolidationCoin, EmptyReason, is_economic, plan_consolidation,
    plan_consolidation_including_dust,
};
use rl_wallet::coinselect::{Coin, DUST_LIMIT_SATS, FeeRate, INPUT_SIZE_P2PKH};
use rl_wallet::ledger::{FLAG_FROZEN, Ledger, LedgerEvent, TxStatus};

const NET: Params = Params::MAINNET;

// ── fixtures (mirror selectable_utxos.rs) ────────────────────────────────

fn ext_hash() -> [u8; 20] {
    [21; 20]
}
fn chg_hash() -> [u8; 20] {
    [22; 20]
}
fn friend_hash() -> [u8; 20] {
    [23; 20]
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
    let dir = std::env::temp_dir().join(format!("rl-ledger-x81-{tag}-{}-{ts}", std::process::id()));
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

fn foreign_input(tag: u8) -> TxIn {
    TxIn {
        prev_out: OutPoint {
            txid: Txid::from_stored([tag; 32]),
            vout: 0,
        },
        script_sig: Vec::new(),
        sequence: 0xffff_ffff,
    }
}

/// Incoming tx paying our external address `value` sat.
fn incoming(value: u64) -> RawTx {
    tx(
        vec![foreign_input(0xab)],
        vec![TxOut {
            value,
            script: p2pkh_script(ext_hash()),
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

fn tip(height: u64) -> LedgerEvent {
    LedgerEvent::Tip {
        height,
        pow_verified_through: height,
        chainlocked_height: None,
    }
}

/// Fund the wallet: an incoming 5000 sat payment mined at 100.
fn fund(ledger: &mut Ledger) -> RawTx {
    let a = incoming(5000);
    ledger.apply(&mined(&a, 100)).unwrap();
    ledger.apply(&tip(100)).unwrap();
    a
}

/// The ledger row of one outpoint: (amount, flags).
fn row(ledger: &Ledger, txid: &Txid, vout: u32) -> (u64, u32) {
    ledger
        .utxos()
        .unwrap()
        .into_iter()
        .find(|v| v.txid == *txid && v.vout == vout)
        .map(|v| (v.amount_sat, v.flags))
        .unwrap_or_else(|| panic!("no utxos row for {txid}:{vout}"))
}

// ── the threshold is the existing uneconomic rule ─────────────────────────

#[test]
fn the_dust_limit_is_the_uneconomic_rule_at_the_default_rate() {
    // At the wallet's default rate (1 sat/vB) a 148-byte P2PKH input costs
    // 148 sat, so a payment of at most 148 sat cannot pay for its own move.
    assert_eq!(DUST_LIMIT_SATS, 148);
    assert!(!is_economic(
        DUST_LIMIT_SATS,
        INPUT_SIZE_P2PKH,
        FeeRate::MINIMUM
    ));
    assert!(is_economic(
        DUST_LIMIT_SATS + 1,
        INPUT_SIZE_P2PKH,
        FeeRate::MINIMUM
    ));
}

// ── incoming dust is booked frozen ────────────────────────────────────────

#[test]
fn incoming_dust_is_booked_frozen() {
    let (_dir, mut ledger) = make_ledger("dust");
    let base = fund(&mut ledger);
    let dust = incoming(DUST_LIMIT_SATS);
    ledger.apply(&mined(&dust, 101)).unwrap();
    ledger.apply(&tip(101)).unwrap();

    let (_v0, flags0) = row(&ledger, &base.txid(), 0);
    assert_eq!(flags0 & FLAG_FROZEN, 0, "a 5000 sat payment is not dust");
    let (amount, flags) = row(&ledger, &dust.txid(), 0);
    assert_eq!(amount, 148);
    assert_ne!(
        flags & FLAG_FROZEN,
        0,
        "an incoming 148 sat payment is booked frozen"
    );
}

#[test]
fn incoming_just_above_the_dust_limit_is_not_frozen() {
    let (_dir, mut ledger) = make_ledger("above");
    fund(&mut ledger);
    let big = incoming(DUST_LIMIT_SATS + 1);
    ledger.apply(&mined(&big, 101)).unwrap();
    ledger.apply(&tip(101)).unwrap();

    let (_amount, flags) = row(&ledger, &big.txid(), 0);
    assert_eq!(
        flags & FLAG_FROZEN,
        0,
        "149 sat pays for its own move — it is not dust"
    );
}

#[test]
fn unconfirmed_dust_is_frozen_at_booking() {
    let (_dir, mut ledger) = make_ledger("unconf");
    fund(&mut ledger);
    let dust = incoming(DUST_LIMIT_SATS);
    ledger.apply(&seen(&dust, 2)).unwrap();

    let (_amount, flags) = row(&ledger, &dust.txid(), 0);
    assert_ne!(
        flags & FLAG_FROZEN,
        0,
        "the flag is set when the coin lands"
    );
}

// ── own change is never frozen ────────────────────────────────────────────

#[test]
fn own_change_output_is_never_frozen() {
    let (_dir, mut ledger) = make_ledger("change");
    let base = fund(&mut ledger);
    // A self tx: spends our coin, pays a friend 4700 and us back 148
    // (change) — fee 152. The change output must stay spendable.
    let spend = tx(
        vec![TxIn {
            prev_out: OutPoint {
                txid: base.txid(),
                vout: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }],
        vec![
            TxOut {
                value: 4700,
                script: p2pkh_script(friend_hash()),
            },
            TxOut {
                value: 148,
                script: p2pkh_script(chg_hash()),
            },
        ],
    );
    ledger.apply(&own_broadcast(&spend)).unwrap();

    let (_amount, flags) = row(&ledger, &spend.txid(), 1);
    assert_eq!(
        flags & FLAG_FROZEN,
        0,
        "a tx spending a coin we track pays ourselves — its 148 sat is change, not dust"
    );
}

#[test]
fn a_mined_direct_dust_payment_is_frozen() {
    // The mined-booking path (no unconfirmed sighting first) freezes too.
    let (_dir, mut ledger) = make_ledger("mined");
    let dust = incoming(DUST_LIMIT_SATS);
    ledger.apply(&mined(&dust, 101)).unwrap();
    ledger.apply(&tip(101)).unwrap();

    let (_amount, flags) = row(&ledger, &dust.txid(), 0);
    assert_ne!(flags & FLAG_FROZEN, 0);
}

#[test]
fn a_coinbase_paying_us_is_not_frozen() {
    let (_dir, mut ledger) = make_ledger("coinbase");
    let cb = RawTx {
        tx_type: 5, // TX_TYPE_COINBASE
        ..incoming(100)
    };
    ledger.apply(&mined(&cb, 101)).unwrap();
    ledger.apply(&tip(101)).unwrap();

    let (amount, flags) = row(&ledger, &cb.txid(), 0);
    assert_eq!(amount, 100);
    assert_eq!(
        flags & FLAG_FROZEN,
        0,
        "coinbase rewards keep their own rules (immature, not frozen)"
    );
}

// ── frozen dust in consolidation: skipped by default, joined opt-in ───────

fn dust_coin(txid_byte: u8, value: u64, frozen: bool) -> ConsolidationCoin {
    ConsolidationCoin {
        coin: Coin {
            outpoint: OutPoint {
                txid: Txid::from_stored([txid_byte; 32]),
                vout: 0,
            },
            amount_sat: value,
            status: TxStatus::Confirmed,
            flags: if frozen { FLAG_FROZEN } else { 0 },
            input_size: INPUT_SIZE_P2PKH,
        },
        input_size: INPUT_SIZE_P2PKH,
    }
}

fn plan_inputs<D>(
    plan: &rl_wallet::coinselect::consolidate::ConsolidationPlan<D>,
) -> Vec<OutPoint> {
    plan.rounds
        .first()
        .map(|r| {
            r.txs
                .iter()
                .flat_map(|t| t.inputs.iter())
                .filter_map(|i| match i.source {
                    rl_wallet::coinselect::consolidate::InputSource::Coin(op) => Some(op),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

#[test]
fn frozen_dust_is_skipped_by_default_consolidation() {
    let dust = dust_coin(0x01, 100, true);
    let real = dust_coin(0x02, 900, false);
    let op = dust.coin.outpoint;
    let coins = vec![dust, real];

    let plan = plan_consolidation(&coins, 1000, "RTMDEST", 148, FeeRate::MINIMUM, 4);
    // The frozen dust is not spendable and stays out; the single remaining
    // coin plans no round.
    assert!(
        plan.rounds.iter().all(|r| r
            .txs
            .iter()
            .all(|t| t.inputs.iter().all(|i| match i.source {
                rl_wallet::coinselect::consolidate::InputSource::Coin(o) => o != op,
                _ => true,
            }))),
        "the default plan must not touch a frozen dust coin"
    );
    assert!(plan.rounds.is_empty(), "a lone coin leaves no round-1 tx");
    assert_eq!(plan.empty_reason, Some(EmptyReason::OneCoin));
}

#[test]
fn the_include_dust_toggle_joins_frozen_dust() {
    let dust = dust_coin(0x01, 100, true);
    let real = dust_coin(0x02, 900, false);
    let op = dust.coin.outpoint;
    let coins = vec![dust, real.clone()];

    let off = plan_consolidation(&coins, 1000, "RTMDEST", 148, FeeRate::MINIMUM, 4);
    let on =
        plan_consolidation_including_dust(&coins, 1000, "RTMDEST", 148, FeeRate::MINIMUM, 4, true);

    assert!(
        off.rounds.is_empty(),
        "default: the frozen dust stays out, a lone coin plans nothing"
    );
    assert_eq!(
        plan_inputs(&on).as_slice(),
        vec![real.coin.outpoint, op].as_slice(),
        "include-dust: both inputs are planned, largest first"
    );
}

#[test]
fn include_dust_does_not_unfreeze_non_dust() {
    // A frozen coin that IS economic (500 sat) is frozen on purpose —
    // include-dust only joins dust-sized frozen coins.
    let frozen_real = dust_coin(0x03, 500, true);
    let small = dust_coin(0x04, 600, false);
    let op = frozen_real.coin.outpoint;

    let plan = plan_consolidation_including_dust(
        &[frozen_real.clone(), small],
        1000,
        "RTMDEST",
        148,
        FeeRate::MINIMUM,
        4,
        true,
    );
    assert!(
        plan_inputs(&plan).iter().all(|o| o != &op),
        "a frozen economic coin is not dust and stays out"
    );
    assert!(
        plan.rounds.is_empty(),
        "a lone economic coin plans no round (nothing else is joinable)"
    );
}

#[test]
fn unfreeze_makes_the_coin_selectable_again() {
    let (_dir, mut ledger) = make_ledger("unfreeze");
    let dust = incoming(DUST_LIMIT_SATS);
    ledger.apply(&mined(&dust, 101)).unwrap();
    ledger.apply(&tip(101)).unwrap();
    let (amount, flags) = row(&ledger, &dust.txid(), 0);
    assert_ne!(flags & FLAG_FROZEN, 0);

    ledger.unfreeze_coin(&dust.txid(), 0).unwrap();
    let (_a, flags2) = row(&ledger, &dust.txid(), 0);
    assert_eq!(flags2 & FLAG_FROZEN, 0, "unfreeze clears the flag");
    assert_eq!(amount, 148);
    // Selectable again (confirmed, plain RTM): sends may take it now.
    let taken = ledger
        .selectable_utxos()
        .unwrap()
        .into_iter()
        .any(|v| v.txid == dust.txid());
    assert!(taken, "an unfrozen confirmed coin is selectable");
}
