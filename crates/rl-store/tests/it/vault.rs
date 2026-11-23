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

/// P6-G01 (finding 045): a reader that holds a WAL snapshot keeps the
/// post-commit checkpoint busy. The change itself MUST still succeed —
/// the commit is the password change (fails on main: `WalBusy`). After
/// the reader closes, the pending checkpoint settles and the WAL no
/// longer carries the pre-change envelope bytes.
#[test]
fn change_password_succeeds_while_a_reader_holds_the_wal() {
    use rusqlite::Connection;

    let dir = testing::temp_dir("chpw-wal-busy");
    let path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&path).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    // The pre-change envelope bytes, read with plain SQL — compared later,
    // never printed.
    let old_envelope: Vec<u8> = db
        .conn()
        .query_row("SELECT blob FROM vault WHERE id = 1", [], |r| r.get(0))
        .unwrap();

    const NEW_PASSWORD: &[u8] = b"vault-test-password-2";

    // A second plain connection with an open read transaction holds a WAL
    // snapshot, so a TRUNCATE checkpoint reports busy.
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT nonce FROM vault WHERE id = 1;")
        .unwrap();

    // The commit succeeds; the busy checkpoint must NOT fail the change.
    db.change_password(PASSWORD, NEW_PASSWORD).unwrap();

    // The new password decrypts the same secrets; the old one fails at the
    // AEAD tag check.
    let loaded = db.load_vault(NEW_PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    let err = db.load_vault(PASSWORD).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("old password should fail with Authentication, got {other:?}"),
    }

    // The reader lets go; the pending checkpoint settles...
    reader.close().unwrap();
    db.run_pending_checkpoint().unwrap();

    // ...and the WAL no longer carries the pre-change envelope bytes.
    let wal = std::fs::read(dir.join("wallet.sqlite-wal")).unwrap_or_default();
    assert!(
        !wal.windows(old_envelope.len())
            .any(|w| w == old_envelope.as_slice()),
        "the WAL still contains the pre-change envelope"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-G01 (finding 045), crash shape: a process that dies between the
/// commit and the pending checkpoint. Reopen (reader still holding the
/// WAL) → the new password opens the vault. Close the reader, reopen
/// once more → the open's checkpoint has run and the WAL is empty.
#[test]
fn crash_between_commit_and_checkpoint_recovers_on_reopen() {
    use rusqlite::Connection;

    let dir = testing::temp_dir("chpw-crash");
    let path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&path).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    const NEW_PASSWORD: &[u8] = b"vault-test-password-2";

    // A reader keeps the WAL busy while the change commits...
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT nonce FROM vault WHERE id = 1;")
        .unwrap();
    db.change_password(PASSWORD, NEW_PASSWORD).unwrap();

    // ...and the process dies before the pending checkpoint runs.
    drop(db);

    // Reopen (the reader is still holding the WAL): the new password opens
    // the vault.
    let db2 = WalletDb::open(&path).unwrap();
    let loaded = db2.load_vault(NEW_PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    drop(db2);

    // The reader lets go; the next open checkpoints — the WAL is empty.
    reader.close().unwrap();
    let db3 = WalletDb::open(&path).unwrap();
    let wal = std::fs::metadata(dir.join("wallet.sqlite-wal")).unwrap();
    assert_eq!(wal.len(), 0, "the WAL must be checkpointed on open");
    drop(db3);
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

// ---- P2-B1-F2: envelope v2 (KDF parameters recorded in the header) ----

/// Read the stored blob column straight out of the vault row.
fn stored_blob(db: &WalletDb) -> std::result::Result<Vec<u8>, String> {
    db.conn()
        .query_row("SELECT blob FROM vault WHERE id = 1", [], |r| r.get(0))
        .map_err(|e| e.to_string())
}

/// A little-endian u32 from four header bytes at `offset`.
fn header_u32(blob: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        blob[offset],
        blob[offset + 1],
        blob[offset + 2],
        blob[offset + 3],
    ])
}

