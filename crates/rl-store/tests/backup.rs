//! Backup tests (PLAN §6.2): backup→restore round-trip is byte-identical at
//! the row level; a tampered backup file is rejected by the checksum before
//! any restore.

use std::collections::BTreeMap;

use rusqlite::types::Value;

use rl_store::backup;
use rl_store::testing;
use rl_store::{BackupError, StoreError, VaultSecrets, WalletDb};

const PASSWORD: &[u8] = b"backup-test-password";

fn fixture() -> VaultSecrets {
    VaultSecrets::new(
        vec![104_u8; 150],
        vec![99_u8; 24],
        vec![vec![48_u8; 62], vec![49_u8; 63]],
    )
}

/// Populate a wallet database with rows in several tables.
fn populate(db: &WalletDb) -> Result<(), rl_store::StoreError> {
    db.settings_set("language", "en-US")?;
    db.settings_set("auto_lock_minutes", "10")?;
    db.store_vault(PASSWORD, &fixture())?;
    db.conn().execute(
        "INSERT INTO keys (account, chain, xpub) VALUES (0, 0, 'rtmpub0External')",
        [],
    )?;
    db.conn().execute(
        "INSERT INTO addresses (account, chain, derivation_index, address)
             VALUES (0, 0, 0, 'rtest1QvXkPzRtW9mY4uEaBcDfGhJkLmNpQs')",
        [],
    )?;
    db.conn().execute(
        "INSERT INTO address_book (address, label) VALUES ('RTVx9mY4uEaBcDfGhJkLmNpQs', 'Cassie')",
        [],
    )?;
    let txid = vec![0xAB_u8; 32];
    db.conn().execute(
        "INSERT INTO transactions (txid, raw, status, time, amount_in_sat, amount_out_sat, fee_sat)
             VALUES (?1, ?2, 'Confirmed', 1793000000, 250000, 200000, 500)",
        rusqlite::params![txid, b"raw-tx-bytes"],
    )?;
    db.conn().execute(
        "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags)
             VALUES (?1, 1, 'RTVx9mY4uEaBcDfGhJkLmNpQs', 50000, 100, 'Confirmed', 0)",
        [txid],
    )?;
    Ok(())
}

fn row_snapshot(db: &WalletDb) -> Result<BTreeMap<String, Vec<String>>, rusqlite::Error> {
    const TABLES: &[&str] = &[
        "schema_version",
        "keys",
        "addresses",
        "address_book",
        "transactions",
        "utxos",
        "settings",
        "vault",
    ];
    let mut out = BTreeMap::new();
    for table in TABLES {
        let sql = format!("SELECT * FROM {table} ORDER BY 1, 2");
        let mut stmt = db.conn().prepare(&sql)?;
        let n = stmt.column_names().len();
        let rows = stmt.query_map([], |row| {
            let mut cell = Vec::with_capacity(n);
            for i in 0..n {
                let v: Value = row.get(i)?;
                match v {
                    Value::Null => cell.push("<null>".to_string()),
                    Value::Integer(v) => cell.push(v.to_string()),
                    Value::Real(v) => cell.push(format!("{v:?}")),
                    Value::Text(v) => cell.push(v),
                    Value::Blob(b) => cell.push(format!("{}:{}", b.len(), hex(&b))),
                }
            }
            Ok(cell.join("\u{1f}"))
        })?;
        let mut vec = Vec::new();
        for r in rows {
            vec.push(r?);
        }
        out.insert(table.to_string(), vec);
    }
    Ok(out)
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

#[test]
fn backup_restore_round_trip_is_row_identical() {
    let dir = testing::temp_dir("bak");
    let db_path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&db_path).unwrap();
    populate(&db).unwrap();

    let backup_path = dir.join("wallet-backup.rtbak");
    let payload_len = backup::backup(&db, &backup_path).unwrap();
    assert_eq!(
        payload_len,
        std::fs::metadata(&db_path).unwrap().len() as usize
    );

    // Sanity: the envelope is self-describing (magic + version visible).
    let bytes = std::fs::read(&backup_path).unwrap();
    assert_eq!(&bytes[0..8], backup::MAGIC);
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    assert_eq!(version, backup::FORMAT_VERSION);

    let restored_path = dir.join("restored.sqlite");
    backup::restore(&backup_path, &restored_path).unwrap();
    let restored = WalletDb::open(&restored_path).unwrap();

    let original = row_snapshot(&db).unwrap();
    let snapshot = row_snapshot(&restored).unwrap();
    assert_eq!(
        original, snapshot,
        "backup→restore must be byte-identical at the row level"
    );

    // The restored wallet still unlocks and carries the same secrets.
    let loaded = restored.load_vault(PASSWORD).unwrap();
    assert_eq!(loaded.mnemonic().len(), 150);
    assert_eq!(loaded.imported_wifs().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verify_passes_on_honest_backup_and_fails_on_tampered() {
    let dir = testing::temp_dir("tamper");
    let db_path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&db_path).unwrap();
    populate(&db).unwrap();

    let backup_path = dir.join("wallet-backup.rtbak");
    backup::backup(&db, &backup_path).unwrap();
    backup::verify(&backup_path).unwrap();

    // Flip one byte inside the payload region (after the 20-byte header).
    let mut bytes = std::fs::read(&backup_path).unwrap();
    bytes[backup::HEADER_LEN + 1] ^= 0xff;
    let tampered_path = dir.join("tampered.rtbak");
    std::fs::write(&tampered_path, &bytes).unwrap();

    let err = backup::verify(&tampered_path).unwrap_err();
    match &err {
        StoreError::Backup(BackupError::ChecksumMismatch) => {}
        other => panic!("expected ChecksumMismatch, got {other:?}"),
    }
    // Restore must refuse the tampered file and leave no target behind.
    let target = dir.join("never-written.sqlite");
    let err = backup::restore(&tampered_path, &target).unwrap_err();
    match &err {
        StoreError::Backup(BackupError::ChecksumMismatch) => {}
        other => panic!("restore expected ChecksumMismatch, got {other:?}"),
    }
    assert!(
        !target.exists(),
        "restore must not write on checksum failure"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_backup_file_rejected_by_magic() {
    let dir = testing::temp_dir("magic");
    let path = dir.join("not-a-backup.rtbak");
    // Long enough to pass the size floor (header + checksum = 52 bytes),
    // so the magic check is what rejects it.
    std::fs::write(&path, vec![0x58_u8; 64]).unwrap();
    let err = backup::verify(&path).unwrap_err();
    match &err {
        StoreError::Backup(BackupError::BadMagic) => {}
        other => panic!("expected BadMagic, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
