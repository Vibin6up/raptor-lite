//! P6-FUT-1: outgoing futures derivation. `Core::futures` lists a future
//! this wallet SENT for another address (the lock output pays an address
//! we don't own) as one `Outgoing` row — recipient, amount, countdown
//! data from the confirming block, never spendable — while a future sent
//! to OUR OWN address stays a single `Incoming` row (our locked coin), a
//! plain send is not listed, and a third party's future (an input we do
//! not track) is not ours to list either.
//!
//! Unit paths (fake-free, no network): the wallet starts empty and the
//! rows are booked straight into the ledger's DB (funding utxo + tx
//! rows), exactly the state the ledger would hold after confirm — so the
//! derivation is tested on the same storage it runs against in production
//! (and a restore that saw the tx re-books these rows too).
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and shuts its core down.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::api::{Core, CoreConfig, CreateWallet, FutureDirection, SecretString};
use rl_core::{Chain, Params};
use rl_primitives::address::Address;
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{FutureTx, OutPoint, RawTx, TxIn, TxOut, Txid};
use rusqlite::{Connection, params};

use crate::core_guard::CoreOnly;

/// Serializes every test here: one `Core` runtime per process. A tokio
/// mutex, not std: the guard is held across `.await` for the whole test.
static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rl-futures-outgoing-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Start a Core on a fresh temp data dir and create the wallet "w".
async fn start_wallet(tag: &str) -> (CoreOnly, PathBuf) {
    let dir = fresh_dir(tag);
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}"));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    (CoreOnly::new(core), dir)
}

const RTM: u64 = 1_000_000_000;

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn wallet_db(dir: &Path) -> Connection {
    Connection::open(dir.join("regtest").join("wallets").join("w.sqlite"))
        .unwrap_or_else(|e| panic!("open wallet db: {e}"))
}

/// A P2PKH script for `h` (OP_DUP OP_HASH160 <20> OP_EQUALVERIFY OP_CHECKSIG).
fn p2pkh_script(h: &[u8; 20]) -> Vec<u8> {
    let mut s = vec![0x76, 0xa9, 0x14];
    s.extend_from_slice(h);
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

/// The regtest display form of the P2PKH address for `h`.
fn addr_of(h: &[u8; 20]) -> String {
    Address::p2pkh(Hash160::from_stored(*h)).display(&Params::REGTEST)
}

/// Serialize `raw` (spec 04 wire layout).
fn raw_bytes(raw: &RawTx) -> Vec<u8> {
    let mut e = Encoder::new();
    raw.encode(&mut e).unwrap();
    e.finish()
}

/// A version-3 type-7 future: one input spending `(source_txid, source_vout)`,
/// the lock output at index 0 paying `amount_sats` to `lock_script`; `-1`
/// disables a trigger (Core `tx_verify.cpp:109`).
fn build_future(
    source_txid: Txid,
    source_vout: u32,
    lock_script: &[u8],
    amount_sats: u64,
    maturity: i32,
    lock_time: i32,
) -> RawTx {
    let payload = FutureTx {
        version: 1,
        maturity,
        lock_time,
        lock_output_index: 0,
        fee: 0,
        updatable_by_destination: false,
        ex_chain_type: 0,
        external_payout_script: vec![],
        external_txid: Txid::ZERO,
        external_confirmations: 0,
        inputs_hash: Hash256::ZERO,
    };
    let mut pe = Encoder::new();
    payload.encode(&mut pe).unwrap();
    RawTx {
        version: 3,
        tx_type: 7,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: source_txid,
                vout: source_vout,
            },
            script_sig: vec![],
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script: lock_script.to_vec(),
        }],
        nlocktime: 0,
        extra_payload: pe.finish(),
    }
}

/// A plain (type-0) send: one input spending `(source_txid, source_vout)`,
/// one output paying `amount_sats` to `script`.
fn build_plain(source_txid: Txid, source_vout: u32, script: &[u8], amount_sats: u64) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: source_txid,
                vout: source_vout,
            },
            script_sig: vec![],
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script: script.to_vec(),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// Book a `transactions` row (what the ledger holds after confirm).
fn insert_tx(conn: &Connection, raw: &RawTx, status: &str, height: Option<i64>, time: i64) -> Txid {
    let txid = raw.txid();
    conn.execute(
        "INSERT INTO transactions (txid, raw, status, height, time) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            txid.as_bytes().to_vec(),
            raw_bytes(raw),
            status,
            height,
            time
        ],
    )
    .unwrap_or_else(|e| panic!("insert tx row: {e}"));
    txid
}

