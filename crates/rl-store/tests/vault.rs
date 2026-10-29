//! Vault tests (PLAN §6.2): round-trip, wrong-password tag failure, nonce
//! freshness, password change, unlock-time budget.

use rl_store::testing;
use rl_store::{StoreError, VaultError, VaultSecrets, WalletDb};

/// Published BIP39 24-word test vector (test data, not a real seed).
const MNEMONIC: &str = "letter advice cabbage absurd amount word electric aunt apart apple raw \
                        special road burst clutch interest rapid similar open unique ordinary \
                        shift sun";
const PASSPHRASE: &str = "correct horse battery staple";
/// Opaque fixture bytes standing in for two imported WIF private keys.
const WIF_1: &str = "Kz2a45L6pzFRK1t65m52Q7uFfFn7V2a2cD8wX5tYqJ3nHjGbRtWx";
const WIF_2: &str = "L1aB3cD4eF5gH6iJ7kL8mN9oP0qR1sT2uV3wX4yZ5aB6cD7eF8g";

const PASSWORD: &[u8] = b"vault-test-password-1";

fn fixture() -> VaultSecrets {
    VaultSecrets::new(
        MNEMONIC.as_bytes().to_vec(),
        PASSPHRASE.as_bytes().to_vec(),
        vec![WIF_1.as_bytes().to_vec(), WIF_2.as_bytes().to_vec()],
    )
}

fn assert_secrets_match(secrets: &VaultSecrets) {
    assert_eq!(secrets.mnemonic(), MNEMONIC.as_bytes());
    assert_eq!(secrets.bip39_passphrase(), PASSPHRASE.as_bytes());
    let wifs: Vec<&[u8]> = secrets
        .imported_wifs()
        .iter()
        .map(|w| w.as_slice())
        .collect();
    assert_eq!(wifs, vec![WIF_1.as_bytes(), WIF_2.as_bytes()]);
}

#[test]
fn vault_round_trip_mnemonic_passphrase_two_wifs() {
    let dir = testing::temp_dir("roundtrip");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    let loaded = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&loaded);

    // A second store under the same password replaces the row cleanly.
    db.store_vault(PASSWORD, &fixture()).unwrap();
    let again = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&again);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wrong_password_fails_cleanly_at_tag_check() {
    let dir = testing::temp_dir("wrongpw");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    let err = db.load_vault(b"totally-wrong-password").unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("expected AEAD authentication failure, got {other:?}"),
    }
    // The stored row is untouched and the correct password still works.
    let ok = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&ok);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loading_without_vault_row_is_typed_not_panic() {
    let dir = testing::temp_dir("nolock");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    assert!(!db.has_vault().unwrap());
    let err = db.load_vault(PASSWORD).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::NotFound) => {}
        other => panic!("expected NotFound, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_writes_use_distinct_nonces() {
    let dir = testing::temp_dir("nonces");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();
    let nonce1: Vec<u8> = db
        .conn()
        .query_row("SELECT nonce FROM vault WHERE id = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(nonce1.len(), 24);

    db.store_vault(PASSWORD, &fixture()).unwrap();
    let nonce2: Vec<u8> = db
        .conn()
        .query_row("SELECT nonce FROM vault WHERE id = 1", [], |r| r.get(0))
        .unwrap();

    assert_ne!(nonce1, nonce2, "two writes must use distinct nonces");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn change_password_reencrypts_and_invalidates_old() {
    let dir = testing::temp_dir("chpw");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    const NEW_PASSWORD: &[u8] = b"vault-test-password-2";
    db.change_password(PASSWORD, NEW_PASSWORD).unwrap();

    // New password decrypts the same secrets exactly.
    let loaded = db.load_vault(NEW_PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    // Old password now fails at the tag check.
    let err = db.load_vault(PASSWORD).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("old password should fail with Authentication, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn change_password_with_wrong_old_password_leaves_row_untouched() {
    let dir = testing::temp_dir("chpw-bad");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    let err = db
        .change_password(b"not-the-old-password", b"whatever")
        .unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("expected Authentication, got {other:?}"),
    }
    // Original password still works — the swap rolled back.
    let ok = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&ok);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secret_types_debug_masked() {
    let s = fixture();
    let text = format!("{s:?}");
    assert!(text.contains("<redacted"), "Debug must mask, got: {text}");
    assert!(!text.contains(MNEMONIC), "Debug leaked the mnemonic");
    assert!(!text.contains(WIF_1), "Debug leaked a WIF");
    assert!(!text.contains(PASSPHRASE), "Debug leaked the passphrase");
}

/// PLAN §6.2 budget: measured unlock (Argon2id, final parameters — see
/// ADR-0005) target < 1 s on this machine. The ADR-0005 numbers come from
/// this measurement.
#[test]
fn unlock_time_within_plan_budget() {
    let (median_ms, max_ms) = rl_store::vault::measure_unlock(7);
    eprintln!(
        "unlock (Argon2id m={kib} KiB t={t} p={p}): median {median_ms:.1} ms, max {max_ms:.1} ms",
        kib = rl_store::vault::ARGON2_MEMORY_KIB,
        t = rl_store::vault::ARGON2_TIME,
        p = rl_store::vault::ARGON2_PARALLELISM
    );
    assert!(
        max_ms < 1_000.0,
        "unlock exceeded the PLAN §6.2 budget (< 1 s): max {max_ms:.1} ms"
    );
}
