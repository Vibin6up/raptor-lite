//! Assets held (P4-B2-1, spec 06): per-asset balances and unique-id ranges.
//!
//! The ledger records asset transfer outputs with `FLAG_ASSET` plus the
//! `CAssetTransfer` amount and unique id (migration v3 columns
//! `utxos.asset_amount` / `asset_unique_id`); asset outputs carry 0 RTM, so
//! asset coins never enter the RTM balances or RTM coin selection; a spent
//! asset coin leaves the selectable set.
//!
//! Vectors: `test-vectors/assets/asset_transfer.json` (PUSHDATA1 form,
//! captured from Core — the long-push detection branch) plus hand-built
//! short-push forms covering the same `CAssetTransfer` layout (the short
//! push branch).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::address::Address;
use rl_primitives::encoding::{Decodable, Decoder, Encodable};
use rl_primitives::hash::Hash160;
use rl_primitives::network::Params;
use rl_primitives::script::Script;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_primitives::{Encoder, Hash256};
use rl_wallet::coinselect::{Coin, FeeRate, select};
use rl_wallet::ledger::{FLAG_ASSET, Ledger, LedgerEvent, TxStatus};

const NET: Params = Params::MAINNET;
/// The captured Core vector (PUSHDATA1 form).
const VEC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../test-vectors/assets/asset_transfer.json"
);
/// Core `COIN`: base units per whole coin (a unique asset's `nAmount`
/// counts its ids as `nAmount / COIN`).
const COIN: i64 = 100_000_000;
/// The vector's asset id (PUSHDATA1 form).
const VECTOR_ASSET_ID: &str = "019e0856aa0f114b9962b9e68a45724a7d90ab6635cf25c744db6ac593982314";
/// The vector's transfer amount in base units (decimals=2, 1.5 units).
const VECTOR_AMOUNT: i64 = 150_000_000;

// ── fixtures ──────────────────────────────────────────────────────────────

/// The vector asset_transfer.json pays this external hash — the wallet's
/// external address in these tests, so the captured row lands here.
fn ext_hash() -> [u8; 20] {
    [
        0x3b, 0xfc, 0xba, 0xf8, 0x31, 0x4c, 0x7d, 0x2f, 0xe7, 0x26, 0x99, 0x8e, 0xe2, 0x5f, 0xa7,
        0x9c, 0x0e, 0x2f, 0x45, 0x6d,
    ]
}
fn chg_hash() -> [u8; 20] {
    [0x22; 20]
}
fn friend_hash() -> [u8; 20] {
    [0x23; 20]
}

