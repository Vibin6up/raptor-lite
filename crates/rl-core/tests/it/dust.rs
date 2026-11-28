//! P6-X81 (dust): the Dust list through the Core API — incoming dust is
//! booked frozen and listed, Unfreeze takes it off the list, and Sweep
//! alone moves ONE coin by itself through the normal send review (the
//! returned `Draft` shows the fee; a coin the fee eats refuses with the
//! typed shortfall). No network: a synthetic funding tx feeds the ledger
//! (the fee_ceiling pattern); one `Core` per process, so every test takes
//! LIVE_LOCK and drops its Core before the next starts.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::api::{Core, CoreConfig, CreateWallet, SecretString};
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut};
use rl_wallet::ledger::{Ledger, LedgerEvent};

use crate::core_guard::CoreOnly;

/// Serializes every test here: one `Core` runtime per process.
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
    let d = std::env::temp_dir().join(format!("rl-dust-{tag}-{}-{nanos}", std::process::id()));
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
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    (CoreOnly::new(core), dir)
}

/// One synthetic payment to `addr` (a raw P2PKH script for the address).
fn pay(tx: &mut RawTx, addr: &Address, amount_sats: u64) -> OutPoint {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.push(0x88);
    script.push(0xac);
    let vout = tx.outputs.len() as u32;
    tx.outputs.push(TxOut {
        value: amount_sats,
        script,
    });
    OutPoint {
        txid: tx.txid(),
        vout,
    }
}

fn base_tx(tag: u32) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![],
        // Unique per tx: identical payloads to the same address would
        // otherwise hash equal and collide in the ledger.
        nlocktime: tag,
        extra_payload: vec![],
    }
}

/// Mine one payment (height 5, tip 5 — confirmed) and return its outpoint.
fn fund_mined(data_dir: &Path, addr: &Address, amount_sats: u64, tag: u32) -> OutPoint {
    let mut tx = base_tx(tag);
    let op = pay(&mut tx, addr, amount_sats);
    let path = data_dir.join("regtest").join("wallets").join("w.sqlite");
    let mut ledger = Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    ledger
        .apply(&LedgerEvent::Mined {
            tx,
            height: 5,
            block_hash: Hash256::of(b"block-5"),
        })
        .unwrap_or_else(|e| panic!("apply Mined: {e}"));
    ledger
        .apply(&LedgerEvent::Tip {
            height: 5,
            pow_verified_through: 5,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
    op
}

/// Relay one UNCONFIRMED payment (seen by one peer) and return its outpoint.
fn fund_unconfirmed(data_dir: &Path, addr: &Address, amount_sats: u64, tag: u32) -> OutPoint {
    let mut tx = base_tx(tag);
    let op = pay(&mut tx, addr, amount_sats);
    let path = data_dir.join("regtest").join("wallets").join("w.sqlite");
    let mut ledger = Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    ledger
        .apply(&LedgerEvent::SeenUnconfirmed { tx, peers: 1 })
        .unwrap_or_else(|e| panic!("apply SeenUnconfirmed: {e}"));
    op
}

#[tokio::test]
async fn incoming_dust_is_listed_and_unfreeze_works() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("dustlist").await;
    let addr = core.receive_address(None).await;

    let dust_op = fund_mined(&dir, &addr, 100, 1); // below the uneconomic limit
    fund_mined(&dir, &addr, 5_000, 2); // a real coin: never dust

    let dust = core
        .list_dust()
        .await
        .unwrap_or_else(|e| panic!("list_dust: {e}"));
    assert_eq!(dust.len(), 1, "exactly the dust coin is listed: {dust:?}");
    let d = &dust[0];
    assert_eq!(d.txid, dust_op.txid);
    assert_eq!(d.vout, dust_op.vout);
    assert_eq!(d.amount_sat, 100);
    assert!(!d.address.is_empty());

    // Unfreeze: it leaves the list and becomes selectable again.
    core.unfreeze_coin(d.txid, d.vout)
        .await
        .unwrap_or_else(|e| panic!("unfreeze_coin: {e}"));
    assert!(
        core.list_dust().await.unwrap().is_empty(),
        "unfrozen: the list is empty"
    );
    let path = dir.join("regtest").join("wallets").join("w.sqlite");
    let ledger = Ledger::open_read_only(&path, Params::REGTEST).unwrap();
    let selectable = ledger.selectable_utxos().unwrap();
    assert!(
        selectable
            .iter()
            .any(|v| v.txid == d.txid && v.vout == d.vout),
        "the unfrozen coin is selectable again"
    );

    // Unknown outpoint: a typed refusal, not a panic.
    let bad = Hash256::of(b"no such coin");
    let err = core.unfreeze_coin(bad, 0).await.unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("unknown coin"),
        "typed refusal for an unknown coin: {err}"
    );
    drop(ledger);
}

#[tokio::test]
async fn sweep_alone_moves_one_coin_through_the_review() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("sweep").await;
    let addr = core.receive_address(None).await;

    let op = fund_mined(&dir, &addr, 1_000, 10);
    let draft = core
        .sweep_dust(op.txid, op.vout, false)
        .await
        .unwrap_or_else(|e| panic!("sweep_dust: {e}"));

    // One coin by itself: exactly this input, one output, the fee shown.
    assert_eq!(draft.inputs.len(), 1, "the sweep takes exactly one coin");
    let input = &draft.inputs[0];
    assert_eq!(
        input.address,
        Some(addr.clone()),
        "the swept coin's address"
    );
    assert_eq!(input.value_sats, Some(1_000), "the swept coin's value");
    assert!(input.is_ours);
    assert_eq!(draft.outputs.len(), 1);
    assert!(draft.miner_fee_sats > 0, "the review shows the fee");
    assert!(
        draft.miner_fee_sats + draft.outputs[0].value_sats.unwrap_or(0) == 1_000,
        "fee + output = the coin's value (no change)"
    );
    assert!(
        !draft.warnings.is_empty(),
        "the sweep says what it does: {:?}",
        draft.warnings
    );

    // A coin the fee eats (the true dust case) refuses with the typed
    // shortfall: the review showing the fee, before anything is stored.
    let dust_op = fund_mined(&dir, &addr, 100, 11);
    let err = core
        .sweep_dust(dust_op.txid, dust_op.vout, true)
        .await
        .unwrap_err();
    assert!(
        matches!(err, rl_core::api::CoreError::InsufficientFunds { .. }),
        "a 100 sat coin cannot pay its own fee: {err}"
    );

    // An unconfirmed coin is not swept: it might never confirm.
    let pend_op = fund_unconfirmed(&dir, &addr, 1_000, 12);
    let err = core
        .sweep_dust(pend_op.txid, pend_op.vout, false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not confirmed yet"),
        "an unconfirmed coin is refused: {err}"
    );

    // An unknown outpoint is a typed refusal.
    let bad = Hash256::of(b"no such coin");
    let err = core.sweep_dust(bad, 0, false).await.unwrap_err();
    assert!(
        err.to_string().contains("Unknown coin"),
        "typed refusal for an unknown coin: {err}"
    );
}