/// Book a `utxos` row. `flags` carries the coin flags (bit1 = 2 FutureLocked).
fn insert_utxo(
    conn: &Connection,
    txid: Txid,
    vout: u32,
    address: &str,
    amount_sat: u64,
    height: Option<i64>,
    flags: i64,
) {
    conn.execute(
        "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'Confirmed', ?6)",
        params![
            txid.as_bytes().to_vec(),
            vout as i64,
            address,
            amount_sat as i64,
            height,
            flags
        ],
    )
    .unwrap_or_else(|e| panic!("insert utxo row: {e}"));
}

/// A funding coin this wallet tracks (the "our own send" gate's input).
fn funding_coin(conn: &Connection, own_addr: &str) -> Txid {
    let f = Txid::of(&[1u8; 32]);
    insert_utxo(conn, f, 0, own_addr, RTM, Some(5), 0);
    f
}

#[tokio::test]
async fn future_to_other_lists_one_outgoing_row() {
    let _guard = lock().await;
    let (core, dir) = start_wallet("to-other").await;
    let own_addr = core.receive_address(None).await;
    let conn = wallet_db(&dir);

    let f = funding_coin(&conn, &own_addr.display(&Params::REGTEST));
    let h = [0x5au8; 20];
    let recipient = addr_of(&h);
    let raw = build_future(f, 0, &p2pkh_script(&h), RTM, 3, -1);
    insert_tx(&conn, &raw, "Confirmed", Some(10), 1_700_000_000);

    let locks = core.futures().await;
    assert_eq!(locks.len(), 1, "one row for our outgoing future: {locks:?}");
    let l = &locks[0];
    assert_eq!(l.direction, FutureDirection::Outgoing);
    assert_eq!(l.recipient.as_deref(), Some(recipient.as_str()));
    assert_eq!(l.amount_sats, RTM);
    assert_eq!(l.maturity, Some(3));
    assert_eq!(l.lock_time, None, "-1 disables the time trigger");
    assert_eq!(l.confirmed_height, Some(10));
    assert_eq!(l.confirmed_time, Some(1_700_000_000));
    assert!(!l.spendable, "an outgoing lock is never spendable by us");
    core.stop();
}

#[tokio::test]
async fn future_to_self_stays_one_incoming_row() {
    let _guard = lock().await;
    let (core, dir) = start_wallet("to-self").await;
    let own_addr = core.receive_address(None).await;
    let own_hash: [u8; 20] = match own_addr {
        Address::P2pkh(h) => *h.as_bytes(),
        other => panic!("own receive address is p2pkh, got {other:?}"),
    };
    let conn = wallet_db(&dir);

    let f = funding_coin(&conn, &own_addr.display(&Params::REGTEST));
    let raw = build_future(f, 0, &p2pkh_script(&own_hash), RTM, -1, -1);
    let g = insert_tx(&conn, &raw, "Confirmed", Some(10), 1_700_000_000);
    // The ledger books the self-paid lock coin as FutureLocked (bit1).
    insert_utxo(
        &conn,
        g,
        0,
        &own_addr.display(&Params::REGTEST),
        RTM,
        Some(10),
        2,
    );

    let locks = core.futures().await;
    assert_eq!(
        locks.len(),
        1,
        "a self future stays one Incoming row (our coin), never an outgoing one: {locks:?}"
    );
    let l = &locks[0];
    assert_eq!(l.direction, FutureDirection::Incoming);
    assert_eq!(l.recipient, None);
    assert_eq!(l.txid, g);
    assert_eq!(l.amount_sats, RTM);
    assert_eq!(l.confirmed_height, Some(10));
    core.stop();
}

#[tokio::test]
async fn non_future_send_is_not_listed() {
    let _guard = lock().await;
    let (core, dir) = start_wallet("plain").await;
    let own_addr = core.receive_address(None).await;
    let conn = wallet_db(&dir);

    let f = funding_coin(&conn, &own_addr.display(&Params::REGTEST));
    let h = [0x5au8; 20];
    let raw = build_plain(f, 0, &p2pkh_script(&h), RTM / 2);
    insert_tx(&conn, &raw, "Confirmed", Some(10), 1_700_000_000);

    assert!(
        core.futures().await.is_empty(),
        "a plain send has no future lock rows"
    );
    core.stop();
}

#[tokio::test]
async fn third_party_future_is_not_ours_to_list() {
    let _guard = lock().await;
    let (core, dir) = start_wallet("third-party").await;
    let conn = wallet_db(&dir);

    // No funding coin: the input is a utxo we never tracked, so this
    // future was not sent BY us even though we saw it.
    let h = [0x5au8; 20];
    let raw = build_future(Txid::of(&[9u8; 32]), 0, &p2pkh_script(&h), RTM, 3, -1);
    insert_tx(&conn, &raw, "Confirmed", Some(10), 1_700_000_000);

    assert!(
        core.futures().await.is_empty(),
        "a third party's future (input not tracked) is not listed"
    );
    core.stop();
}
