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
//! P5-C1-2 acceptance (closed lane): `export_words` gives `WrongPassword`
//! on a wrong password and the BIP39 vector words on the right one (an
//! xpub wallet has no words — `NoWords`); after `change_password`,
//! `unlock(old)` fails and `unlock(new)` works; a `SendAmount::Max` draft
//! spends every spendable RTM coin into one output (amount + fee = total,
//! no change), refusing sub-dust and insufficient results.
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! live lock (chainlock_live pattern) and starts its own core.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::api::{
    Core, CoreConfig, CoreError, CreateWallet, Draft, FEE_PRESETS_SAT_PER_VB, FINALITY_DEPTH,
    HistoryQuery, RestoreSource, RestoreWallet, SecretString, SendAmount, SendRequest,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_store::WalletDb;
use rl_wallet::coinselect::FeeRate;
use rl_wallet::keys::{Keychain, Mnemonic};
use rl_wallet::ledger::{Ledger, LedgerEvent};

use crate::core_guard::CoreOnly;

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
        password: rl_core::api::SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    (CoreOnly::new(core), dir)
}

/// Start a Core WITHOUT a wallet (no `create_wallet`).
async fn start_no_wallet(tag: &str) -> CoreOnly {
    let cfg = CoreConfig {
        data_dir: fresh_dir(tag),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")))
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

    // Fresh wallet: both halves of the book are empty.
    assert!(core.address_book().await.is_empty());
    assert!(core.own_labels().await.is_empty());

    // Set the label: P6-BOOK-1 — the address is OURS, so the row lands
    // in the OWN half, not the contact book (and needs no replace flag).
    core.set_label(addr.clone(), Some("Alice".into()), false)
        .await
        .unwrap_or_else(|e| panic!("set_label: {e}"));
    assert!(
        core.address_book().await.is_empty(),
        "an own label is no contact"
    );
    let own = core.own_labels().await;
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(own[0].0, addr);
    assert_eq!(own[0].1, "Alice");

    // A funded tx to that address carries the label in `history` — the
    // label resolves through the address book (P3-B4-1), own rows
    // included.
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

    // Upsert: relabel in place without the replace flag — an own-address
    // label is the wallet's own name, never a contact overwrite (no
    // second row).
    core.set_label(addr.clone(), Some("Bob".into()), false)
        .await
        .unwrap_or_else(|e| panic!("relabel: {e}"));
    let own2 = core.own_labels().await;
    assert_eq!(own2.len(), 1, "one row after upsert: {own2:?}");
    assert_eq!(own2[0].1, "Bob");
    assert!(core.address_book().await.is_empty());
    let rows2 = core.history(HistoryQuery::default()).await;
    assert_eq!(rows2[0].label.as_deref(), Some("Bob"));

    // Delete (`None`): the row leaves the book and history.
    core.set_label(addr, None, false)
        .await
        .unwrap_or_else(|e| panic!("delete: {e}"));
    assert!(core.address_book().await.is_empty());
    assert!(core.own_labels().await.is_empty());
    let rows3 = core.history(HistoryQuery::default()).await;
    assert_eq!(rows3.len(), 1);
    assert_eq!(rows3[0].label, None);
    core.stop();
}

#[tokio::test]
async fn gui_label_choice_reads_back_on_the_labelled_tx_only() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("labelgui").await;

    // Two received payments to two distinct addresses of ours (P5-FX-018,
    // The owner's D6): the GUI's address choice for a RECEIVED tx is our
    // RECEIVING output, so each edit's write lands on that tx's own
    // receiving address — the address Core resolves the tx's label from.
    let a = core.receive_address(None).await;
    let fa = synthetic_funding(&a, 100_000);
    feed_ledger(&dir, &fa, 10, Hash256::of(b"block-10"));
    let b = core.receive_address(None).await;
    assert_ne!(a, b, "two distinct receive addresses");
    let fb = synthetic_funding(&b, 200_000);
    feed_ledger(&dir, &fb, 11, Hash256::of(b"block-11"));

    // The first tx's edit writes its receiving output (a): the label shows
    // on THAT tx in `history` — and on no other. (Own-address labels,
    // P6-BOOK-1: no replace flag needed.)
    core.set_label(a.clone(), Some("Alice".into()), false)
        .await
        .unwrap_or_else(|e| panic!("set_label: {e}"));
    let rows = core.history(HistoryQuery::default()).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let la = rows
        .iter()
        .find(|r| r.txid == fa.txid())
        .expect("the first tx is listed");
    let lb = rows
        .iter()
        .find(|r| r.txid == fb.txid())
        .expect("the second tx is listed");
    assert_eq!(
        la.label.as_deref(),
        Some("Alice"),
        "the labelled tx shows it"
    );
    assert_eq!(lb.label, None, "no other tx carries it");

    // The second tx's edit writes its OWN receiving output (b): the labels
    // resolve per-tx from the outputs, never cross-wired.
    core.set_label(b.clone(), Some("Bob".into()), false)
        .await
        .unwrap_or_else(|e| panic!("set_label: {e}"));
    let rows = core.history(HistoryQuery::default()).await;
    let la = rows
        .iter()
        .find(|r| r.txid == fa.txid())
        .expect("the first tx is listed");
    let lb = rows
        .iter()
        .find(|r| r.txid == fb.txid())
        .expect("the second tx is listed");
    assert_eq!(
        la.label.as_deref(),
        Some("Alice"),
        "the first tx keeps its label"
    );
    assert_eq!(
        lb.label.as_deref(),
        Some("Bob"),
        "the second tx shows its own"
    );

    // The label filter (the GUI's label view) finds exactly the matching tx.
    let by_bob = core
        .history(HistoryQuery {
            label: Some("Bob".into()),
            ..HistoryQuery::default()
        })
        .await;
    assert_eq!(by_bob.len(), 1, "{by_bob:?}");
    assert_eq!(by_bob[0].txid, fb.txid());

    core.stop();
}

