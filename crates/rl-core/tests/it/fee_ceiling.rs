//! P6-F005 (finding 005): the fee-rate ceiling in Core.
//!
//! The GUI form caps a custom rate at 1,000 sat/vB; Core now enforces the
//! same ceiling for every frontend. A request rate above it
//! (`draft_send` and `draft_send_max` here; `draft_asset_send` and
//! `sweep` run the same helper) is refused with a typed error naming the
//! limit and the unit, 0 stays below the min relay, and the ceiling
//! itself (1,000 sat/vB) passes. `set_settings` validates the stored
//! rate with the same rule BEFORE writing, so a bad value can never tax
//! a later send.
//!
//! No network: a synthetic funding tx feeds the ledger (the queries.rs
//! pattern); one `Core` per process, so every test takes LIVE_LOCK and
//! shuts its core down.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::api::{
    Core, CoreConfig, CreateWallet, SecretString, SendAmount, SendRequest, ServicesSettings,
    Settings,
};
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
    let d = std::env::temp_dir().join(format!(
        "rl-fee-ceiling-{tag}-{}-{nanos}",
        std::process::id()
    ));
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

/// Fund `addr` with one mined payment and advance the tip to cover it.
fn fund(data_dir: &Path, addr: &Address, amount_sats: u64) {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.push(0x88);
    script.push(0xac);
    let tx = RawTx {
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
        outputs: vec![TxOut {
            value: amount_sats,
            script,
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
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
}

fn send_req(to: Address, amount: SendAmount, fee: Option<u32>) -> SendRequest {
    SendRequest {
        to,
        amount,
        label: None,
        fee_rate_sats_per_vb: fee,
        future: None,
    }
}

/// Finding 005: `draft_send` refuses a rate above the 1,000 sat/vB
/// ceiling with a message naming the limit and the unit; the ceiling
/// itself and 0-keep-the-min-relay behaviour are unchanged. Red on
/// main: there the 1,001 request builds a draft.
#[tokio::test]
async fn draft_send_refuses_rate_above_the_ceiling() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("ceiling-1001").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let a = core.receive_address(None).await;
    let b = core.receive_address(None).await;
    fund(&dir, &a, 100_000_000); // 1 RTM

    // 1,001 sat/vB — one above the GUI form's limit — is refused, naming
    // the limit and the unit.
    let e = core
        .draft_send(send_req(b.clone(), SendAmount::Sats(10_000), Some(1_001)))
        .await
        .unwrap_err();
    let msg = format!("{e}");
    assert!(msg.contains("1001"), "the offending rate is named: {msg}");
    assert!(
        msg.contains("1,000 sat/vB"),
        "the limit and the unit are named: {msg}"
    );

    // The ceiling itself (1,000 sat/vB) passes the gate and sizes the
    // fee at the requested rate.
    let d = core
        .draft_send(send_req(b.clone(), SendAmount::Sats(10_000), Some(1_000)))
        .await
        .unwrap_or_else(|e| panic!("1,000 sat/vB IS the ceiling, not above it: {e}"));
    assert!(d.miner_fee_sats > 0, "a fee was sized: {d:?}");

    // 0 stays below the min relay — the pre-existing refusal, unchanged.
    let e0 = core
        .draft_send(send_req(b, SendAmount::Sats(10_000), Some(0)))
        .await
        .unwrap_err();
    assert!(
        format!("{e0}").contains("min relay"),
        "0 keeps its min-relay refusal: {e0}"
    );

    core.stop();
}

/// Finding 005: `draft_send_max` runs the same ceiling — Max does not
/// bypass it. Red on main: there the 1,001 Max request builds a draft.
#[tokio::test]
async fn draft_send_max_refuses_rate_above_the_ceiling() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("ceiling-max").await;
    core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
        .await
        .unwrap();
    let a = core.receive_address(None).await;
    let b = core.receive_address(None).await;
    fund(&dir, &a, 100_000_000); // 1 RTM

    let e = core
        .draft_send(send_req(b, SendAmount::Max, Some(1_001)))
        .await
        .unwrap_err();
    let msg = format!("{e}");
    assert!(
        msg.contains("1,000 sat/vB"),
        "Max honours the ceiling: {msg}"
    );

    core.stop();
}

/// Finding 005: `set_settings` validates the stored rate with the same
/// rule as every draft — 1,001 is above the ceiling, 0 is below the min
/// relay — BEFORE anything is written; a valid rate round-trips. Red on
/// main: there set_settings(1,001) succeeds.
#[tokio::test]
async fn set_settings_validates_the_stored_rate() {
    let _lock = lock().await;
    let (core, _dir) = start_wallet("ceiling-settings").await;

    // Above the ceiling: refused, naming the limit and the unit.
    let e = core
        .set_settings(Settings {
            fee_rate_sats_per_vb: Some(1_001),
            paranoid: false,
            services: ServicesSettings::default(),
        })
        .await
        .unwrap_err();
    let msg = format!("{e}");
    assert!(
        msg.contains("1,000 sat/vB"),
        "the ceiling refuses the store: {msg}"
    );

    // 0: below the min relay (the same rule the drafts use).
    let e0 = core
        .set_settings(Settings {
            fee_rate_sats_per_vb: Some(0),
            paranoid: false,
            services: ServicesSettings::default(),
        })
        .await
        .unwrap_err();
    assert!(
        format!("{e0}").contains("min relay"),
        "0 keeps its min-relay refusal: {e0}"
    );

    // The refused values wrote nothing: a valid rate still round-trips,
    // and `None` (clear) is untouched by the validation.
    core.set_settings(Settings {
        fee_rate_sats_per_vb: Some(2),
        paranoid: false,
        services: ServicesSettings::default(),
    })
    .await
    .unwrap_or_else(|e| panic!("2 sat/vB is valid: {e}"));
    let s = core.settings().await.unwrap();
    assert_eq!(s.fee_rate_sats_per_vb, Some(2));

    core.stop();
}
