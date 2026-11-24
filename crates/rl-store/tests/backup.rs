//! Backup tests (PLAN §6.2): backup→restore round-trip is byte-identical at
//! the row level; a tampered backup file is rejected by the checksum before
//! any restore.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, types::Value};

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
    assert!(payload_len > 0);

    // Sanity: the envelope is self-describing (magic + version visible).
    let bytes = std::fs::read(&backup_path).unwrap();
    assert_eq!(&bytes[0..8], backup::MAGIC);
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    assert_eq!(version, backup::FORMAT_VERSION);

    let restored_path = dir.join("restored.sqlite");
    backup::restore(&backup_path, &restored_path).unwrap();
    // The payload is the database image restore writes back.
    assert_eq!(
        std::fs::metadata(&restored_path).unwrap().len() as usize,
        payload_len
    );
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

/// Craft a minimal 52-byte envelope: magic + format version 1 + declared
/// payload length + 32 zero checksum bytes. The length check is the one that
/// must reject these files, so the checksum bytes are never reached.
fn crafted_envelope(declared: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(backup::HEADER_LEN + backup::CHECKSUM_LEN);
    v.extend_from_slice(backup::MAGIC);
    v.extend_from_slice(&backup::FORMAT_VERSION.to_le_bytes());
    v.extend_from_slice(&declared.to_le_bytes());
    v.extend_from_slice(&[0_u8; backup::CHECKSUM_LEN]);
    v
}

#[test]
fn decode_rejects_oversized_declared_length_with_typed_error() {
    // P2-B1-R F1: the length field is disk-supplied. A crafted `declared` in
    // [u64::MAX - 51, u64::MAX] overflowed the usize length check in debug
    // builds (panic: attempt to add with overflow) instead of failing closed
    // with the typed error (AGENTS rule 5). Every value in and around the
    // former panic window must return BackupError::Truncated.
    for declared in [
        u64::MAX,      // former panic (debug overflow)
        u64::MAX - 51, // former panic (debug overflow)
        u64::MAX - 52, // boundary: typed pre-fix, pinned here
        u64::MAX - 53, // just below the boundary
        1024,          // plainly wrong length
    ] {
        let err = backup::decode(&crafted_envelope(declared)).unwrap_err();
        match &err {
            BackupError::Truncated => {}
            other => panic!("declared={declared}: expected Truncated, got {other:?}"),
        }
    }
}

#[test]
fn encode_decode_round_trips_payloads_of_all_lengths() {
    // Every file `encode` emits must decode back to exactly its payload.
    // The envelope has no padding: the encoded length is exactly
    // header + payload + checksum for every n, so odd lengths (e.g. 7) and
    // the 64-byte case round-trip byte-identically.
    for n in 0..=64_usize {
        let payload: Vec<u8> = (0..n).map(|i| (i * 31 + 7) as u8).collect();
        let encoded = backup::encode(&payload);
        assert_eq!(
            encoded.len(),
            backup::HEADER_LEN + n + backup::CHECKSUM_LEN,
            "envelope must be exactly header + payload + checksum (no padding), n={n}"
        );
        let decoded =
            backup::decode(&encoded).unwrap_or_else(|e| panic!("decode failed for n={n}: {e:?}"));
        assert_eq!(decoded, payload.as_slice(), "round-trip mismatch at n={n}");
    }
}

/// Child half of the stale-WAL test: the parent spawns this same test
/// binary filtered to exactly this test, with `P3_H12_STALE_WAL_TARGET` set.
/// It opens the target, commits one more row into the WAL and then forgets
/// the handle — like a crash. `mem::forget` skips the drop glue, so SQLite
/// never runs its close-time checkpoint-and-delete; the kernel closes the
/// open file descriptor at process exit without WAL recovery, leaving the
/// sidecars on disk with the post-backup row and no connection open.
#[test]
fn stale_wal_writer_child() {
    let Some(dir_str) = std::env::var_os("P3_H12_STALE_WAL_TARGET") else {
        return; // not spawned as the child — nothing to do in a plain run
    };
    let dir = std::path::PathBuf::from(dir_str);
    let db = WalletDb::open(dir.join("wallet.sqlite")).unwrap();
    db.settings_set("late_row", "post-backup").unwrap();
    // Committed to the WAL. Leak the handle instead of dropping it: no
    // close-time checkpoint, the sidecars remain (crash simulation).
    std::mem::forget(db);
}

#[test]
fn restore_over_a_target_with_stale_wal_gives_the_backups_rows_only() {
    // Fable F5: SQLite replays an un-checkpointed WAL onto whatever image
    // sits under it on the next open. Restore must remove the target's
    // `-wal`/`-shm` sidecars BEFORE writing, or post-backup rows would leak
    // back into the restored wallet (or corrupt the restored image).
    let dir = testing::temp_dir("stalewal");
    let db_path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&db_path).unwrap();
    populate(&db).unwrap();

    let backup_path = dir.join("wallet-backup.rtbak");
    backup::backup(&db, &backup_path).unwrap();
    let before = row_snapshot(&db).unwrap();
    drop(db);

    // Crash simulation: the child commits one row into the WAL and dies
    // with it on disk (see stale_wal_writer_child). No connection to the
    // target stays open — restore runs against a dead writer, as in a
    // recovery flow.
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stale_wal_writer_child"])
        .env("P3_H12_STALE_WAL_TARGET", dir.as_os_str())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "the crash-simulation child must run cleanly"
    );
    assert!(
        db_path.with_extension("sqlite-wal").exists(),
        "precondition: the crashed writer must have left a stale WAL behind"
    );

    backup::restore(&backup_path, &db_path).unwrap();

    // Open the restored target: only the backup's rows, and the WAL replay
    // must not bring the post-backup row back.
    let restored = WalletDb::open(&db_path).unwrap();
    let late: Option<String> = restored
        .conn()
        .query_row(
            "SELECT value FROM settings WHERE key = 'late_row'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(
        late, None,
        "the stale sidecar must be removed before the write — no WAL replay"
    );
    assert_eq!(
        row_snapshot(&restored).unwrap(),
        before,
        "restore must yield exactly the backup's rows and nothing else"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V23-F1: the backup is one consistent snapshot. Core opens more than
/// one connection to the wallet file (the live scanner has its own), so a
/// read transaction on another connection must not stop the backup, and a
/// row another connection has committed only to the WAL must be in it.
#[test]
fn backup_is_a_consistent_snapshot_while_another_connection_reads() {
    let dir = testing::temp_dir("bak-busy");
    let db_path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&db_path).unwrap();
    populate(&db).unwrap();

    // A second connection commits a row that stays in the WAL...
    let writer = WalletDb::open(&db_path).unwrap();
    writer
        .conn()
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    writer.settings_set("p6_v23_f1", "in-wal").unwrap();
    // ...and a third holds a read transaction, as the scanner does, which
    // keeps a full checkpoint from finishing.
    let reader = rusqlite::Connection::open(&db_path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .unwrap();

    let backup_path = dir.join("busy.rtbak");
    backup::backup(&db, &backup_path)
        .expect("a reader on another connection must not stop the backup");
    reader.execute_batch("COMMIT").unwrap();

    let restored_path = dir.join("restored.sqlite");
    backup::restore(&backup_path, &restored_path).unwrap();
    let restored = WalletDb::open(&restored_path).unwrap();
    assert_eq!(
        restored.settings_get("p6_v23_f1").unwrap().as_deref(),
        Some("in-wal")
    );
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("snapshot"))
        .collect();
    assert!(leftovers.is_empty(), "snapshot files left: {leftovers:?}");
    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}