#[tokio::test]
async fn label_api_without_wallet_is_typed_or_empty() {
    let _lock = lock().await;
    let core = start_no_wallet("nw").await;
    let addr = Address::p2pkh(Hash160::ZERO);

    // No wallet: `set_label` is a typed error…
    match core.set_label(addr, Some("x".into()), true).await {
        Err(rl_core::api::CoreError::NoWallet) => {}
        other => panic!("expected NoWallet, got {other:?}"),
    }
    // …both halves of the book read as empty (the history pattern).
    assert!(core.address_book().await.is_empty());
    assert!(core.own_labels().await.is_empty());
    core.stop();
}

/// P5-FX-025: names are 1–64 visible characters with no control
/// characters — Core refuses violations with the typed `BadLabel` error
/// and the book stays untouched by a refused write.
#[tokio::test]
async fn set_label_refuses_control_chars_and_long_names() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("labelval").await;
    let addr = core.receive_address(None).await;

    // A control character is refused…
    match core
        .set_label(addr.clone(), Some("Al\u{1}ice".to_string()), false)
        .await
    {
        Err(rl_core::api::CoreError::BadLabel(reason)) => {
            assert!(reason.contains("control"), "{reason}")
        }
        other => panic!("expected BadLabel, got {other:?}"),
    }
    // …so is a 65-character name…
    match core
        .set_label(addr.clone(), Some("a".repeat(65)), false)
        .await
    {
        Err(rl_core::api::CoreError::BadLabel(reason)) => {
            assert!(reason.contains("longer"), "{reason}")
        }
        other => panic!("expected BadLabel, got {other:?}"),
    }
    // …and a whitespace-only name (empty after trimming).
    match core
        .set_label(addr.clone(), Some("   ".into()), false)
        .await
    {
        Err(rl_core::api::CoreError::BadLabel(reason)) => {
            assert!(reason.contains("empty"), "{reason}")
        }
        other => panic!("expected BadLabel, got {other:?}"),
    }
    // The refusals wrote nothing (to either half of the book).
    assert!(core.address_book().await.is_empty());
    assert!(core.own_labels().await.is_empty());

    // 64 characters is accepted (the limit is inclusive). P6-BOOK-1:
    // the address is ours, so the row lands in the OWN half and the
    // replace flag never fires there.
    core.set_label(addr.clone(), Some("a".repeat(64)), false)
        .await
        .unwrap_or_else(|e| panic!("64-char name: {e}"));
    assert!(
        core.address_book().await.is_empty(),
        "an own label is no contact"
    );
    let own = core.own_labels().await;
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(own[0].1, "a".repeat(64));
    core.stop();
}

