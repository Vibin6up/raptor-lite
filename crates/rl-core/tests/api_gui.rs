//! P5-C1-1 acceptance: the rl-core methods the GUI needs — address book
//! labels (`set_label` / `address_book`), the BIP39 word check
//! (`check_words`), the restore birthday (`RestoreWallet.birthday`) and the
//! GUI read-only constants (`FINALITY_DEPTH`, `FEE_PRESETS_SAT_PER_VB`).
//!
//! Unit paths (fake-free, no network): the label round trip shows in
//! `history`, `address_book` lists it and deletion clears both; a BIP39
//! vector passes `check_words` while a bad word names its position, a bad
//! count and a bad checksum say so; a restore with a birthday writes the
//! setting before the first scan (and `None` leaves full history).
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and starts its own core.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::api::{
    Core, CoreConfig, CreateWallet, FEE_PRESETS_SAT_PER_VB, FINALITY_DEPTH, HistoryQuery,
    RestoreSource, RestoreWallet,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_store::WalletDb;
use rl_wallet::coinselect::FeeRate;
use rl_wallet::ledger::{Ledger, LedgerEvent};

/// The canonical BIP39 test vector (all-zero entropy): valid words, valid
/// checksum.
const VECTOR_12: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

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
    let d = std::env::temp_dir().join(format!("rl-api-gui-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Start a Core on a fresh temp data dir and create the wallet (locked).
async fn start_wallet(tag: &str) -> (Core, PathBuf) {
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
        password: rl_core::api::SecretString::new("pw".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    (core, dir)
}

/// Start a Core WITHOUT a wallet (no `create_wallet`).
async fn start_no_wallet(tag: &str) -> Core {
    let cfg = CoreConfig {
        data_dir: fresh_dir(tag),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}"))
}

/// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("regtest").join("wallets").join("w.sqlite")
}

fn p2pkh_script(addr: &Address) -> Vec<u8> {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.push(0x88);
    script.push(0xac);
    script
}

/// A synthetic funding tx paying `addr` (P2PKH) — feeds the ledger without
/// a node.
fn synthetic_funding(addr: &Address, amount_sats: u64) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Txid::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script: p2pkh_script(addr),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// Open a ledger handle on the wallet file (B3-2 per-op pattern).
fn open_ledger(data_dir: &Path) -> Ledger {
    let path = ledger_path(data_dir);
    Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()))
}

/// Record `tx` in the wallet ledger as mined at `height` (plus a tip
/// covering it).
fn feed_ledger(data_dir: &Path, tx: &RawTx, height: u64, block_hash: Hash256) {
    let mut ledger = open_ledger(data_dir);
    ledger
        .apply(&LedgerEvent::Mined {
            tx: tx.clone(),
            height,
            block_hash,
        })
        .unwrap_or_else(|e| panic!("apply Mined: {e}"));
    ledger
        .apply(&LedgerEvent::Tip {
            height,
            pow_verified_through: height,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
}

/// One persisted wallet setting (the shared `settings` table).
fn wallet_setting(data_dir: &Path, key: &str) -> Option<String> {
    let db = WalletDb::open(ledger_path(data_dir)).expect("open wallet db");
    db.settings_get(key).expect("settings_get")
}

// ---------------------------------------------------------------------------
// decision 1 + 2 — labels and the address book

#[tokio::test]
async fn label_round_trip_shows_in_history_and_book() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("label").await;
    let addr = core.receive_address(None).await;

    // Fresh wallet: the book is empty.
    assert!(core.address_book().await.is_empty());

    // Set the label: `address_book` lists it.
    core.set_label(addr.clone(), Some("Alice".into()))
        .await
        .unwrap_or_else(|e| panic!("set_label: {e}"));
    let book = core.address_book().await;
    assert_eq!(book.len(), 1, "{book:?}");
    assert_eq!(book[0].0, addr);
    assert_eq!(book[0].1, "Alice");

    // A funded tx to that address carries the label in `history` — the
    // label resolves through the address book (P3-B4-1).
    let f = synthetic_funding(&addr, 100_000);
    feed_ledger(&dir, &f, 10, Hash256::of(b"block-10"));
    let rows = core.history(HistoryQuery::default()).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].txid, f.txid());
    assert_eq!(rows[0].label.as_deref(), Some("Alice"));

    // The history label filter finds the same row.
    let by_label = core
        .history(HistoryQuery {
            label: Some("Alice".into()),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(by_label.len(), 1, "{by_label:?}");
    assert_eq!(by_label[0].txid, f.txid());

    // Upsert: relabel in place (no second row).
    core.set_label(addr.clone(), Some("Bob".into()))
        .await
        .unwrap_or_else(|e| panic!("relabel: {e}"));
    let book2 = core.address_book().await;
    assert_eq!(book2.len(), 1, "one row after upsert: {book2:?}");
    assert_eq!(book2[0].1, "Bob");
    let rows2 = core.history(HistoryQuery::default()).await;
    assert_eq!(rows2[0].label.as_deref(), Some("Bob"));

    // Delete (`None`): the row leaves the book and history.
    core.set_label(addr, None)
        .await
        .unwrap_or_else(|e| panic!("delete: {e}"));
    assert!(core.address_book().await.is_empty());
    let rows3 = core.history(HistoryQuery::default()).await;
    assert_eq!(rows3.len(), 1);
    assert_eq!(rows3[0].label, None);
    core.shutdown().await;
}

#[tokio::test]
async fn label_api_without_wallet_is_typed_or_empty() {
    let _lock = lock().await;
    let core = start_no_wallet("nw").await;
    let addr = Address::p2pkh(Hash160::ZERO);

    // No wallet: `set_label` is a typed error…
    match core.set_label(addr, Some("x".into())).await {
        Err(rl_core::api::CoreError::NoWallet) => {}
        other => panic!("expected NoWallet, got {other:?}"),
    }
    // …`address_book` reads as empty (the history pattern).
    assert!(core.address_book().await.is_empty());
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// decision 3 — the BIP39 word check

#[tokio::test]
async fn check_words_vector_passes_and_errors_name_cases() {
    let _lock = lock().await;
    let core = start_no_wallet("words").await;

    // The BIP39 vector passes (count, vocabulary, checksum).
    core.check_words(VECTOR_12)
        .await
        .unwrap_or_else(|e| panic!("valid vector must pass: {e}"));

    // A bad word names its 0-indexed position.
    let mut bad = VECTOR_12.split_whitespace().collect::<Vec<_>>();
    bad[3] = "zzzz";
    match core.check_words(&bad.join(" ")).await {
        Err(rl_core::api::WordError::Unknown { position }) => assert_eq!(position, 3),
        other => panic!("expected Unknown at 3, got {other:?}"),
    }

    // A bad count says so.
    match core.check_words("abandon ability able").await {
        Err(rl_core::api::WordError::Count) => {}
        other => panic!("expected Count, got {other:?}"),
    }

    // A bad checksum says so ("zoo" is a vocabulary word; only the
    // checksum of the all-zero-entropy vector is "about").
    let mut bad_check = VECTOR_12.split_whitespace().collect::<Vec<_>>();
    bad_check[11] = "zoo";
    match core.check_words(&bad_check.join(" ")).await {
        Err(rl_core::api::WordError::Checksum) => {}
        other => panic!("expected Checksum, got {other:?}"),
    }
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// decision 4 — the restore birthday

#[tokio::test]
async fn restore_with_birthday_writes_the_setting() {
    let _lock = lock().await;
    let dir = fresh_dir("birth");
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

    let b = 1_700_000_000i64;
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: rl_core::api::SecretString::new("pw".to_string()),
        source: RestoreSource::Mnemonic {
            words: VECTOR_12.to_string(),
            passphrase: None,
        },
        birthday: Some(b),
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));

    // Written to the `birthday` setting before the first scan (PLAN §6.9);
    // the restore's `scan_from = 1` stands beside it.
    assert_eq!(wallet_setting(&dir, "birthday"), Some(b.to_string()));
    assert_eq!(wallet_setting(&dir, "scan_from"), Some("1".to_string()));
    core.shutdown().await;
}

#[tokio::test]
async fn restore_without_birthday_keeps_full_history() {
    let _lock = lock().await;
    let dir = fresh_dir("nobirth");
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

    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: rl_core::api::SecretString::new("pw".to_string()),
        source: RestoreSource::Mnemonic {
            words: VECTOR_12.to_string(),
            passphrase: None,
        },
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));

    // `None` = full history: no `birthday` setting at all.
    assert_eq!(wallet_setting(&dir, "birthday"), None);
    assert_eq!(wallet_setting(&dir, "scan_from"), Some("1".to_string()));
    core.shutdown().await;
}