/// A full P2PKH script (`76 a9 14 <20> 88 ac`, 25 bytes) — an asset
/// transfer script appends its `OP_ASSET_ID … OP_DROP` suffix after this.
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
    let dir =
        std::env::temp_dir().join(format!("rl-assets-held-{tag}-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn foreign_input(h: u8) -> TxIn {
    TxIn {
        prev_out: OutPoint {
            txid: Txid::from_stored([h; 32]),
            vout: 0,
        },
        script_sig: Vec::new(),
        sequence: 0xffff_ffff,
    }
}

fn input_to(txid: Txid, vout: u32) -> TxIn {
    TxIn {
        prev_out: OutPoint { txid, vout },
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

fn plain_tx(inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> RawTx {
    RawTx {
        version: 2,
        tx_type: 0,
        inputs,
        outputs,
        nlocktime: 0,
        extra_payload: Vec::new(),
    }
}

fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).expect("hex digit"))
        .collect()
}

/// A P2PKH asset transfer script in the SHORT-push form:
/// `<p2pkh h> OP_ASSET_ID <push len> ("rtm" + CAssetTransfer) OP_DROP`.
///
/// `CAssetTransfer` layout (spec 06): `rtm` marker, varstring asset id,
/// 1-byte `is_unique`, optional 8-byte little-endian `nUnique`, 8-byte
/// little-endian `nAmount` (base units; a unique transfer's ids count as
/// `nAmount / COIN`).
fn short_asset_script(
    h: [u8; 20],
    asset_id: &str,
    is_unique: bool,
    unique: Option<u64>,
    n_coins: u64,
) -> Vec<u8> {
    assert!(asset_id.len() <= 127, "test ids use a single length byte");
    let mut msg = Vec::new();
    msg.extend_from_slice(b"rtm");
    msg.push(asset_id.len() as u8);
    msg.extend_from_slice(asset_id.as_bytes());
    msg.push(is_unique as u8);
    if let Some(u) = unique {
        msg.extend_from_slice(&u.to_le_bytes());
    }
    let amount = n_coins as i64 * COIN;
    msg.extend_from_slice(&amount.to_le_bytes());
    assert!(
        msg.len() <= 75,
        "short push form needs a single length byte"
    );

    let mut s = p2pkh_script(h);
    s.push(0xBC); // OP_ASSET_ID
    s.push(msg.len() as u8);
    s.extend_from_slice(&msg);
    s.push(0x75); // OP_DROP
    s
}

/// The asset output script from the captured vector (PUSHDATA1 form):
/// `<p2pkh ext> OP_ASSET_ID OP_PUSHDATA1 <77-byte msg> OP_DROP`.
fn vector_asset_script(ext: [u8; 20]) -> Vec<u8> {
    let raw = std::fs::read_to_string(VEC).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let spk_hex = v["parsed"]["vout"][0]["script_pub_key"].as_str().unwrap();
    let spk = hex_decode(spk_hex);
    assert_eq!(
        &spk[..25],
        &p2pkh_script(ext)[..25],
        "vector pays this external hash"
    );
    spk
}

/// A fresh ledger with `ext`/`chg` registered as the wallet's addresses.
fn new_wallet(ext: [u8; 20], chg: [u8; 20]) -> Ledger {
    let l = Ledger::create(temp_dir("wallet").join("wallet.sqlite"), NET).unwrap();
    let conn = l.db().conn();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 0, 0, ?1)",
        rusqlite::params![p2pkh_addr(ext)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO addresses (account, chain, derivation_index, address) VALUES (0, 1, 0, ?1)",
        rusqlite::params![p2pkh_addr(chg)],
    )
    .unwrap();
    l
}

/// Seen by 2 peers, then mined at `height` → Confirmed (live).
fn seen_then_mined(l: &mut Ledger, tx: &RawTx, height: u64) {
    l.apply(&LedgerEvent::SeenUnconfirmed {
        tx: tx.clone(),
        peers: 2,
    })
    .unwrap();
    l.apply(&LedgerEvent::Mined {
        tx: tx.clone(),
        height,
        block_hash: Hash256::of(&[height as u8; 32]),
    })
    .unwrap();
}

// ---------------------------------------------------------------------------
// 1. Fungible asset (PUSHDATA1 vector form): held, excluded from RTM
// balances/selection, and a spend takes it out of the balance.