/// P6-BOOK-1 (contract change): overwriting an existing CONTACT name
/// needs the explicit replace flag — without it the typed
/// `LabelAlreadySaved` names the saved name and nothing is written;
/// with it the row updates in place. Own-address labels bypass the
/// guard entirely (they are the wallet's own name, not a contact's).
#[tokio::test]
async fn set_label_contact_overwrite_needs_the_replace_flag() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("bookreplace").await;
    // A foreign address (not derivable from this wallet's keys): a
    // contact.
    let contact = Address::p2pkh(Hash160::ZERO);

    // First write: no existing row — always allowed, lands in the
    // contact half (never the own half).
    core.set_label(contact.clone(), Some("Rent".into()), false)
        .await
        .unwrap_or_else(|e| panic!("first contact write: {e}"));
    let book = core.address_book().await;
    assert_eq!(book.len(), 1, "{book:?}");
    assert_eq!(book[0].0, contact);
    assert_eq!(book[0].1, "Rent");
    assert!(
        core.own_labels().await.is_empty(),
        "a contact label is never an own label"
    );

    // Overwriting the name WITHOUT replace: the typed error names the
    // saved name, and the row is untouched.
    match core
        .set_label(contact.clone(), Some("Rent 2".into()), false)
        .await
    {
        Err(rl_core::api::CoreError::LabelAlreadySaved { existing }) => {
            assert_eq!(existing, "Rent");
        }
        other => panic!("expected LabelAlreadySaved, got {other:?}"),
    }
    let book = core.address_book().await;
    assert_eq!(book.len(), 1, "{book:?}");
    assert_eq!(book[0].1, "Rent", "the refused write changed nothing");

    // WITH replace: the row updates in place (still one row, new name).
    core.set_label(contact.clone(), Some("Rent 2".into()), true)
        .await
        .unwrap_or_else(|e| panic!("replace write: {e}"));
    let book = core.address_book().await;
    assert_eq!(book.len(), 1, "{book:?}");
    assert_eq!(book[0].1, "Rent 2");

    // Deleting a contact works without the flag (deletion is not an
    // overwrite).
    core.set_label(contact, None, false)
        .await
        .unwrap_or_else(|e| panic!("contact delete: {e}"));
    assert!(core.address_book().await.is_empty());

    // Own-address labels bypass the guard: a fresh receive address
    // re-labelled WITHOUT the flag just upserts (kind `own`).
    let own = core.receive_address(None).await;
    core.set_label(own.clone(), Some("Home".into()), false)
        .await
        .unwrap_or_else(|e| panic!("own first write: {e}"));
    core.set_label(own.clone(), Some("Home 2".into()), false)
        .await
        .unwrap_or_else(|e| panic!("own re-label needs no flag: {e}"));
    let owns = core.own_labels().await;
    assert_eq!(owns.len(), 1, "{owns:?}");
    assert_eq!(owns[0].0, own);
    assert_eq!(owns[0].1, "Home 2");
    core.stop();
}

