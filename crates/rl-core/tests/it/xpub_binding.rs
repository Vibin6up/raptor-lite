//! P6-V16c (finding 047): the plain account-xpub row is a convenience copy.
//! It lets the wallet show balances and derive addresses while locked, but
//! it sits outside the encrypted vault, so anyone who can write the wallet
//! file could swap it for their own account key and collect every new
//! receive address. These tests pin the fix:
//!
//! - at unlock the row is checked against the vault (the keychain's own
//!   account key, or the copy bound into a watch-only vault); a mismatch is
//!   `WalletFileChanged`, the wallet stays locked and nothing is repaired;
//! - while unlocked, receive addresses come from the keychain, never from
//!   the row;
//! - after a refused unlock no receive call hands out an address in this
//!   run (so no address from a foreign key is ever returned);
//! - vaults written before the binding existed keep unlocking: an HD vault
//!   is checked against its own keychain, and a watch-only vault binds its
//!   row at its first unlock.
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the live
//! lock and starts its own core.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};

use rl_core::api::{
    Core, CoreConfig, CoreError, CreateWallet, RestoreSource, RestoreWallet, SecretString,
};
use rl_core::{Chain, Params};
use rl_primitives::address::wif_encode;
use rl_store::WalletDb;
use rl_wallet::keys::{Keychain, Mnemonic};

/// The canonical BIP39 test vector (all-zero entropy). Test data: it stands
/// in for "someone else's wallet" whose account key gets planted.
const FOREIGN_WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// A second published BIP39 vector (test data), for wallets restored here.
const OWN_WORDS: &str =
    "legal winner thank year wave sausage worth useful legal winner thank yellow";