#[test]
fn vector_fungible_asset_held_then_spent() {
    let (ext, chg) = (ext_hash(), chg_hash());
    let spk = vector_asset_script(ext);
    let t = Script::new(spk.clone()).asset_transfer().unwrap();
    assert_eq!(t.asset_id, VECTOR_ASSET_ID);
    assert!(!t.is_unique, "vector asset is fungible");
    assert_eq!(t.amount, VECTOR_AMOUNT, "decimals=2 × 1.5 units");
    assert_eq!(t.unique_id, None);

    let mut l = new_wallet(ext, chg);

    // Incoming: the vector's asset transfer (0 RTM) + a plain RTM coin.
    let asset_tx = plain_tx(
        vec![foreign_input(0xaa)],
        vec![TxOut {
            script: spk,
            value: 0,
        }],
    );
    let rtm_tx = plain_tx(vec![foreign_input(0xbb)], vec![out_p2pkh(ext, 5000)]);
    seen_then_mined(&mut l, &asset_tx, 10);
    seen_then_mined(&mut l, &rtm_tx, 11);

    // The asset row carries the transfer data; the RTM row is untouched.
    let rows = l.utxos().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let asset_row = rows
        .iter()
        .find(|r| r.txid == asset_tx.txid())
        .unwrap_or_else(|| panic!("asset row missing: {rows:?}"));
    assert_eq!(asset_row.amount_sat, 0, "asset outputs carry 0 RTM");
    assert!(asset_row.is_asset());
    assert_eq!(asset_row.asset_id.as_deref(), Some(VECTOR_ASSET_ID));
    assert_eq!(asset_row.asset_amount, Some(VECTOR_AMOUNT));
    assert_eq!(asset_row.asset_unique_id, None, "fungible: no unique id");

    // Decision 4: asset coins never count in RTM balances…
    let b = l.balances().unwrap();
    assert_eq!(b.available, 5_000, "RTM only");
    assert_eq!(b.pending, 0);
    assert_eq!(b.instant, 0);
    assert_eq!(b.locked, 0);

    // …or in RTM selection (both are selectable, selection keeps the RTM one).
    let selectable = l.selectable_utxos().unwrap();
    assert_eq!(selectable.len(), 2);
    assert!(selectable.iter().any(|c| c.txid == asset_tx.txid()));
    let coins: Vec<Coin> = selectable.iter().map(Coin::from).collect();
    let sel = select(&coins, 1_000, FeeRate::ECONOMY, Some(0)).unwrap();
    assert_eq!(sel.coins.len(), 1);
    assert_eq!(sel.coins[0].outpoint.txid, rtm_tx.txid());
    assert_eq!(sel.coins[0].flags & FLAG_ASSET, 0);

    // Spend the asset coin: own broadcast marks it spent (Fable F7).
    let spend = plain_tx(
        vec![input_to(asset_tx.txid(), 0)],
        vec![out_p2pkh(friend_hash(), 1_000)],
    );
    l.apply(&LedgerEvent::OwnBroadcast { tx: spend.clone() })
        .unwrap();

    let rows = l.utxos().unwrap();
    let asset_row = rows.iter().find(|r| r.txid == asset_tx.txid()).unwrap();
    assert_eq!(
        asset_row.spent_by,
        Some((spend.txid(), 0)),
        "asset coin spent by our own broadcast"
    );
    // The balance drops: only the RTM coin is left selectable.
    let selectable = l.selectable_utxos().unwrap();
    assert_eq!(selectable.len(), 1);
    assert_eq!(selectable[0].txid, rtm_tx.txid());
    let b = l.balances().unwrap();
    assert_eq!(b.available, 5_000);
    assert_eq!(b.pending, 0);
}

// ---------------------------------------------------------------------------
// 2. Unique asset (short-push form): two adjacent ranges + one far range.