/// P6-BOOK-1: history label resolution reads BOTH halves of the book —
/// an own-address label (kind `own`) and a contact label (kind
/// `contact`) resolve exactly as before the split (P3-B4-1 must not
/// change).
#[tokio::test]
async fn history_resolves_labels_through_both_book_halves() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("bookhist").await;

    // Half one (own): a payment to our labelled receive address.
    let own = core.receive_address(None).await;
    core.set_label(own.clone(), Some("Coffee".into()), false)
        .await
        .unwrap_or_else(|e| panic!("label own: {e}"));
    let f = synthetic_funding(&own, 100_000);
    feed_ledger(&dir, &f, 10, Hash256::of(b"block-10"));

    // Half two (contact): a tx that pays a labelled contact AND one of
    // our addresses (so the ledger keeps it). The FIRST labelled output
    // is the contact's — its label wins.
    let contact = Address::p2pkh(Hash160::ZERO);
    core.set_label(contact.clone(), Some("Rent".into()), false)
        .await
        .unwrap_or_else(|e| panic!("label contact: {e}"));
    let other = core.receive_address(None).await;
    let spend = RawTx {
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
        outputs: vec![
            TxOut {
                value: 50_000,
                script: p2pkh_script(&contact),
            },
            TxOut {
                value: 40_000,
                script: p2pkh_script(&other),
            },
        ],
        nlocktime: 0,
        extra_payload: vec![],
    };
    feed_ledger(&dir, &spend, 11, Hash256::of(b"block-11"));

    let rows = core.history(HistoryQuery::default()).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let by_own = rows
        .iter()
        .find(|r| r.txid == f.txid())
        .expect("funding tx");
    assert_eq!(
        by_own.label.as_deref(),
        Some("Coffee"),
        "own label resolves"
    );
    let by_contact = rows
        .iter()
        .find(|r| r.txid == spend.txid())
        .expect("spend tx");
    assert_eq!(
        by_contact.label.as_deref(),
        Some("Rent"),
        "contact label resolves"
    );
    core.stop();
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
    core.stop();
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
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));

    let b = 1_700_000_000i64;
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: rl_core::api::SecretString::new("Kp4!zW9#mQ2x".to_string()),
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
    core.stop();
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
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));

    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: rl_core::api::SecretString::new("Kp4!zW9#mQ2x".to_string()),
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
    core.stop();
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
    let core = CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")));

    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: rl_core::api::SecretString::new("Kp4!zW9#mQ2x".to_string()),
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
    core.stop();
}

// ---------------------------------------------------------------------------
// decision 5 — the GUI read-only constants track rl-wallet

#[tokio::test]
async fn gui_constants_track_rl_wallet() {
    let _lock = lock().await;

    // The depth is rl-wallet's ledger constant (6).
    assert_eq!(FINALITY_DEPTH, rl_wallet::ledger::FINALITY_DEPTH);
    assert_eq!(FINALITY_DEPTH, 6);

    // The presets are FeeRate's sat/kB presets in sat/vB — minimum,
    // priority — so a preset change lands here automatically.
    assert_eq!(
        FEE_PRESETS_SAT_PER_VB,
        [
            FeeRate::MINIMUM.sat_per_kb() / 1_000,
            FeeRate::PRIORITY.sat_per_kb() / 1_000,
        ]
        .map(|v| v as u32)
    );
    // P6-V06 (finding 068 item 2): the limits the GUI and the CLI read are
    // rl-wallet's one definition.
    assert_eq!(
        rl_core::api::FEE_RATE_MIN_SAT_PER_VB,
        FeeRate::MIN_SAT_PER_VB
    );
    assert_eq!(
        rl_core::api::FEE_RATE_MAX_SAT_PER_VB,
        FeeRate::MAX_SAT_PER_VB
    );
    assert_eq!(rl_core::api::DUST_SATS, rl_wallet::coinselect::DUST_P2PKH);
    assert_eq!(
        (
            rl_core::api::FEE_RATE_MIN_SAT_PER_VB,
            rl_core::api::FEE_RATE_MAX_SAT_PER_VB,
            rl_core::api::DUST_SATS
        ),
        (1, 1_000, 546)
    );
    // P6-V06 (finding 004, the owner, 11-22): Minimum 1 and Priority 2 sat/vB.
    assert_eq!(FEE_PRESETS_SAT_PER_VB.as_slice(), [1, 2].as_slice());
}