/// The stored blob is envelope v2 and its header carries the current
/// PLAN §6.2 parameters (64 MiB / t = 3 / p = 1, little-endian u32s).
#[test]
fn stored_blob_header_carries_current_params() {
    let dir = testing::temp_dir("hdr");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    let blob = stored_blob(&db).unwrap();
    assert_eq!(blob[0], 2, "envelope version must be 2");
    assert_eq!(
        header_u32(&blob, 1),
        65_536,
        "header must record m = 64 MiB"
    );
    assert_eq!(header_u32(&blob, 5), 3, "header must record t = 3");
    assert_eq!(header_u32(&blob, 9), 1, "header must record p = 1");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The decode path uses the parameters recorded in the blob, not the
/// current constants: a vault written with lighter parameters (8 MiB /
/// t = 1) still loads with the right password.
#[test]
fn load_uses_the_blobs_recorded_params() {
    let dir = testing::temp_dir("lightparams");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let light = rl_store::vault::KdfParams {
        m_kib: 8_192,
        t: 1,
        p: 1,
    };
    db.store_vault_with_params(PASSWORD, &fixture(), &light)
        .unwrap();

    let blob = stored_blob(&db).unwrap();
    assert_eq!(
        header_u32(&blob, 1),
        8_192,
        "header must record the lighter params"
    );
    assert_eq!(header_u32(&blob, 5), 1);

    let loaded = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hostile parameters recorded in the blob fail with typed
/// `VaultError::KdfParams` before any KDF run — no panic, no large
/// allocation (AGENTS rule 5).
#[test]
fn hostile_blob_params_fail_typed_before_any_kdf() {
    let cases: [(&str, &str, usize, [u8; 4]); 4] = [
        ("hostile-mmax", "m = u32::MAX", 1, u32::MAX.to_le_bytes()),
        ("hostile-t0", "t = 0", 5, 0_u32.to_le_bytes()),
        ("hostile-p0", "p = 0", 9, 0_u32.to_le_bytes()),
        ("hostile-t17", "t = 17", 5, 17_u32.to_le_bytes()),
    ];
    for (tag, name, offset, field) in cases {
        let dir = testing::temp_dir(tag);
        let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
        db.store_vault(PASSWORD, &fixture()).unwrap();

        let mut blob = stored_blob(&db).unwrap();
        blob[offset..offset + 4].copy_from_slice(&field);
        db.replace_vault_blob(&blob).unwrap();

        let err = db.load_vault(PASSWORD).unwrap_err();
        match &err {
            StoreError::Vault(VaultError::KdfParams) => {}
            other => panic!("{name}: expected KdfParams, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A v1 envelope (version byte 1) is rejected as a format error — no
/// migration (the v1 vault only ever existed in tests before P2-B1-F2).
#[test]
fn v1_envelope_rejected_as_format() {
    let dir = testing::temp_dir("v1env");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    // Crafted v1 layout: version 1 + 16-byte salt + ciphertext-like tail.
    let mut v1 = Vec::with_capacity(1 + 16 + 48);
    v1.push(1);
    v1.extend_from_slice(&[9_u8; 16]);
    v1.extend_from_slice(&[0_u8; 48]);
    db.replace_vault_blob(&v1).unwrap();

    let err = db.load_vault(PASSWORD).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Format(msg)) => {
            assert!(msg.contains("unsupported envelope version"), "got: {msg}");
        }
        other => panic!("expected Format, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A single flipped header byte produces a typed error, never a panic: a
/// salt flip fails the AEAD tag check (the header is the associated data),
/// and a t flip derives a different key → same tag failure.
#[test]
fn flipped_header_byte_fails_typed() {
    // Salt flip → Authentication (AAD mismatch).
    let dir = testing::temp_dir("flip-salt");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();
    let mut blob = stored_blob(&db).unwrap();
    blob[13] ^= 0xFF; // first byte of the KDF salt
    db.replace_vault_blob(&blob).unwrap();
    let err = db.load_vault(PASSWORD).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("salt flip: expected Authentication, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);

    // t flip (3 → 4, still valid params) → different key → Authentication.
    let dir = testing::temp_dir("flip-t");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();
    let mut blob = stored_blob(&db).unwrap();
    let t_plus_one = header_u32(&blob, 5) + 1;
    blob[5..9].copy_from_slice(&t_plus_one.to_le_bytes());
    db.replace_vault_blob(&blob).unwrap();
    let err = db.load_vault(PASSWORD).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("t flip: expected Authentication, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
