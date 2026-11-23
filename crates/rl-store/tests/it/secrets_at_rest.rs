//! P6-F006 items 1 and 2: secrets at rest. Item 1 — the wallet database file
//! is owner-only `0600` on Unix (a plain SQLite create leaves it `0644` minus
//! umask, world-readable on hosts with world-readable home dirs), and
//! `open` fixes a too-permissive file. Item 2 — after `change_password`, the
//! old envelope's KDF salt is gone from the file (main + WAL): `secure_delete`
//! zeroes freed pages and the trailing WAL checkpoint drops the old row.
//!
//! The permission tests are Unix-only (`PermissionsExt`); the
//! `change_password` file-scan test runs everywhere.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use rl_store::testing;
use rl_store::{VaultSecrets, WalletDb};

/// Published BIP39 24-word test vector (test data, not a real seed).
const MNEMONIC: &str = "letter advice cabbage absurd amount word electric aunt apart apple raw \
                        special road burst clutch interest rapid similar open unique ordinary \
                        shift sun";
const PASSPHRASE: &str = "correct horse battery staple";
const WIF_1: &str = "Kz2a45L6pzFRK1t65m52Q7uFfFn7V2a2cD8wX5tYqJ3nHjGbRtWx";
const WIF_2: &str = "L1aB3cD4eF5gH6iJ7kL8mN9oP0qR1sT2uV3wX4yZ5aB6cD7eF8g";

const OLD_PASSWORD: &[u8] = b"old-password-rotated-away";
const NEW_PASSWORD: &[u8] = b"new-strong-password";

/// The KDF salt's position inside the v2 envelope: `[version][m_kib LE
/// u32][t LE u32][p LE u32][salt 16]` — the 16 bytes at offset 13..29.
const SALT_OFFSET: usize = 13;
const SALT_LEN: usize = 16;

fn fixture() -> VaultSecrets {
    VaultSecrets::new(
        MNEMONIC.as_bytes().to_vec(),
        PASSPHRASE.as_bytes().to_vec(),
        vec![WIF_1.as_bytes().to_vec(), WIF_2.as_bytes().to_vec()],
    )
}

/// The raw vault blob bytes for the single row (id = 1).
fn read_blob(db: &WalletDb) -> Vec<u8> {
    let out = db
        .conn()
        .query_row("SELECT blob FROM vault WHERE id = 1", [], |row| {
            row.get::<_, Vec<u8>>(0)
        });
    match out {
        Ok(b) => b,
        Err(e) => panic!("read the vault blob: {e}"),
    }
}

