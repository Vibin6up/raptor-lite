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

/// The stored blob is envelope v3 (P6-V09: the v2 layout, password NFC
/// before the KDF) and its header carries the current PLAN §6.2
/// parameters (64 MiB / t = 3 / p = 1, little-endian u32s).
#[test]
fn stored_blob_header_carries_current_params() {
    let dir = testing::temp_dir("hdr");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault(PASSWORD, &fixture()).unwrap();

    let blob = stored_blob(&db).unwrap();
    assert_eq!(blob[0], 3, "envelope version must be 3 (NFC password)");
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

// ---- P6-V16b: payload version 2, update_vault, change_password_gated ----

/// Test bytes standing in for an authenticator secret and a reset hash.
const TOTP: [u8; 20] = [0xC3; 20];
const RESET_HASH: [u8; 32] = [0x3C; 32];
const XPUB: &str = "xpub-fixture-not-a-real-key";

/// The whole vault row (nonce, blob) as stored.
fn stored_row(db: &WalletDb) -> (Vec<u8>, Vec<u8>) {
    let row = db
        .conn()
        .query_row("SELECT nonce, blob FROM vault WHERE id = 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        });
    match row {
        Ok(row) => row,
        Err(e) => panic!("read the vault row: {e}"),
    }
}

/// A vault written with the lighter test KDF (the update path must keep
/// whatever parameters the envelope records, and the tests stay fast).
fn light_vault(tag: &str) -> (std::path::PathBuf, WalletDb) {
    let dir = testing::temp_dir(tag);
    let light = rl_store::vault::KdfParams {
        m_kib: 8_192,
        t: 1,
        p: 1,
    };
    let made = WalletDb::create(dir.join("wallet.sqlite")).and_then(|db| {
        db.store_vault_with_params(PASSWORD, &fixture(), &light)?;
        Ok(db)
    });
    match made {
        Ok(db) => (dir, db),
        Err(e) => panic!("create a wallet db with a light-KDF vault: {e}"),
    }
}

/// The new fields survive a store and a load: the stored payload is
/// version 2 and carries every extension.
#[test]
fn vault_round_trip_carries_the_version_2_fields() {
    let dir = testing::temp_dir("v2-roundtrip");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let mut s = fixture();
    s.set_account_xpub(Some(XPUB.to_owned()));
    s.set_ask_again(false);
    s.set_second_factor(&TOTP, Some(&RESET_HASH));
    s.set_second_factor_reset(Some((1_800_000_000, rl_store::ResetKind::Words)));
    assert_eq!(s.serialize()[0], 2, "payload version 2");
    db.store_vault(PASSWORD, &s).unwrap();

    let loaded = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    assert_eq!(loaded.account_xpub(), Some(XPUB));
    assert!(!loaded.ask_again());
    assert_eq!(loaded.totp_secret(), Some(&TOTP));
    assert_eq!(loaded.reset_hash(), Some(&RESET_HASH));
    assert_eq!(
        loaded.second_factor_reset(),
        Some((1_800_000_000, rl_store::ResetKind::Words))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `update_vault` changes the payload in place: the same password opens
/// it, the header bytes (KDF parameters and salt) are byte-identical, the
/// nonce is fresh, and the base secrets are untouched.
#[test]
fn update_vault_reseals_under_the_same_key_and_header() {
    let (dir, db) = light_vault("upd-ok");
    let (nonce_before, blob_before) = stored_row(&db);
    let header_len = rl_store::vault::HEADER_LEN;

    let out: Result<(), ()> = db
        .update_vault(PASSWORD, |s| {
            assert_eq!(
                s.mnemonic(),
                MNEMONIC.as_bytes(),
                "the closure sees the secrets"
            );
            s.set_second_factor(&TOTP, None);
            s.set_account_xpub(Some(XPUB.to_owned()));
            Ok(())
        })
        .unwrap();
    assert_eq!(out, Ok(()));

    let (nonce_after, blob_after) = stored_row(&db);
    assert_eq!(
        blob_after[..header_len],
        blob_before[..header_len],
        "the header (version, KDF parameters, salt) is copied verbatim"
    );
    assert_eq!(
        header_u32(&blob_after, 1),
        8_192,
        "still the vault's own KDF"
    );
    assert_ne!(nonce_after, nonce_before, "a fresh nonce on every write");
    assert_ne!(blob_after, blob_before);

    let loaded = db.load_vault(PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    assert_eq!(loaded.totp_secret(), Some(&TOTP));
    assert_eq!(loaded.account_xpub(), Some(XPUB));

    // A second update sees the first one's result and gets another nonce.
    let out: Result<(), ()> = db
        .update_vault(PASSWORD, |s| {
            assert_eq!(s.totp_secret(), Some(&TOTP));
            s.clear_second_factor();
            Ok(())
        })
        .unwrap();
    assert_eq!(out, Ok(()));
    let (nonce_third, _) = stored_row(&db);
    assert_ne!(nonce_third, nonce_after);
    assert!(db.load_vault(PASSWORD).unwrap().totp_secret().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A wrong password is `Authentication`, the closure never runs, and the
/// row is byte-identical.
#[test]
fn update_vault_with_a_wrong_password_leaves_the_row_untouched() {
    let (dir, db) = light_vault("upd-badpw");
    let before = stored_row(&db);
    let mut ran = false;
    let err = db
        .update_vault(b"not-the-password", |s| {
            ran = true;
            s.set_ask_again(false);
            Ok::<(), ()>(())
        })
        .unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("expected Authentication, got {other:?}"),
    }
    assert!(!ran, "the closure must not run for a wrong password");
    assert_eq!(stored_row(&db), before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The closure's own refusal comes back as the inner error and writes
/// nothing, even when it changed the secrets before refusing.
#[test]
fn update_vault_refused_by_the_closure_writes_nothing() {
    let (dir, db) = light_vault("upd-refused");
    let before = stored_row(&db);
    let out = db
        .update_vault(PASSWORD, |s| {
            s.set_second_factor(&TOTP, Some(&RESET_HASH));
            Err("wrong code")
        })
        .unwrap();
    assert_eq!(out, Err("wrong code"));
    assert_eq!(stored_row(&db), before, "a refusal must not write");
    assert!(db.load_vault(PASSWORD).unwrap().totp_secret().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// No vault row yet: typed `NotFound`, the closure never runs.
#[test]
fn update_vault_without_a_row_is_typed() {
    let dir = testing::temp_dir("upd-norow");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let err = db.update_vault(PASSWORD, |_| Ok::<(), ()>(())).unwrap_err();
    match &err {
        StoreError::Vault(VaultError::NotFound) => {}
        other => panic!("expected NotFound, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A password change keeps the version 2 fields: two-step unlock, the
/// switch and the bound xpub survive it.
#[test]
fn change_password_carries_the_version_2_fields() {
    let (dir, db) = light_vault("chpw-v2");
    let out: Result<(), ()> = db
        .update_vault(PASSWORD, |s| {
            s.set_second_factor(&TOTP, Some(&RESET_HASH));
            s.set_ask_again(false);
            s.set_account_xpub(Some(XPUB.to_owned()));
            Ok(())
        })
        .unwrap();
    assert_eq!(out, Ok(()));

    const NEW_PASSWORD: &[u8] = b"vault-test-password-2";
    db.change_password(PASSWORD, NEW_PASSWORD).unwrap();
    let loaded = db.load_vault(NEW_PASSWORD).unwrap();
    assert_secrets_match(&loaded);
    assert_eq!(loaded.totp_secret(), Some(&TOTP));
    assert_eq!(loaded.reset_hash(), Some(&RESET_HASH));
    assert!(!loaded.ask_again());
    assert_eq!(loaded.account_xpub(), Some(XPUB));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The gate runs after the old password opened the vault and sees the
/// secrets. `false` is `Refused`: the row is byte-identical and the old
/// password still works. A wrong old password never reaches the gate.
#[test]
fn change_password_gated_refuses_without_writing() {
    let (dir, db) = light_vault("chpw-gate");
    let out: Result<(), ()> = db
        .update_vault(PASSWORD, |s| {
            s.set_second_factor(&TOTP, None);
            Ok(())
        })
        .unwrap();
    assert_eq!(out, Ok(()));
    let before = stored_row(&db);
    const NEW_PASSWORD: &[u8] = b"vault-test-password-2";

    // Wrong old password: Authentication, the gate is not asked.
    let mut asked = 0;
    let err = db
        .change_password_gated(b"not-the-old-password", NEW_PASSWORD, &mut |_| {
            asked += 1;
            true
        })
        .unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("expected Authentication, got {other:?}"),
    }
    assert_eq!(asked, 0);
    assert_eq!(stored_row(&db), before);

    // The gate refuses: Refused, nothing written.
    let mut saw_secret = false;
    let err = db
        .change_password_gated(PASSWORD, NEW_PASSWORD, &mut |s| {
            saw_secret = s.totp_secret() == Some(&TOTP);
            false
        })
        .unwrap_err();
    match &err {
        StoreError::Vault(VaultError::Refused) => {}
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(saw_secret, "the gate sees the decrypted secrets");
    assert_eq!(stored_row(&db), before, "a refused change must not write");
    assert!(
        db.load_vault(PASSWORD).is_ok(),
        "the old password still works"
    );
    assert!(db.load_vault(NEW_PASSWORD).is_err());

    // The gate allows: the change goes through.
    db.change_password_gated(PASSWORD, NEW_PASSWORD, &mut |_| true)
        .unwrap();
    assert_eq!(
        db.load_vault(NEW_PASSWORD).unwrap().totp_secret(),
        Some(&TOTP)
    );
    assert!(db.load_vault(PASSWORD).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
// ---------------------------------------------------------------------
// P6-V09 (finding 064 card 2): the password is NFC-normalised before the
// KDF and the envelope records it (v3); a v2 vault keeps the bytes as typed.

/// Light KDF parameters for the NFC tests (recorded in the header).
const LIGHT: rl_store::vault::KdfParams = rl_store::vault::KdfParams {
    m_kib: 8,
    t: 1,
    p: 1,
};

/// The BIP39 all-zero vector the old-code fixture below holds.
const M12: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// A v2 vault row written by the pre-V09 code (`store_vault_with_params` at
/// base 77f791c2, KDF m = 8 KiB / t = 1 / p = 1): mnemonic M12, empty
/// passphrase, no WIFs; password `Cafe\u{301}-Old-Vault-7!` typed with a
/// DECOMPOSED é. Test data only.
const V2_NONCE_HEX: &str = "15b5b412c1a47d189e19fef4343d868fd7a2d2a0067f3238";
const V2_BLOB_HEX: &str = "02080000000100000001000000e4b81ad9a97534f05d045ef84c03c3f574894d110678e786b3dfd1ca30a5be1c57bfa0394824dd7e9dba87a1a8573f0fda212566eab8d983573cce409426038f324dbcaa34eaefa54f2ecace91017a165155d64fefe0f451b7c0b65e8383bc269adab1f702747fd7a752eb351c3cbce02a1be88d083559f0b8a733e20626702dac7483a5eb735146b04c5ff5c5de97204c66afc5c4b385aa7c7c";
const V2_PW_TYPED: &str = "Cafe\u{301}-Old-Vault-7!";
const V2_PW_COMPOSED: &str = "Caf\u{e9}-Old-Vault-7!";

#[allow(clippy::unwrap_used)] // test helper: a bad fixture must panic
fn hex_bytes(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// A store whose vault row is the old code's v2 fixture.
#[allow(clippy::unwrap_used)] // test helper: setup failure must panic
fn v2_fixture_db(tag: &str) -> (std::path::PathBuf, WalletDb) {
    let dir = testing::temp_dir(tag);
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault_with_params(PASSWORD, &fixture(), &LIGHT)
        .unwrap();
    db.conn()
        .execute(
            "UPDATE vault SET nonce = ?1, blob = ?2 WHERE id = 1",
            rusqlite::params![hex_bytes(V2_NONCE_HEX), hex_bytes(V2_BLOB_HEX)],
        )
        .unwrap();
    (dir, db)
}

#[test]
fn composed_and_decomposed_e_unlock_the_same_new_vault() {
    let dir = testing::temp_dir("nfc");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let composed = "Caf\u{e9}-Strong-9x!";
    let decomposed = "Cafe\u{301}-Strong-9x!";
    db.store_vault_with_params(composed.as_bytes(), &fixture(), &LIGHT)
        .unwrap();
    assert_eq!(stored_blob(&db).unwrap()[0], 3, "new vaults record NFC");
    assert_secrets_match(&db.load_vault(decomposed.as_bytes()).unwrap());
    assert_secrets_match(&db.load_vault(composed.as_bytes()).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_vault_from_the_old_code_unlocks_with_the_bytes_as_typed() {
    let (dir, db) = v2_fixture_db("v2-typed");
    let loaded = db.load_vault(V2_PW_TYPED.as_bytes()).unwrap();
    assert_eq!(loaded.mnemonic(), M12.as_bytes());
    assert!(loaded.bip39_passphrase().is_empty());
    // No NFC on a v2 vault: the composed form was never its password.
    match db.load_vault(V2_PW_COMPOSED.as_bytes()).unwrap_err() {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("expected Authentication, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn change_password_moves_a_v2_vault_to_v3_nfc() {
    let (dir, db) = v2_fixture_db("v2-change");
    let new_decomposed = "Ne\u{301}e-Vault-42#x";
    let new_composed = "N\u{e9}e-Vault-42#x";
    db.change_password(V2_PW_TYPED.as_bytes(), new_decomposed.as_bytes())
        .unwrap();
    assert_eq!(stored_blob(&db).unwrap()[0], 3, "rewritten as v3");
    let loaded = db.load_vault(new_composed.as_bytes()).unwrap();
    assert_eq!(loaded.mnemonic(), M12.as_bytes());
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V17c: an in-place update (`update_vault`, P6-V16b) of the old code's
/// v2 vault, whose password was typed with a decomposed é, writes it as v3
/// (NFC) under a fresh salt — never re-sealed under the as-typed key. Both
/// forms of the password then open it, a wrong one does not, the payload
/// is upgraded to version 2, and a second update keeps the v3 header.
#[test]
fn update_vault_moves_a_v2_vault_to_v3_nfc() {
    let (dir, db) = v2_fixture_db("v2-update");
    let before = stored_blob(&db).unwrap();
    let out: Result<(), ()> = db
        .update_vault(V2_PW_TYPED.as_bytes(), |s| {
            s.set_account_xpub(Some("xpub-test".to_owned()));
            Ok(())
        })
        .unwrap();
    assert_eq!(out, Ok(()));
    let after = stored_blob(&db).unwrap();
    assert_eq!(after[0], 3, "rewritten as v3");
    assert_ne!(&after[13..29], &before[13..29], "a fresh salt");
    for pw in [V2_PW_TYPED, V2_PW_COMPOSED] {
        let loaded = db.load_vault(pw.as_bytes()).unwrap();
        assert_eq!(loaded.mnemonic(), M12.as_bytes());
        assert_eq!(loaded.account_xpub(), Some("xpub-test"));
    }
    match db.load_vault(b"Cafe-Old-Vault-7!").unwrap_err() {
        StoreError::Vault(VaultError::Authentication) => {}
        other => panic!("expected Authentication, got {other:?}"),
    }
    let out: Result<(), ()> = db
        .update_vault(V2_PW_COMPOSED.as_bytes(), |_| Ok(()))
        .unwrap();
    assert_eq!(out, Ok(()));
    assert_eq!(&stored_blob(&db).unwrap()[..29], &after[..29], "runs once");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_envelope_version_is_a_format_error() {
    let dir = testing::temp_dir("v4env");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    db.store_vault_with_params(PASSWORD, &fixture(), &LIGHT)
        .unwrap();
    let mut blob = stored_blob(&db).unwrap();
    blob[0] = 4;
    db.replace_vault_blob(&blob).unwrap();
    match db.load_vault(PASSWORD).unwrap_err() {
        StoreError::Vault(VaultError::Format(msg)) => {
            assert!(msg.contains("unsupported envelope version"), "got: {msg}");
        }
        other => panic!("expected Format, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X140: `replace_vault` seals other contents under a new password
/// without opening the old vault; the old password and the old envelope are
/// gone, the second-factor row is cleared with it; no vault is `NotFound`,
/// and a vault changed since the snapshot is left alone.
#[test]
fn replace_vault_drops_the_old_contents_for_good() {
    let dir = rl_store::testing::temp_dir("vault-replace");
    let path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&path).unwrap();
    let new = VaultSecrets::new("alpha beta", "", Vec::new());
    assert!(matches!(
        db.vault_snapshot(),
        Err(StoreError::Vault(VaultError::NotFound))
    ));
    assert!(!db.has_vault().unwrap(), "no vault was made");

    let old = VaultSecrets::new("gamma delta", "", Vec::new());
    db.store_vault(b"old-password", &old).unwrap();
    let stale = db.vault_snapshot().unwrap();
    db.store_vault(b"old-password", &old).unwrap();
    db.set_second_factor_hint(true, None).unwrap();
    db.record_code_fail(1_800_000_000).unwrap();
    assert!(matches!(
        db.replace_vault(&stale, b"new-password", &new),
        Err(StoreError::Vault(VaultError::Changed))
    ));
    assert!(
        db.load_vault(b"old-password").is_ok(),
        "nothing was written"
    );
    let nonce: Vec<u8> = db
        .conn()
        .query_row("SELECT nonce FROM vault WHERE id = 1", [], |r| r.get(0))
        .unwrap();

    let now = db.vault_snapshot().unwrap();
    db.replace_vault(&now, b"new-password", &new).unwrap();
    assert!(matches!(
        db.load_vault(b"old-password"),
        Err(StoreError::Vault(VaultError::Authentication))
    ));
    let got = db.load_vault(b"new-password").unwrap();
    assert!(got.mnemonic() == b"alpha beta");
    assert_eq!(
        db.second_factor_state().unwrap(),
        rl_store::SecondFactorState::default()
    );
    for f in [path.clone(), dir.join("wallet.sqlite-wal")] {
        let bytes = std::fs::read(&f).unwrap_or_default();
        assert!(
            !bytes.windows(nonce.len()).any(|w| w == nonce),
            "the old envelope is off the disk"
        );
    }
}
