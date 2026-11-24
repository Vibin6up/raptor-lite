//! P5-FX-001 (Fable 001): `Core::wallet_status` — whether a wallet exists in
//! the data dir and whether the vault is unlocked, read from the runtime slot
//! with no disk or network I/O beyond what `Core::start` already did. The GUI
//! uses it to pick the first route: a wallet opens on the lock screen, a
//! fresh dir on onboarding.
//!
//! `Core` keeps one process-wide runtime slot, so the whole lifecycle (fresh
//! → create → lock → restart) runs in a single test.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::PathBuf;

use rl_core::Chain;
use rl_core::api::{Core, CoreConfig, CreateWallet, SecretString, WalletStatus};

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
        "rl-wallet-status-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn regtest_cfg(data_dir: PathBuf) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

#[tokio::test]
async fn wallet_status_lifecycle() {
    let _g = lock().await;
    let dir = fresh_dir("lifecycle");
    let cfg = regtest_cfg(dir.clone());

    // 1. A fresh dir: no wallet — neither flag set.
    let core = CoreOnly::new(
        Core::start(cfg.clone()).unwrap_or_else(|e| panic!("Core::start on a fresh dir: {e}")),
    );
    assert_eq!(
        core.wallet_status(),
        WalletStatus {
            exists: false,
            unlocked: false
        },
        "a fresh dir has no wallet"
    );

    // 2. After a create: the wallet exists and the create flow leaves it
    //    unlocked (the key material is held in memory).
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Ws4!pQ9#zLx7".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    assert_eq!(
        core.wallet_status(),
        WalletStatus {
            exists: true,
            unlocked: true
        },
        "after a create the wallet exists and is unlocked"
    );

    // 3. After a lock: it still exists, but the vault is locked.
    core.lock().await;
    assert_eq!(
        core.wallet_status(),
        WalletStatus {
            exists: true,
            unlocked: false
        },
        "a lock keeps the wallet, drops the unlock"
    );

    // 4. A new `Core::start` on the same dir: the wallet is reopened (exists)
    //    but starts locked — exactly the launch the GUI must open on the lock
    //    screen for.
    core.stop();
    let core = CoreOnly::new(
        Core::start(cfg.clone())
            .unwrap_or_else(|e| panic!("Core::start on the same dir again: {e}")),
    );
    assert_eq!(
        core.wallet_status(),
        WalletStatus {
            exists: true,
            unlocked: false
        },
        "a restart on the same dir: exists true, unlocked false"
    );

    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