/// A byte buffer contains `needle` (the old salt is 16 random bytes — a false
/// positive would require a 128-bit coincidence, i.e. never).
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Item 1: a freshly created `wallet.sqlite` is owner-only `0600` — not
/// group/other readable. (With umask 022 SQLite creates it 0644; we tighten
/// it right after create.)
#[cfg(unix)]
#[test]
fn wallet_db_file_is_owner_only_after_create() {
    let dir = testing::temp_dir("perm-create");
    let path = dir.join("wallet.sqlite");
    {
        let db = WalletDb::create(&path).expect("create");
        // Force a write so a WAL sibling may exist, then drop the handle.
        db.settings_set("k", "v").expect("settings_set");
    }
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "wallet.sqlite must be owner-only 0600, was {mode:o}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Item 1 (fix-on-open): a `wallet.sqlite` left group/other-readable (an old
/// install, or a permissive-umask host) is tightened to `0600` when opened.
#[cfg(unix)]
#[test]
fn open_tightens_a_too_readable_wallet_file() {
    let dir = testing::temp_dir("perm-open");
    let path = dir.join("wallet.sqlite");
    {
        let db = WalletDb::create(&path).expect("create");
        db.settings_set("k", "v").expect("settings_set");
    }
    // Simulate a pre-existing 0644 file (group + other readable).
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    {
        let _db = WalletDb::open(&path).expect("open fixes the mode");
    }
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "open must fix a 0644 wallet file to 0600, was {mode:o}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Item 2: after `change_password`, the old envelope's 16-byte KDF salt
/// appears zero times in the file on disk (main file + WAL). The old
/// ciphertext was encrypted under the old password; a file copied after the
/// change must not still let the old password keep working.
#[test]
fn change_password_leaves_no_old_envelope_in_the_file() {
    let dir = testing::temp_dir("pw-rotate");
    let path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&path).expect("create");
    db.store_vault(OLD_PASSWORD, &fixture())
        .expect("store vault");

    // Capture the old envelope's KDF salt before the rotation.
    let old_blob = read_blob(&db);
    assert!(
        old_blob.len() >= SALT_OFFSET + SALT_LEN,
        "blob shorter than the header + salt: {} bytes",
        old_blob.len()
    );
    let old_salt = &old_blob[SALT_OFFSET..SALT_OFFSET + SALT_LEN];

    db.change_password(OLD_PASSWORD, NEW_PASSWORD)
        .expect("change_password");

    // Read the file back exactly as it sits on disk: the main file plus any
    // WAL sibling. `change_password` checkpoints the WAL (TRUNCATE), so the
    // old row must be gone from both.
    let main_bytes = std::fs::read(&path).expect("read main file");
    let wal_path = path.with_extension("sqlite-wal");
    let wal_bytes = std::fs::read(&wal_path).unwrap_or_default();

    assert!(
        !contains(&main_bytes, old_salt),
        "the main file still holds the old envelope's KDF salt after a password change"
    );
    assert!(
        !contains(&wal_bytes, old_salt),
        "the WAL still holds the old envelope's KDF salt after a password change"
    );

    // The new password still works (the rotation was a re-encrypt, not a
    // data loss) — guards against an over-eager wipe.
    let secrets = db.load_vault(NEW_PASSWORD).expect("new password loads");
    assert_eq!(secrets.mnemonic(), MNEMONIC.as_bytes());
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V16b (finding 066): the authenticator secret and the reset-code hash
/// rest only inside the encrypted vault. After turning two-step unlock on
/// (an in-place vault update), using the plain state row, and turning it
/// off again, neither byte pattern appears anywhere in the file on disk
/// (main file + WAL) — not in the plain `second_factor` table, not in a
/// leftover page.
#[test]
fn the_authenticator_secret_never_rests_outside_the_vault() {
    // Distinct 20- and 32-byte patterns (test bytes, not real secrets).
    let totp: [u8; 20] = core::array::from_fn(|i| 0x41 + i as u8);
    let reset_hash: [u8; 32] = core::array::from_fn(|i| 0xA0 ^ (i as u8).wrapping_mul(7));

    let dir = testing::temp_dir("totp-at-rest");
    let path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&path).expect("create");
    db.store_vault(OLD_PASSWORD, &fixture())
        .expect("store vault");

    let on: Result<(), ()> = db
        .update_vault(OLD_PASSWORD, |s| {
            s.set_second_factor(&totp, Some(&reset_hash));
            Ok(())
        })
        .expect("turn on");
    assert_eq!(on, Ok(()));
    db.set_second_factor_hint(true, Some(rl_store::ResetKind::Code))
        .expect("hint");
    db.record_code_fail(1_800_000_000).expect("strike");
    db.record_code_ok(Some(60_000_000)).expect("ok");

    let scan = |when: &str| {
        let main_bytes = std::fs::read(&path).expect("read main file");
        let wal_bytes = std::fs::read(path.with_extension("sqlite-wal")).unwrap_or_default();
        for (name, bytes) in [("main file", &main_bytes), ("WAL", &wal_bytes)] {
            assert!(
                !contains(bytes, &totp),
                "{when}: the {name} holds the authenticator secret in the clear"
            );
            assert!(
                !contains(bytes, &reset_hash),
                "{when}: the {name} holds the reset-code hash in the clear"
            );
        }
    };
    scan("two-step unlock on");

    // The vault does hold them (so the scan above is not vacuous).
    let loaded = db.load_vault(OLD_PASSWORD).expect("load");
    assert_eq!(loaded.totp_secret(), Some(&totp));
    assert_eq!(loaded.reset_hash(), Some(&reset_hash));

    let off: Result<(), ()> = db
        .update_vault(OLD_PASSWORD, |s| {
            s.clear_second_factor();
            Ok(())
        })
        .expect("turn off");
    assert_eq!(off, Ok(()));
    db.clear_second_factor_state().expect("clear");
    scan("two-step unlock off again");
    assert!(
        db.load_vault(OLD_PASSWORD)
            .expect("load")
            .totp_secret()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