#[test]
fn unique_asset_short_form_records_ranges() {
    let (ext, chg) = (ext_hash(), chg_hash());
    let id = "VECUNIQ";
    let mut l = new_wallet(ext, chg);

    // Three unique coins: [100,102) and [102,105) are adjacent (they merge
    // in queries::assets), [200,201) is far away.
    let mk = |unique_id: u64, n_coins: u64| {
        plain_tx(
            vec![foreign_input(unique_id as u8)],
            vec![TxOut {
                script: short_asset_script(ext, id, true, Some(unique_id), n_coins),
                value: 0,
            }],
        )
    };
    let (u1, u2, u3) = (mk(100, 2), mk(102, 3), mk(200, 1));
    for (tx, h) in [(u1.clone(), 20), (u2.clone(), 21), (u3.clone(), 22)] {
        seen_then_mined(&mut l, &tx, h);
    }

    // Each row records [unique_id, unique_id + amount/COIN) exactly.
    let mut ranges = Vec::new();
    for row in l.utxos().unwrap() {
        assert!(row.is_asset());
        assert_eq!(row.asset_id.as_deref(), Some(id));
        assert_eq!(row.amount_sat, 0, "asset outputs carry 0 RTM");
        let (Some(amount), Some(uid)) = (row.asset_amount, row.asset_unique_id) else {
            panic!("unique row missing transfer data: {row:?}")
        };
        assert_eq!(amount % COIN, 0, "whole coins of ids");
        ranges.push((uid, uid + (amount / COIN) as u64));
    }
    ranges.sort();
    assert_eq!(ranges, [(100u64, 102u64), (102, 105), (200, 201)]);

    // The short form parses through the same CAssetTransfer layout.
    let parsed = Script::new(short_asset_script(ext, id, true, Some(100), 100))
        .asset_transfer()
        .unwrap();
    assert_eq!(parsed.asset_id, id);
    assert!(parsed.is_unique);
    assert_eq!(parsed.unique_id, Some(100));
    assert_eq!(parsed.amount, 100 * COIN);

    // No RTM anywhere: every balance is zero, nothing is selectable for RTM.
    let b = l.balances().unwrap();
    assert_eq!((b.available, b.pending, b.instant, b.locked), (0, 0, 0, 0));
    let selectable = l.selectable_utxos().unwrap();
    assert_eq!(selectable.len(), 3);
    let coins: Vec<Coin> = selectable.iter().map(Coin::from).collect();
    let err = select(&coins, 1_000, FeeRate::ECONOMY, Some(0)).unwrap_err();
    assert!(
        matches!(
            err,
            rl_wallet::coinselect::SelectError::InsufficientFunds { available: 0, .. }
        ),
        "asset-only selection funds nothing: {err}"
    );
}

// ---------------------------------------------------------------------------
// 3. Pre-v3 asset rows back-fill from their stored raw tx on open
//    (decision 2).

#[test]
fn pre_v3_asset_rows_backfill_on_open() {
    let ext = ext_hash();
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(VEC).unwrap()).unwrap();
    let raw = hex_decode(v["raw_hex"].as_str().unwrap());
    let tx = RawTx::decode(&mut Decoder::new(&raw)).unwrap();
    let spk = vector_asset_script(ext);
    let t = Script::new(spk).asset_transfer().unwrap();
    assert_eq!(t.asset_id, VECTOR_ASSET_ID);

    let path = temp_dir("backfill").join("wallet.sqlite");

    // Build a pre-v3 db: v1 + v2, one mined asset row with only the v1-era
    // columns populated (asset_amount / asset_unique_id don't exist yet).
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL").unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version     INTEGER NOT NULL PRIMARY KEY,
                description TEXT    NOT NULL,
                applied_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
            )",
            [],
        )
        .unwrap();
        (rl_store::migrations::v1_initial::MIGRATION.up)(&conn).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (1, 'v1')",
            [],
        )
        .unwrap();
        (rl_store::migrations::v2_ledger::MIGRATION.up)(&conn).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (2, 'v2')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO transactions (txid, raw, status, height, block_hash, time,
                amount_in_sat, amount_out_sat, fee_sat)
             VALUES (?1, ?2, 'Confirmed', 42, ?3, 1700000000, 0, 0, 0)",
            rusqlite::params![
                tx.txid().as_bytes(),
                {
                    let mut e = Encoder::new();
                    tx.encode(&mut e).unwrap();
                    e.finish()
                },
                Hash256::of(&[0x42u8; 32]).as_bytes(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags, asset_id)
             VALUES (?1, 0, ?2, 0, 42, 'Confirmed', 4, ?3)",
            rusqlite::params![tx.txid().as_bytes(), p2pkh_addr(ext), t.asset_id,],
        )
        .unwrap();
        drop(conn);
    }

    // Open migrates to v3 and back-fills the row from its stored raw tx.
    let l = Ledger::open(&path, NET).unwrap();
    let row = l
        .utxos()
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("row missing after backfill"));
    assert_eq!(row.asset_id.as_deref(), Some(VECTOR_ASSET_ID));
    assert_eq!(
        row.asset_amount,
        Some(VECTOR_AMOUNT),
        "back-filled from raw tx"
    );
    assert_eq!(row.asset_unique_id, None);
    assert_eq!(row.height, Some(42));
    assert_eq!(row.status, TxStatus::Confirmed);
}
