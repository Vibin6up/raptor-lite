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

use crate::core_guard::CoreOnly;
use rl_wallet::keys::{Keychain, MAX_DERIVATION_INDEX, Mnemonic};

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

fn start(dir: &Path) -> CoreOnly {
    CoreOnly::new(Core::start(cfg(dir)).unwrap_or_else(|e| panic!("Core::start: {e}")))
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

async fn create(core: &CoreOnly) -> String {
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

async fn restore(core: &CoreOnly, source: RestoreSource) {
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
async fn assert_no_receive(core: &CoreOnly, why: &str) {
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
    core.stop();
    assert_eq!(bound_xpub(&dir).as_deref(), Some(xpub.as_str()));
    let _ = std::fs::remove_dir_all(&dir);

    let dir = fresh_dir("bind-words");
    let core = start(&dir);
    restore(&core, own_words()).await;
    core.stop();
    assert_eq!(bound_xpub(&dir), Some(account_xpub(OWN_WORDS)));
    let _ = std::fs::remove_dir_all(&dir);

    let dir = fresh_dir("bind-xpub");
    let core = start(&dir);
    restore(&core, RestoreSource::Xpub(account_xpub(OWN_WORDS))).await;
    core.stop();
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
    core.stop();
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
    core.stop();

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
    core.stop();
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
    core.stop();

    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deleted row is a changed file too (an HD wallet always has one).
#[tokio::test]
async fn a_deleted_xpub_row_refuses_the_unlock() {
    let _g = lock().await;
    let dir = fresh_dir("deleted-row");
    let core = start(&dir);
    create(&core).await;
    core.stop();

    let db = WalletDb::open(wallet_path(&dir)).unwrap();
    db.conn().execute("DELETE FROM keys", []).unwrap();
    drop(db);

    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    assert!(!core.wallet_status().unlocked);
    core.stop();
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
    core.stop();

    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    assert_no_receive(&core, "watch-only, after the refused unlock").await;
    core.stop();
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
    core.stop();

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
    core.stop();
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
    core.stop();
    strip_binding(&dir);
    let nonce = vault_nonce(&dir);

    let core = start(&dir);
    core.unlock(pw()).await.unwrap();
    assert!(core.wallet_status().unlocked);
    let addr = core.current_receive_address().await.unwrap();
    assert_eq!(addr.display(&params()), external_addresses(OWN_WORDS, 1)[0]);
    core.stop();
    assert_eq!(vault_nonce(&dir), nonce, "an HD unlock writes nothing");

    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    core.stop();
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
    core.stop();
    strip_binding(&dir);

    // First unlock: it works and binds the row into the vault.
    let core = start(&dir);
    core.unlock(pw()).await.unwrap();
    assert!(core.wallet_status().unlocked);
    core.stop();
    assert_eq!(bound_xpub(&dir).as_deref(), Some(xpub.as_str()));
    let nonce = vault_nonce(&dir);

    // Later unlocks: nothing more to write.
    let core = start(&dir);
    core.unlock(pw()).await.unwrap();
    core.lock().await;
    core.unlock(pw()).await.unwrap();
    core.stop();
    assert_eq!(vault_nonce(&dir), nonce, "bound once, not on every unlock");

    // Now a changed row is refused.
    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    assert_eq!(
        core.unlock(pw()).await.unwrap_err(),
        CoreError::WalletFileChanged
    );
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------
// P6-X05 (closing-review finding 120): the Receive screen's address list
// (`Core::receive_addresses`) is checked against the keys too.

/// Swap one stored address text in the plain `addresses` table, the way
/// someone with write access to the wallet file (and no password) would.
fn swap_address_text(dir: &Path, from: &str, to: &str) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    let n = db
        .conn()
        .execute(
            "UPDATE addresses SET address = ?1 WHERE address = ?2",
            rusqlite::params![to, from],
        )
        .unwrap();
    assert_eq!(n, 1, "one address row to swap");
}

/// Change the stored index of one address row.
fn set_address_index(dir: &Path, address: &str, index: i64) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    let n = db
        .conn()
        .execute(
            "UPDATE addresses SET derivation_index = ?1 WHERE address = ?2",
            rusqlite::params![index, address],
        )
        .unwrap();
    assert_eq!(n, 1, "one address row to change");
}

/// The list must refuse with `WalletFileChanged`; whatever it answers, it
/// never shows one of `foreign`.
async fn assert_list_refused(core: &CoreOnly, foreign: &[String], why: &str) {
    match core.receive_addresses(0, 100).await {
        Err(CoreError::WalletFileChanged) => {}
        Ok(rows) => {
            let shown: Vec<String> = rows.iter().map(|r| r.address.display(&params())).collect();
            let bad: Vec<&String> = shown.iter().filter(|s| foreign.contains(s)).collect();
            panic!(
                "{why}: the list answered ({} rows, foreign shown: {bad:?})",
                shown.len()
            );
        }
        Err(other) => panic!("{why}: expected WalletFileChanged, got {other:?}"),
    }
}

/// Allocate the first three external addresses and return the list's text.
async fn allocate_three(core: &CoreOnly) -> Vec<String> {
    core.current_receive_address().await.unwrap();
    core.new_receive_address().await.unwrap();
    core.new_receive_address().await.unwrap();
    core.receive_addresses(0, 100)
        .await
        .unwrap_or_else(|e| panic!("receive_addresses: {e}"))
        .iter()
        .map(|r| r.address.display(&params()))
        .collect()
}

/// A swapped address text in the plain table never reaches the list: not
/// while unlocked (checked against the keychain), not while locked, and not
/// after a restart (checked against the account key).
#[tokio::test]
async fn the_address_list_refuses_a_swapped_address_text() {
    let _g = lock().await;
    let dir = fresh_dir("list-swap");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    let foreign = external_addresses(FOREIGN_WORDS, 3);
    // Untouched: the list is the wallet's own addresses, newest first.
    let listed = allocate_three(&core).await;
    assert_eq!(listed, vec![own[2].clone(), own[1].clone(), own[0].clone()]);

    swap_address_text(&dir, &own[1], &foreign[1]);
    assert_list_refused(&core, &foreign, "unlocked").await;
    core.lock().await;
    assert_list_refused(&core, &foreign, "locked").await;
    core.stop();

    let core = start(&dir);
    assert_list_refused(&core, &foreign, "after a restart, locked").await;
    core.unlock(pw()).await.unwrap();
    assert_list_refused(&core, &foreign, "after a restart, unlocked").await;
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A row whose index cannot be a derivation index is a changed file. It is
/// never read as address 0.
#[tokio::test]
async fn the_address_list_refuses_a_bad_index() {
    let _g = lock().await;
    let dir = fresh_dir("list-index");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    allocate_three(&core).await;

    // Address 0's own text under an index that does not fit: reading the
    // index as 0 would make this row pass. P6-X17: 2^31 fits a u32 but is
    // no normal child number, so it is not a real index either (unlocked it
    // was an `Other` error before).
    for bad in [-1_i64, i64::from(u32::MAX) + 1, 1_i64 << 31] {
        set_address_index(&dir, &own[0], bad);
        assert_list_refused(&core, &[], "a bad index").await;
    }
    // Locked too (the address cache): refused at once, with nothing derived
    // up to that index first.
    core.lock().await;
    assert_list_refused(&core, &[], "a bad index, locked").await;
    core.unlock(pw()).await.unwrap();
    // An in-range index that is not the address's own is refused as well.
    set_address_index(&dir, &own[0], 7);
    assert_list_refused(&core, &[], "a wrong index").await;
    // Put back, the list works again: nothing was latched or repaired.
    set_address_index(&dir, &own[0], 0);
    let rows = core.receive_addresses(0, 100).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].index, 0);
    assert_eq!(rows[2].address.display(&params()), own[0]);
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X24 (delta a2F3 / a2G F4): a stored address text that does not parse
/// as one of this network's addresses (junk, or another network's address)
/// is a changed file too: `WalletFileChanged` from the list and from the
/// current address, unlocked and locked, never the generic error the GUI
/// shows as a passing "Failed to load your addresses". Put back, both work
/// again. Red before: `Other("…")` from both calls.
#[tokio::test]
async fn a_stored_address_that_does_not_parse_is_a_changed_file() {
    let _g = lock().await;
    let dir = fresh_dir("list-junk");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    allocate_three(&core).await;
    let mainnet = Params::for_chain(Chain::Mainnet);
    let m = Mnemonic::from_words(OWN_WORDS).unwrap();
    let other_net = Keychain::from_mnemonic(&m, "", &mainnet)
        .unwrap()
        .address(0, false, 0, &mainnet)
        .unwrap();
    // Address 0 is the lowest unpaid one: the current address reads it.
    for junk in ["x", other_net.as_str()] {
        swap_address_text(&dir, &own[0], junk);
        for locked in [false, true] {
            let what = format!("{junk:?}, locked {locked}");
            assert_list_refused(&core, &[], &what).await;
            assert_eq!(
                core.current_receive_address().await.unwrap_err(),
                CoreError::WalletFileChanged,
                "current address, {what}"
            );
            if locked {
                core.unlock(pw()).await.unwrap();
            } else {
                core.lock().await;
            }
        }
        swap_address_text(&dir, junk, &own[0]);
        assert_eq!(core.receive_addresses(0, 100).await.unwrap().len(), 3);
        assert_eq!(
            core.current_receive_address()
                .await
                .unwrap()
                .display(&params()),
            own[0]
        );
    }
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X17 round 2: the wallet's own external address at any index (the
/// keychain's private path: one derivation, however far the index).
fn external_address_at(words: &str, index: u32) -> String {
    let m = Mnemonic::from_words(words).unwrap();
    let kc = Keychain::from_mnemonic(&m, "", &params()).unwrap();
    kc.address(0, false, index, &params()).unwrap()
}

/// Remove one address row.
fn delete_address_row(dir: &Path, address: &str) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    let n = db
        .conn()
        .execute(
            "DELETE FROM addresses WHERE address = ?1",
            rusqlite::params![address],
        )
        .unwrap();
    assert_eq!(n, 1, "one address row to delete");
}

/// Far indexes a planted row may carry below the derivation cap: a mid
/// value and the last index under the cap (P6-X62; before the cap these
/// were 5,000,000 and 2^31 - 1, which are now past it).
const FAR: [u32; 2] = [500_000, MAX_DERIVATION_INDEX - 1];

/// P6-X62: indexes past the derivation cap a planted row or counter may
/// carry: the cap itself, a mid value and the last normal child number.
const PAST_CAP: [u32; 3] = [MAX_DERIVATION_INDEX, 5_000_000, (1 << 31) - 1];

/// The bound one locked check must meet in a debug build. Before P6-X17
/// round 2 a locked check derived (and kept) every address below the row's
/// index first: minutes at 5,000,000, hours and out of memory at 2^31 - 1.
fn assert_quick(started: std::time::Instant, what: &str) {
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_secs(2),
        "{what}: took {took:?} (bound: 2 s)"
    );
}

/// P6-X17 round 2 (the locked-path hang from P6-X05): while locked, a row
/// planted at a far normal index is checked with one derivation from the
/// account key, never by growing the address cache up to it. The answer is
/// as before: the wrong text at that index is a changed file, and the
/// index's own text is listed. Red before: the first call never came back.
#[tokio::test]
async fn a_locked_list_checks_a_far_index_at_once() {
    let _g = lock().await;
    let dir = fresh_dir("list-far");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    allocate_three(&core).await;
    core.lock().await;
    for far in FAR {
        // Address 2's text under the far index: not that index's address.
        set_address_index(&dir, &own[2], i64::from(far));
        let what = format!("index {far}, wrong text");
        let t = std::time::Instant::now();
        assert_list_refused(&core, &[], &what).await;
        assert_quick(t, &what);
        // The far index's own address: listed, newest first.
        let theirs = external_address_at(OWN_WORDS, far);
        swap_address_text(&dir, &own[2], &theirs);
        let t = std::time::Instant::now();
        let rows = core.receive_addresses(0, 100).await.unwrap();
        assert_quick(t, &format!("index {far}, its own text"));
        let shown: Vec<(u32, String)> = rows
            .iter()
            .map(|r| (r.index, r.address.display(&params())))
            .collect();
        assert_eq!(
            shown,
            vec![
                (far, theirs.clone()),
                (1, own[1].clone()),
                (0, own[0].clone())
            ]
        );
        // Put back for the next round.
        swap_address_text(&dir, &theirs, &own[2]);
        set_address_index(&dir, &own[2], 2);
    }
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X17 round 2: the Receive screen's current address (the lowest unpaid
/// row) is checked the same way while locked. "New address" after a row at
/// the last index under the derivation cap fails at once (P6-X62: the next
/// index is past the cap; before, the last normal child number) and stores
/// nothing, instead of deriving every address up to it.
#[tokio::test]
async fn a_locked_current_address_checks_a_far_index_at_once() {
    let _g = lock().await;
    let dir = fresh_dir("current-far");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    allocate_three(&core).await;
    core.lock().await;
    // Only address 2's row is left, so it is the lowest unpaid one.
    delete_address_row(&dir, &own[0]);
    delete_address_row(&dir, &own[1]);
    for far in FAR {
        set_address_index(&dir, &own[2], i64::from(far));
        let what = format!("index {far}, wrong text");
        let t = std::time::Instant::now();
        assert_eq!(
            core.current_receive_address().await.unwrap_err(),
            CoreError::WalletFileChanged,
            "{what}"
        );
        assert_quick(t, &what);
        let theirs = external_address_at(OWN_WORDS, far);
        swap_address_text(&dir, &own[2], &theirs);
        let t = std::time::Instant::now();
        let got = core.current_receive_address().await.unwrap();
        assert_quick(t, &format!("index {far}, its own text"));
        assert_eq!(got.display(&params()), theirs);
        if far == FAR[1] {
            let t = std::time::Instant::now();
            assert_eq!(
                core.new_receive_address().await.unwrap_err(),
                CoreError::WalletFileChanged,
                "no index past the cap"
            );
            assert_quick(t, "a new address after the last index");
            assert_eq!(
                core.receive_addresses(0, 100).await.unwrap().len(),
                1,
                "nothing stored"
            );
        }
        swap_address_text(&dir, &theirs, &own[2]);
        set_address_index(&dir, &own[2], 2);
    }
    // 2^31 fits a u32 but is no normal child number: a changed file, at
    // once (it was an `Other` key error, after the hang).
    set_address_index(&dir, &own[2], 1_i64 << 31);
    let t = std::time::Instant::now();
    assert_eq!(
        core.current_receive_address().await.unwrap_err(),
        CoreError::WalletFileChanged,
        "index 2^31"
    );
    assert_quick(t, "index 2^31");
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Read one plain wallet setting (the core stopped).
fn get_setting(dir: &Path, key: &str) -> Option<String> {
    WalletDb::open(wallet_path(dir))
        .unwrap()
        .settings_get(key)
        .unwrap()
}

/// Set one plain wallet setting, or remove it with `None` (the core
/// stopped), the way someone with write access to the wallet file would.
fn set_setting(dir: &Path, key: &str, value: Option<&str>) {
    let db = WalletDb::open(wallet_path(dir)).unwrap();
    match value {
        Some(v) => db.settings_set(key, v).unwrap(),
        None => {
            db.conn()
                .execute(
                    "DELETE FROM settings WHERE key = ?1",
                    rusqlite::params![key],
                )
                .unwrap();
        }
    }
}

/// P6-X62: opening the wallet must refuse the changed file with
/// `WalletFileChanged`, at once (no gap window seeded up to the planted
/// index, so nothing derives up to it).
fn assert_start_refused(dir: &Path, what: &str) {
    let t = std::time::Instant::now();
    match Core::start(cfg(dir)) {
        Err(CoreError::WalletFileChanged) => {}
        Ok(core) => {
            CoreOnly::new(core).stop();
            panic!("{what}: the core opened the wallet");
        }
        Err(e) => panic!("{what}: expected WalletFileChanged, got {e:?}"),
    }
    assert_quick(t, what);
}

/// P6-X62 (X17-R item 8): a planted allocation counter past the derivation
/// cap (a plain setting; no address row needed) is a changed file when the
/// wallet opens. Before the cap it seeded the gap window, and the watch set
/// and the send key map then derived every address up to it: a silent hang,
/// then out of memory. Ascending, so a red run stops at the first value. Put
/// back, the wallet opens as before.
#[tokio::test]
async fn a_counter_past_the_derivation_cap_is_a_changed_file() {
    let _g = lock().await;
    let dir = fresh_dir("counter-cap");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    allocate_three(&core).await;
    core.stop();
    for side in ["external", "internal"] {
        let key = format!("counter/0/{side}");
        let saved = get_setting(&dir, &key);
        for planted in [
            u64::from(MAX_DERIVATION_INDEX) + 1,
            5_000_000,
            u64::from(u32::MAX),
            u64::from(u32::MAX) + 1,
        ] {
            set_setting(&dir, &key, Some(&planted.to_string()));
            assert_start_refused(&dir, &format!("{key} = {planted}"));
        }
        set_setting(&dir, &key, saved.as_deref());
    }
    let core = start(&dir);
    let rows: Vec<String> = core
        .receive_addresses(0, 100)
        .await
        .unwrap()
        .iter()
        .map(|r| r.address.display(&params()))
        .collect();
    assert_eq!(rows, vec![own[2].clone(), own[1].clone(), own[0].clone()]);
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X62 (X17-R item 8): a row at or past the derivation cap, even with
/// that index's own address, is a changed file: the list and the current
/// address refuse it (locked and unlocked), "New address" stores nothing
/// past it, and the wallet refuses to open with it. Before the cap the row
/// was listed, "New address" took the index after it, and the watch window
/// grew to it (minutes of derivation, hundreds of MB; out of memory near
/// 2^31). Put back, everything works again.
#[tokio::test]
async fn a_row_past_the_derivation_cap_is_a_changed_file() {
    let _g = lock().await;
    let dir = fresh_dir("row-cap");
    let core = start(&dir);
    restore(&core, own_words()).await;
    let own = external_addresses(OWN_WORDS, 3);
    allocate_three(&core).await;
    // Only address 2's row is left, so it is the lowest unpaid one too.
    delete_address_row(&dir, &own[0]);
    delete_address_row(&dir, &own[1]);
    for past in PAST_CAP {
        let theirs = external_address_at(OWN_WORDS, past);
        set_address_index(&dir, &own[2], i64::from(past));
        swap_address_text(&dir, &own[2], &theirs);
        for locked in [false, true] {
            let what = format!("row at {past}, its own text, locked {locked}");
            let t = std::time::Instant::now();
            assert_list_refused(&core, &[], &what).await;
            assert_eq!(
                core.current_receive_address().await.unwrap_err(),
                CoreError::WalletFileChanged,
                "current address, {what}"
            );
            assert_eq!(
                core.new_receive_address().await.unwrap_err(),
                CoreError::WalletFileChanged,
                "new address, {what}"
            );
            assert_quick(t, &what);
            if locked {
                core.unlock(pw()).await.unwrap();
            } else {
                core.lock().await;
            }
        }
        swap_address_text(&dir, &theirs, &own[2]);
        set_address_index(&dir, &own[2], 2);
    }
    // Nothing was stored past the cap, and the row put back lists again.
    let rows = core.receive_addresses(0, 100).await.unwrap();
    assert_eq!(rows.len(), 1, "nothing stored");
    assert_eq!(rows[0].index, 2);
    core.stop();

    // At open: an external row, and an internal (change) row, past the cap.
    let int_past =
        Keychain::from_mnemonic(&Mnemonic::from_words(OWN_WORDS).unwrap(), "", &params())
            .unwrap()
            .address(0, true, MAX_DERIVATION_INDEX, &params())
            .unwrap();
    for past in PAST_CAP {
        let theirs = external_address_at(OWN_WORDS, past);
        set_address_index(&dir, &own[2], i64::from(past));
        swap_address_text(&dir, &own[2], &theirs);
        assert_start_refused(&dir, &format!("external row at {past}"));
        swap_address_text(&dir, &theirs, &own[2]);
        set_address_index(&dir, &own[2], 2);
    }
    {
        let db = WalletDb::open(wallet_path(&dir)).unwrap();
        db.conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address)
                 VALUES (0, 1, ?1, ?2)",
                rusqlite::params![i64::from(MAX_DERIVATION_INDEX), int_past],
            )
            .unwrap();
    }
    assert_start_refused(&dir, "internal row at the cap");
    delete_address_row(&dir, &int_past);
    let core = start(&dir);
    assert_eq!(core.receive_addresses(0, 100).await.unwrap().len(), 1);
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A watch-only wallet's list keeps working, locked and unlocked, and is
/// checked against its account key.
#[tokio::test]
async fn a_watch_only_wallet_lists_its_addresses_and_refuses_a_swap() {
    let _g = lock().await;
    let dir = fresh_dir("list-watch");
    let core = start(&dir);
    restore(&core, RestoreSource::Xpub(account_xpub(OWN_WORDS))).await;
    let own = external_addresses(OWN_WORDS, 3);
    let foreign = external_addresses(FOREIGN_WORDS, 3);
    let want = vec![own[2].clone(), own[1].clone(), own[0].clone()];
    assert_eq!(allocate_three(&core).await, want);
    core.lock().await;
    let locked: Vec<String> = core
        .receive_addresses(0, 100)
        .await
        .unwrap()
        .iter()
        .map(|r| r.address.display(&params()))
        .collect();
    assert_eq!(locked, want);
    // Paging is unchanged: one row from offset 1.
    let page = core.receive_addresses(1, 1).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].index, 1);

    swap_address_text(&dir, &own[2], &foreign[2]);
    assert_list_refused(&core, &foreign, "watch-only, locked").await;
    core.unlock(pw()).await.unwrap();
    assert_list_refused(&core, &foreign, "watch-only, unlocked").await;
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// After a refused unlock the list refuses like every other receive call,
/// with rows to list and with none (an empty list is an answer too).
#[tokio::test]
async fn the_address_list_refuses_after_a_refused_unlock() {
    let _g = lock().await;
    for with_rows in [false, true] {
        let dir = fresh_dir("list-refused");
        let core = start(&dir);
        restore(&core, own_words()).await;
        if with_rows {
            allocate_three(&core).await;
        } else {
            assert!(core.receive_addresses(0, 100).await.unwrap().is_empty());
        }
        core.lock().await;
        plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
        assert_eq!(
            core.unlock(pw()).await.unwrap_err(),
            CoreError::WalletFileChanged
        );
        let why = format!("after the refused unlock (rows: {with_rows})");
        assert_list_refused(&core, &[], &why).await;
        core.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The locked-wallet address cache is rebuilt from the row an unlock
/// verified. A cache built from a swapped row at start does not survive
/// the row being put back: after the unlock and a lock, the next address
/// is the wallet's own.
#[tokio::test]
async fn a_verified_unlock_replaces_a_cache_built_from_a_swapped_row() {
    let _g = lock().await;
    let dir = fresh_dir("stale-cache");
    let core = start(&dir);
    restore(&core, own_words()).await;
    core.stop();
    let own = external_addresses(OWN_WORDS, 25);
    let foreign = external_addresses(FOREIGN_WORDS, 25);

    // Start on the swapped row (the cache is built from it), then the
    // genuine row is put back before the unlock, so the unlock passes.
    plant_xpub_row(&dir, &account_xpub(FOREIGN_WORDS));
    let core = start(&dir);
    plant_xpub_row(&dir, &account_xpub(OWN_WORDS));
    core.unlock(pw()).await.unwrap();
    core.lock().await;
    match core.new_receive_address().await {
        Ok(addr) => {
            let shown = addr.display(&params());
            assert!(!foreign.contains(&shown), "a foreign address: {shown}");
            assert!(own.contains(&shown), "not one of the wallet's own: {shown}");
        }
        Err(e) => panic!("the locked wallet could not hand out an address: {e}"),
    }
    let rows = core.receive_addresses(0, 100).await.unwrap();
    assert!(
        rows.iter()
            .all(|r| own.contains(&r.address.display(&params())))
    );
    core.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