/// P6-V06 (finding 004, the owner, 11-22): a draft with no fee rate (the GUI's
/// Minimum chip, the CLI without `--fee-rate`) and no stored setting pays
/// the Minimum preset — exactly `size × 1` sat.
#[tokio::test]
async fn a_default_send_pays_size_times_one_sat() {
    let _lock = lock().await;
    let dir = fresh_dir("deffee");
    let core = start_core_in(&dir);
    restore_vector_wallet(&core, &dir).await;

    let a1 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a1, 1_000_000),
        10,
        Hash256::of(b"block-10"),
    );

    let draft = core
        .draft_send(SendRequest {
            to: Address::p2pkh(Hash160::of(&[0xCD_u8; 20])),
            amount: SendAmount::Sats(400_000),
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send: {e}"));

    // One input, payment + change (226 B): the fee is the size at 1 sat/vB.
    assert_eq!(draft.change_index, Some(1), "{draft:?}");
    assert_eq!(
        draft.miner_fee_sats,
        u64::from(draft.size_bytes),
        "{draft:?}"
    );
    core.stop();
}

// ---------------------------------------------------------------------------
// P5-C1-2 — closed lane: export words, change password, send Max,
// zeroized confirm

/// Start a Core on a given data dir (no wallet).
fn start_core_in(dir: &Path) -> CoreOnly {
    let cfg = CoreConfig {
        data_dir: dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    CoreOnly::new(Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}")))
}

/// Restore a wallet from the BIP39 vector under the password "pw".
/// P6-X77-f1: also clears the saved first-scan-pending flag the restore
/// wrote — these tests stand for settled wallets (they fund
/// synthetically, never run the first scan). Must match
/// `FIRST_SCAN_PENDING_KEY` in `crates/rl-core/src/send.rs`.
async fn restore_vector_wallet(core: &Core, dir: &Path) {
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Mnemonic {
            words: VECTOR_12.to_string(),
            passphrase: None,
        },
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
    let db =
        rl_store::WalletDb::open(ledger_path(dir)).unwrap_or_else(|e| panic!("open ledger: {e}"));
    db.settings_set("first_scan_pending", "0")
        .unwrap_or_else(|e| panic!("settings_set: {e}"));
}

#[tokio::test]
async fn export_words_wrong_password_typed_right_password_vector() {
    let _lock = lock().await;
    let dir = fresh_dir("exportw");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // Wrong password: the typed error, before any word is read.
    match core
        .export_words(SecretString::new("nope".to_string()))
        .await
    {
        Err(CoreError::WrongPassword) => {}
        other => panic!("expected WrongPassword, got {other:?}"),
    }

    // Right password: exactly the BIP39 vector words, in order.
    let words = core
        .export_words(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("export_words: {e}"));
    let expected: Vec<&str> = VECTOR_12.split_whitespace().collect();
    assert_eq!(words.as_slice(), &expected);
    core.stop();
}

#[tokio::test]
async fn export_words_xpub_wallet_has_no_words() {
    let _lock = lock().await;
    let dir = fresh_dir("exportxpub");
    let core = start_core_in(&dir);

    // The xpub of the vector's wallet (same mnemonic, public form):
    // restoring it stores a vault WITHOUT words.
    let m = Mnemonic::from_words(VECTOR_12).unwrap_or_else(|e| panic!("mnemonic: {e}"));
    let kc = Keychain::from_mnemonic(&m, "", &Params::REGTEST)
        .unwrap_or_else(|e| panic!("keychain: {e}"));
    let xpub = kc
        .xpub_for_account(0)
        .unwrap_or_else(|e| panic!("xpub: {e}"))
        .to_string();

    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Xpub(xpub),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));

    // A WIF/xpub wallet has no BIP39 words to export.
    match core
        .export_words(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
    {
        Err(CoreError::NoWords) => {}
        other => panic!("expected NoWords, got {other:?}"),
    }
    core.stop();
}

#[tokio::test]
async fn change_password_old_unlock_fails_new_works() {
    let _lock = lock().await;
    let dir = fresh_dir("chpw");
    let core = start_core_in(&dir);
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));

    // A wrong OLD password is typed and leaves the row untouched.
    match core
        .change_password(
            SecretString::new("bad".to_string()),
            SecretString::new("Zx8$Lm3!qR7v".to_string()),
        )
        .await
    {
        Err(CoreError::WrongPassword) => {}
        other => panic!("expected WrongPassword, got {other:?}"),
    }
    // (The old password still works after the refused change.)
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock(pw) after refused change: {e}"));

    // The real change: one DB transaction re-encrypts the vault blob
    // under the new password (fresh nonce, PLAN §6.2).
    core.change_password(
        SecretString::new("Kp4!zW9#mQ2x".to_string()),
        SecretString::new("Zx8$Lm3!qR7v".to_string()),
    )
    .await
    .unwrap_or_else(|e| panic!("change_password: {e}"));

    // unlock(old) now fails…
    match core
        .unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
    {
        Err(CoreError::WrongPassword) => {}
        other => panic!("old password must no longer unlock, got {other:?}"),
    }
    // …and unlock(new) works.
    core.unlock(SecretString::new("Zx8$Lm3!qR7v".to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock(new): {e}"));
    core.stop();
}

#[tokio::test]
async fn max_send_spendable_total_single_output() {
    let _lock = lock().await;
    let dir = fresh_dir("maxsend");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // Two spendable coins on fresh receive addresses.
    let a1 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a1, 100_000),
        10,
        Hash256::of(b"block-10"),
    );
    let a2 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a2, 50_000),
        11,
        Hash256::of(b"block-11"),
    );

    let to = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    let draft = core
        .draft_send(SendRequest {
            to: to.clone(),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send Max: {e}"));

    // ONE output (no change), at the destination…
    assert_eq!(draft.outputs.len(), 1, "one output: {draft:?}");
    assert_eq!(draft.outputs[0].address, Some(to));
    // …and amount + miner fee = the spendable total.
    let amount = draft.outputs[0]
        .value_sats
        .expect("the draft shows the Max amount");
    assert_eq!(amount + draft.miner_fee_sats, 150_000);
    assert!(draft.miner_fee_sats > 0);
    core.stop();
}

#[tokio::test]
async fn max_send_refuses_insufficient_funds() {
    let _lock = lock().await;
    let dir = fresh_dir("maxinsuf");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // One 100-sat coin: the one-output miner fee (192 B × 1 sat/vB = 192,
    // the Minimum default since P6-V06) outstrips it. P6-X81: an incoming
    // payment of at most 148 sat is booked FROZEN (auto-dust), so the max
    // send has no spendable coin at all and refuses, pointing at the freeze.
    let a1 = core.receive_address(None).await;
    feed_ledger(&dir, &synthetic_funding(&a1, 100), 10, Hash256::of(b"b10"));

    let to = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    match core
        .draft_send(SendRequest {
            to,
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
    {
        Err(CoreError::Other(msg)) => {
            assert!(msg.starts_with("no spendable coins to send"), "{msg}");
            assert!(msg.contains("frozen"), "{msg}");
            assert!(msg.contains("unfreeze it to include it"), "{msg}");
        }
        other => panic!("expected the frozen-dust refusal, got {other:?}"),
    }
    core.stop();
}

#[tokio::test]
async fn max_send_refuses_sub_dust_result() {
    let _lock = lock().await;
    let dir = fresh_dir("maxdust");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // One 700-sat coin: the 192-sat fee (192 B × 1 sat/vB, the Minimum
    // default since P6-V06; was 800 sat at 2 sat/vB) leaves 508 sats —
    // below the 546 sat dust threshold, so Max refuses instead of drafting
    // a rejected tx.
    let a1 = core.receive_address(None).await;
    feed_ledger(&dir, &synthetic_funding(&a1, 700), 10, Hash256::of(b"b10"));

    let to = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    match core
        .draft_send(SendRequest {
            to,
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
    {
        Err(CoreError::Other(m)) => {
            assert!(m.contains("sub-dust"), "names the sub-dust refusal: {m}")
        }
        other => panic!("expected the sub-dust refusal, got {other:?}"),
    }
    core.stop();
}

// ---------------------------------------------------------------------------
// P6-F001 — Send Max spends only spendable coins (finding 001). Each of the
// three non-spendable shapes — an immature coinbase, a frozen coin and an
// asset coin — beside a spendable RTM coin is left in place: the draft's
// inputs are exactly the spendable coins, amount + fee equals their sum,
// and a warning names what was left out.

/// A synthetic coinbase (`tx_type` 5) minting `addr` — recorded by the
/// ledger as `is_coinbase`, so it is spendable only at 101 confirmations
/// (P6-X36: Core's wallet rule).
fn synthetic_coinbase(addr: &Address, amount_sats: u64) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 5,
        inputs: vec![],
        outputs: vec![TxOut {
            value: amount_sats,
            script: p2pkh_script(addr),
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// A synthetic asset-transfer output paying `addr`: the 25-byte P2PKH frame
/// (the payee) plus the trailing `CAssetTransfer` serialization in the
/// short-push layout (`OP_ASSET_ID <len> "rtm" <payload>`), so the ledger
/// flags the coin `FLAG_ASSET`.
fn synthetic_asset_funding(addr: &Address, amount_sats: u64) -> RawTx {
    let mut script = p2pkh_script(addr);
    // CAssetTransfer: var-string asset id (1 byte, 0xAB) | isUnique (false)
    // | i64 amount LE.
    let payload: Vec<u8> = vec![0x01, 0xAB, 0x00, 1, 0, 0, 0, 0, 0, 0, 0];
    script.push(0xBC);
    script.push(payload.len() as u8);
    script.extend_from_slice(b"rtm");
    script.extend_from_slice(&payload);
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
            script,
        }],
        nlocktime: 0,
        extra_payload: vec![],
    }
}

/// The finding's shared shape: the Max draft spends EXACTLY the 100_000 sat
/// coin on `spendable` (inputs are just that coin, amount + fee = 100_000,
/// one output at the destination) and a warning names the coin left out
/// (its name contains `needle`).
fn assert_max_leaves_one_out(draft: &Draft, spendable: &Address, needle: &str) {
    assert_eq!(
        draft.inputs.len(),
        1,
        "exactly the spendable coins: {draft:?}"
    );
    assert_eq!(draft.inputs[0].address, Some(spendable.clone()));
    assert_eq!(draft.outputs.len(), 1, "one output: {draft:?}");
    let amount = draft.outputs[0]
        .value_sats
        .expect("the draft shows the Max amount");
    assert_eq!(
        amount + draft.miner_fee_sats,
        100_000,
        "amount + fee = the spendable sum"
    );
    assert!(
        draft.warnings.iter().any(|w| w.contains(needle)),
        "a warning names the left-out coin: {draft:?}"
    );
}

#[tokio::test]
async fn max_send_leaves_out_immature_coinbase() {
    let _lock = lock().await;
    let dir = fresh_dir("maximm");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // One spendable coin…
    let a1 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a1, 100_000),
        10,
        Hash256::of(b"b10"),
    );
    // …and a coinbase minted at the tip: one confirmation, far below the
    // 101 confirmations a reward needs, so the ledger flags it `immature`.
    let a2 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_coinbase(&a2, 60_000),
        10,
        Hash256::of(b"b10c"),
    );

    let to = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    let draft = core
        .draft_send(SendRequest {
            to,
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send Max: {e}"));
    assert_max_leaves_one_out(&draft, &a1, "immature");
    core.stop();
}

#[tokio::test]
async fn max_send_leaves_out_frozen_coin() {
    let _lock = lock().await;
    let dir = fresh_dir("maxfrz");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // One spendable coin…
    let a1 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a1, 100_000),
        10,
        Hash256::of(b"b10"),
    );
    // …and a second coin the user froze.
    let a2 = core.receive_address(None).await;
    let fund2 = synthetic_funding(&a2, 60_000);
    feed_ledger(&dir, &fund2, 11, Hash256::of(b"b11"));
    let ledger = open_ledger(&dir);
    ledger
        .freeze_coin(&fund2.txid(), 0)
        .unwrap_or_else(|e| panic!("freeze_coin: {e}"));

    let to = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    let draft = core
        .draft_send(SendRequest {
            to,
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send Max: {e}"));
    assert_max_leaves_one_out(&draft, &a1, "frozen");
    core.stop();
}

#[tokio::test]
async fn max_send_leaves_out_asset_coin() {
    let _lock = lock().await;
    let dir = fresh_dir("maxast");
    let core = start_core_in(&dir);
    restore_vector_wallet(core.core(), &dir).await;

    // One spendable RTM coin…
    let a1 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_funding(&a1, 100_000),
        10,
        Hash256::of(b"b10"),
    );
    // …and an asset-transfer coin beside it (RTM value of the output
    // irrelevant: the FLAG_ASSET row is not RTM spendable).
    let a2 = core.receive_address(None).await;
    feed_ledger(
        &dir,
        &synthetic_asset_funding(&a2, 60_000),
        11,
        Hash256::of(b"b11a"),
    );

    let to = Address::p2pkh(Hash160::of(&[0xCD_u8; 20]));
    let draft = core
        .draft_send(SendRequest {
            to,
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: None,
            future: None,
        })
        .await
        .unwrap_or_else(|e| panic!("draft_send Max: {e}"));
    assert_max_leaves_one_out(&draft, &a1, "asset");
    core.stop();
}

// ---------------------------------------------------------------------------
// P5-FX-019a — `current_receive_address` vs `new_receive_address` (the owner's
// D7): a plain read shows the lowest unused address and burns nothing; an
// explicit "New address" allocates, braked at 20 unused so the run stays
// inside the words-restore gap (50).

/// A persisted allocation counter for the default account's external chain
/// (`None` when unset — a fresh wallet before any allocation).
fn external_counter(data_dir: &Path) -> Option<u32> {
    wallet_setting(data_dir, "counter/0/external")
        .map(|s| s.parse::<u32>().expect("counter parses"))
}

/// Two `current_receive_address()` calls with no payment in between return
/// the SAME address and the persisted counter does not move (Fable 019: a
/// plain read must not burn an address).
#[tokio::test]
async fn current_receive_is_idempotent_until_paid() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("rx-cur").await;

    // First call on a fresh wallet: nothing allocated yet, so it allocates
    // the first external (the one time a read may allocate).
    let a0 = core.current_receive_address().await.expect("current #1");
    let c0 = external_counter(&dir);

    // Second call, no payment in between: the same address, counter still
    // where the first call left it.
    let a1 = core.current_receive_address().await.expect("current #2");
    assert_eq!(a0, a1, "a plain read must not hand out a fresh address");
    assert_eq!(
        external_counter(&dir),
        c0,
        "the counter must not advance on a read"
    );

    core.stop();
}

/// After a payment to the current address, the next `current_receive_address`
/// returns a DIFFERENT one: the paid address drops out of the "lowest unpaid"
/// read and the next external is allocated.
#[tokio::test]
async fn current_receive_advances_after_payment() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("rx-paid").await;

    let a0 = core.current_receive_address().await.expect("current #1");
    // Pay `a0` (a synthetic funding tx mined → a `utxos` row appears for it;
    // the address is known because the first call persisted it).
    feed_ledger(
        &dir,
        &synthetic_funding(&a0, 100_000),
        10,
        Hash256::of(b"block-10"),
    );

    let a1 = core.current_receive_address().await.expect("current #2");
    assert_ne!(a0, a1, "after a payment the lowest unpaid must move on");

    core.stop();
}