const NAME: &str = "bindtest";
const PASSWORD: &str = "Zx9!kQ2#mVp7$";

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
    let d = std::env::temp_dir().join(format!("rl-xpub-bind-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cfg(data_dir: &Path) -> CoreConfig {
    CoreConfig {
        data_dir: data_dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

fn pw() -> SecretString {
    SecretString::new(PASSWORD.to_string())
}

fn start(dir: &Path) -> Core {
    Core::start(cfg(dir)).unwrap_or_else(|e| panic!("Core::start: {e}"))
}

fn wallet_path(dir: &Path) -> PathBuf {
    dir.join("regtest")
        .join("wallets")
        .join(format!("{NAME}.sqlite"))
}

fn params() -> Params {
    Params::for_chain(Chain::Regtest)
}

/// The account-0 xpub of `words` on regtest.
fn account_xpub(words: &str) -> String {
    let m = Mnemonic::from_words(words).unwrap();
    Keychain::from_mnemonic(&m, "", &params())
        .unwrap()
        .xpub_for_account(0)
        .unwrap()
        .to_string()
}

/// The first `n` external addresses of `words`' account 0 on regtest.
fn external_addresses(words: &str, n: u32) -> Vec<String> {
    let m = Mnemonic::from_words(words).unwrap();
    let kc = Keychain::from_mnemonic(&m, "", &params()).unwrap();
    (0..n)
        .map(|i| kc.address(0, false, i, &params()).unwrap())
        .collect()
}

/// Swap the plain xpub rows for `xpub`, the way someone with write access
/// to the wallet file (and no password) would.
fn plant_xpub_row(dir: &Path, xpub: &str) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    let n = db
        .conn()
        .execute("UPDATE keys SET xpub = ?1", rusqlite::params![xpub])
        .unwrap();
    assert!(n > 0, "the wallet has xpub rows to swap");
}

/// Take the vault back to what a wallet written before this card holds: no
/// xpub copy inside it. (The payload bytes differ from a true version 1
/// payload only by the empty extension list; rl-store's own tests cover the
/// byte level.)
fn strip_binding(dir: &Path) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    let out: Result<(), ()> = db
        .update_vault(PASSWORD.as_bytes(), |s| {
            s.set_account_xpub(None);
            Ok(())
        })
        .unwrap();
    assert_eq!(out, Ok(()));
    drop(db);
    assert_eq!(bound_xpub(dir), None);
}

/// The xpub copy bound inside the vault.
fn bound_xpub(dir: &Path) -> Option<String> {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    db.load_vault(PASSWORD.as_bytes())
        .unwrap()
        .account_xpub()
        .map(str::to_owned)
}

/// The vault row's nonce (it changes on every vault write).
fn vault_nonce(dir: &Path) -> Vec<u8> {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    db.conn()
        .query_row("SELECT nonce FROM vault WHERE id = 1", [], |r| r.get(0))
        .unwrap()
}

async fn create(core: &Core) -> String {
    let info = core
        .create_wallet(CreateWallet {
            name: NAME.into(),
            password: pw(),
            passphrase: None,
        })
        .await
        .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    info.xpub.expect("a created wallet has an account xpub")
}

async fn restore(core: &Core, source: RestoreSource) {
    core.restore_wallet(RestoreWallet {
        name: NAME.into(),
        password: pw(),
        source,
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
}

fn own_words() -> RestoreSource {
    RestoreSource::Mnemonic {
        words: OWN_WORDS.into(),
        passphrase: None,
    }
}

/// Every receive call must refuse with `WalletFileChanged`.
async fn assert_no_receive(core: &Core, why: &str) {
    for (name, res) in [
        ("current", core.current_receive_address().await),
        ("new", core.new_receive_address().await),
    ] {
        match res {
            Err(CoreError::WalletFileChanged) => {}
            other => panic!("{why}: {name}_receive_address gave {other:?}"),
        }
    }
}

/// Create and restore bind the account xpub into the vault, equal to the
/// plain row.
#[tokio::test]
async fn create_and_restore_bind_the_xpub_into_the_vault() {
    let _g = lock().await;

    let dir = fresh_dir("bind-create");
    let core = start(&dir);
    let xpub = create(&core).await;
    core.shutdown().await;
    assert_eq!(bound_xpub(&dir).as_deref(), Some(xpub.as_str()));
    let _ = std::fs::remove_dir_all(&dir);

    let dir = fresh_dir("bind-words");
    let core = start(&dir);
    restore(&core, own_words()).await;
    core.shutdown().await;
    assert_eq!(bound_xpub(&dir), Some(account_xpub(OWN_WORDS)));
    let _ = std::fs::remove_dir_all(&dir);

    let dir = fresh_dir("bind-xpub");
    let core = start(&dir);
    restore(&core, RestoreSource::Xpub(account_xpub(OWN_WORDS))).await;
    core.shutdown().await;
    assert_eq!(bound_xpub(&dir), Some(account_xpub(OWN_WORDS)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 047's main case: the row is swapped for another valid account xpub. The
/// next unlock refuses with the typed error, the wallet stays locked, the
/// row is not repaired, and no receive call returns an address.
#[tokio::test]
async fn a_swapped_xpub_row_refuses_the_unlock() {
    let _g = lock().await;
    let dir = fresh_dir("swap");
    let core = start(&dir);
    let own_xpub = create(&core).await;
    core.lock().await;

    let foreign = account_xpub(FOREIGN_WORDS);
    assert_ne!(own_xpub, foreign);
    plant_xpub_row(&dir, &foreign);

    let err = core.unlock(pw()).await.unwrap_err();
    assert_eq!(err, CoreError::WalletFileChanged);
    assert!(!core.wallet_status().unlocked, "the wallet stays locked");
    assert_no_receive(&core, "after the refused unlock").await;

    // Never repaired: the planted row is still there, and a second unlock
    // refuses again.
    let db = WalletDb::open(wallet_path(&dir)).unwrap();
    let row: String = db
        .conn()
        .query_row("SELECT xpub FROM keys LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(row, foreign, "the row must not be silently repaired");
    drop(db);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );

    // A wrong password still says so first (it never reaches the check).
    assert_eq!(
        core.unlock(SecretString::new("not-the-password".into()))
            .await
            .unwrap_err(),
        CoreError::WrongPassword
    );
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same after a restart: the cache is built from the swapped row at
/// start, the unlock refuses, and from then on no receive call returns one
/// of the foreign key's addresses.
#[tokio::test]
async fn a_swapped_row_is_caught_after_a_restart() {
    let _g = lock().await;
    let dir = fresh_dir("swap-restart");
    let core = start(&dir);
    create(&core).await;
    core.shutdown().await;

    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let foreign_addrs = external_addresses(FOREIGN_WORDS, 25);

    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    assert!(!core.wallet_status().unlocked);
    // Whatever the receive calls answer, it is the typed refusal and never
    // one of the foreign key's addresses.
    for res in [
        core.current_receive_address().await,
        core.new_receive_address().await,
    ] {
        match res {
            Err(CoreError::WalletFileChanged) => {}
            Ok(addr) => {
                let shown = addr.display(&params());
                assert!(
                    !foreign_addrs.contains(&shown),
                    "a foreign address was returned: {shown}"
                );
                panic!("a receive call answered after a refused unlock: {shown}");
            }
            Err(other) => panic!("expected WalletFileChanged, got {other:?}"),
        }
    }
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// While unlocked, receive addresses come from the keychain: a row swapped
/// under a running, unlocked wallet changes nothing, and after a restart
/// the unlock is refused (the file was changed), never served.
#[tokio::test]
async fn unlocked_receive_addresses_come_from_the_keychain() {
    let _g = lock().await;
    let dir = fresh_dir("keychain-receive");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 25);
    let foreign = external_addresses(FOREIGN_WORDS, 25);

    let first = core.current_receive_address().await.unwrap();
    assert_eq!(first.display(&params()), own[0]);

    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    for want in own.iter().take(4).skip(1) {
        let next = core.new_receive_address().await.unwrap();
        let shown = next.display(&params());
        assert_eq!(&shown, want, "it comes from the wallet's own keys");
        assert!(!foreign.contains(&shown));
    }
    core.shutdown().await;

    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deleted row is a changed file too (an HD wallet always has one).
#[tokio::test]
async fn a_deleted_xpub_row_refuses_the_unlock() {
    let _g = lock().await;
    let dir = fresh_dir("deleted-row");
    let core = start(&dir);
    create(&core).await;
    core.shutdown().await;

    let db = WalletDb::open(wallet_path(&dir)).unwrap();
    db.conn().execute("DELETE FROM keys", []).unwrap();
    drop(db);

    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    assert!(!core.wallet_status().unlocked);
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A watch-only wallet has no keychain to derive from; its vault carries
/// the xpub copy. A changed row is detected at the next password use.
#[tokio::test]
async fn a_watch_only_wallet_detects_a_changed_row_at_the_next_unlock() {
    let _g = lock().await;
    let dir = fresh_dir("watch-only");
    let core = start(&dir);
    restore(&core, RestoreSource::Xpub(account_xpub(OWN_WORDS))).await;
    core.lock().await;
    // Untouched: it unlocks and hands out its own addresses.
    core.unlock(pw()).await.unwrap();
    let addr = core.current_receive_address().await.unwrap();
    assert_eq!(addr.display(&params()), external_addresses(OWN_WORDS, 1)[0]);
    core.shutdown().await;

    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    assert_no_receive(&core, "watch-only, after the refused unlock").await;
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wallet made only from an imported key has no xpub row. One that
/// appears is a planted key: refused, not adopted.
#[tokio::test]
async fn a_planted_row_on_an_imported_key_wallet_is_refused() {
    let _g = lock().await;
    let dir = fresh_dir("wif-planted");
    let core = start(&dir);
    // The all-ones private key as a regtest WIF, built here (test data,
    // never funded).
    let wif = wif_encode(&[1u8; 32], true, &params());
    restore(&core, RestoreSource::Wif(wif)).await;
    core.lock().await;
    core.unlock(pw()).await.unwrap();
    core.current_receive_address().await.unwrap();
    core.shutdown().await;

    let db = WalletDb::open(wallet_path(&dir)).unwrap();
    for chain in [0, 1] {
        db.conn()
            .execute(
                "INSERT INTO keys (account, chain, xpub) VALUES (0, ?1, ?2)",
                rusqlite::params![chain, account_xpub(FOREIGN_WORDS)],
            )
            .unwrap();
    }
    drop(db);

    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    assert_no_receive(&core, "imported-key wallet with a planted row").await;
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Backward compatibility, HD: a vault without the xpub copy (every wallet
/// written before this card) unlocks as before. Its keychain is the
/// authority, so a swapped row is still caught. No vault write happens.
#[tokio::test]
async fn an_older_hd_vault_unlocks_unchanged_and_is_still_checked() {
    let _g = lock().await;
    let dir = fresh_dir("legacy-hd");
    let core = start(&dir);
    restore(&core, own_words()).await;
    core.shutdown().await;
    strip_binding(&dir);
    let nonce = vault_nonce(&dir);

    let core = start(&dir);
    core.unlock(pw()).await.unwrap();
    assert!(core.wallet_status().unlocked);
    let addr = core.current_receive_address().await.unwrap();
    assert_eq!(addr.display(&params()), external_addresses(OWN_WORDS, 1)[0]);
    core.shutdown().await;
    assert_eq!(vault_nonce(&dir), nonce, "an HD unlock writes nothing");

    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Backward compatibility, watch-only: a vault without the xpub copy binds
/// its row at the first unlock (once), and from then on a changed row is
/// refused.
#[tokio::test]
async fn an_older_watch_only_vault_binds_once_at_its_first_unlock() {
    let _g = lock().await;
    let dir = fresh_dir("legacy-watch");
    let core = start(&dir);
    let xpub = account_xpub(OWN_WORDS);
    restore(&core, RestoreSource::Xpub(xpub.clone())).await;
    core.shutdown().await;
    strip_binding(&dir);

    // First unlock: it works and binds the row into the vault.
    let core = start(&dir);
    core.unlock(pw()).await.unwrap();
    assert!(core.wallet_status().unlocked);
    core.shutdown().await;
    assert_eq!(bound_xpub(&dir).as_deref(), Some(xpub.as_str()));
    let nonce = vault_nonce(&dir);

    // Later unlocks: nothing more to write.
    let core = start(&dir);
    core.unlock(pw()).await.unwrap();
    core.lock().await;
    core.unlock(pw()).await.unwrap();
    core.shutdown().await;
    assert_eq!(vault_nonce(&dir), nonce, "bound once, not on every unlock");

    // Now a changed row is refused.
    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    core.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