#[tokio::test]
async fn restore_negative_birthday_clamps_to_zero() {
    let _lock = lock().await;
    let dir = fresh_dir("negbirth");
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

    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: rl_core::api::SecretString::new("pw".to_string()),
        source: RestoreSource::Mnemonic {
            words: VECTOR_12.to_string(),
            passphrase: None,
        },
        birthday: Some(-5),
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));

    // Mirrors the importers' `unwrap_or(0)`: zero, never negative.
    assert_eq!(wallet_setting(&dir, "birthday"), Some("0".to_string()));
    core.shutdown().await;
}

// ---------------------------------------------------------------------------
// decision 5 — the GUI read-only constants track rl-wallet

#[tokio::test]
async fn gui_constants_track_rl_wallet() {
    let _lock = lock().await;

    // The depth is rl-wallet's ledger constant (6).
    assert_eq!(FINALITY_DEPTH, rl_wallet::ledger::FINALITY_DEPTH);
    assert_eq!(FINALITY_DEPTH, 6);

    // The presets are FeeRate's sat/kB presets in sat/vB — economy,
    // normal, priority — so a preset change lands here automatically.
    assert_eq!(
        FEE_PRESETS_SAT_PER_VB,
        [
            FeeRate::ECONOMY.sat_per_kb() / 1_000,
            FeeRate::NORMAL.sat_per_kb() / 1_000,
            FeeRate::PRIORITY.sat_per_kb() / 1_000,
        ]
        .map(|v| v as u32)
    );
    assert_eq!(FEE_PRESETS_SAT_PER_VB, [1, 2, 5]);
}