/// 20 `new_receive_address()` calls succeed (the cap allows exactly 20
/// unused); the 21st refuses with `CoreError::TooManyUnused { count: 20 }`.
#[tokio::test]
async fn new_receive_brakes_at_20_unused() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("rx-new").await;

    for i in 0..20u32 {
        let _ = core
            .new_receive_address()
            .await
            .unwrap_or_else(|e| panic!("new #{i} under the cap must succeed: {e}"));
    }
    // The 21st: 20 consecutive unused stand → the brake.
    match core.new_receive_address().await {
        Err(CoreError::TooManyUnused { count }) => {
            assert_eq!(count, 20, "the brake reports the unused run: {count}")
        }
        other => panic!("expected TooManyUnused {{ count: 20 }}, got {other:?}"),
    }

    core.stop();
}

/// With the 20 limit, the newest address handed out in-session (the 20th
/// unused, index 19) sits inside the startup watch window (gap 50): paying
/// it in-session is booked without a restart (no extra watch push needed).
#[tokio::test]
async fn twentieth_unused_paid_in_session_is_booked() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("rx-20paid").await;

    // Allocate the full 20-unused run (the cap allows exactly 20).
    let mut addrs = Vec::new();
    for _ in 0..20 {
        addrs.push(core.new_receive_address().await.expect("new under the cap"));
    }
    // The newest handed-out address: index 19 — inside the gap-50 startup
    // window (19 < 50), so no extra watch push is required.
    let newest = addrs.last().expect("20 addresses").clone();
    let counter = external_counter(&dir).expect("counter set after 20 allocations");
    let newest_index = counter - 1;
    assert_eq!(newest_index, 19, "20 allocations ⇒ newest index 19");
    assert!(
        newest_index < rl_wallet::keys::DEFAULT_GAP,
        "the newest in-session address must sit inside the restore gap window"
    );

    // Pay the 20th address in-session (a known address → a `utxos` row).
    let f = synthetic_funding(&newest, 100_000);
    feed_ledger(&dir, &f, 10, Hash256::of(b"block-10"));

    // It is booked without a restart: `history` carries the payment.
    let rows = core.history(HistoryQuery::default()).await;
    assert!(
        rows.iter().any(|r| r.txid == f.txid()),
        "a payment to the 20th unused address must be booked in-session: {rows:?}"
    );

    core.stop();
}
