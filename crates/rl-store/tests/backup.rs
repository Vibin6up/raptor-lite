//! Backup tests (PLAN §6.2, ADR-0005): backup→restore round-trip is
//! byte-identical at the row level; the version 2 envelope is authenticated
//! with the password before anything in it is used (P6-X02, finding 201): a
//! byte changed anywhere, a wrong password and a version 1 file are refused
//! before any restore.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, types::Value};

use rl_store::backup;
use rl_store::testing;
use rl_store::vault::KdfParams;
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
    let payload_len = backup::backup(&db, &backup_path, PASSWORD).unwrap();
    assert!(payload_len > 0);

    // Sanity: the envelope is self-describing (magic + version visible).
    let bytes = std::fs::read(&backup_path).unwrap();
    assert_eq!(&bytes[0..8], backup::MAGIC);
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    assert_eq!(version, backup::FORMAT_VERSION);

    let restored_path = dir.join("restored.sqlite");
    backup::restore(&backup_path, &restored_path, PASSWORD).unwrap();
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
    backup::backup(&db, &backup_path, PASSWORD).unwrap();
    backup::verify(&backup_path, PASSWORD).unwrap();

    // Flip one byte inside the payload region (after the header).
    let mut bytes = std::fs::read(&backup_path).unwrap();
    bytes[backup::HEADER_LEN + 1] ^= 0xff;
    let tampered_path = dir.join("tampered.rtbak");
    std::fs::write(&tampered_path, &bytes).unwrap();

    let err = backup::verify(&tampered_path, PASSWORD).unwrap_err();
    match &err {
        StoreError::Backup(BackupError::Tampered) => {}
        other => panic!("expected Tampered, got {other:?}"),
    }
    // Restore must refuse the tampered file and leave no target behind.
    let target = dir.join("never-written.sqlite");
    let err = backup::restore(&tampered_path, &target, PASSWORD).unwrap_err();
    match &err {
        StoreError::Backup(BackupError::Tampered) => {}
        other => panic!("restore expected Tampered, got {other:?}"),
    }
    assert!(
        !target.exists(),
        "restore must not write when the MAC fails"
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
    let err = backup::verify(&path, PASSWORD).unwrap_err();
    match &err {
        StoreError::Backup(BackupError::BadMagic) => {}
        other => panic!("expected BadMagic, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Craft a minimal version 2 envelope with no payload bytes: the header
/// (magic, version 2, the current KDF cost, a zero salt, a zero password
/// check, the declared payload length) and 32 zero MAC bytes. The length
/// check is the one that must reject these files, before any KDF run.
fn crafted_envelope(declared: u64) -> Vec<u8> {
    let cost = KdfParams::current();
    let mut v = Vec::with_capacity(backup::HEADER_LEN + backup::MAC_LEN);
    v.extend_from_slice(backup::MAGIC);
    v.extend_from_slice(&backup::FORMAT_VERSION.to_le_bytes());
    for n in [cost.m_kib, cost.t, cost.p] {
        v.extend_from_slice(&n.to_le_bytes());
    }
    v.extend_from_slice(&[0_u8; 16 + backup::MAC_LEN]);
    v.extend_from_slice(&declared.to_le_bytes());
    v.extend_from_slice(&[0_u8; backup::MAC_LEN]);
    assert_eq!(v.len(), backup::HEADER_LEN + backup::MAC_LEN);
    v
}

#[test]
fn decode_rejects_oversized_declared_length_with_typed_error() {
    // P2-B1-R F1: the length field is disk-supplied. A crafted `declared` in
    // [u64::MAX - 51, u64::MAX] (version 1 sizes; v2: the last 111 values)
    // overflowed the usize length check in debug
    // builds (panic: attempt to add with overflow) instead of failing closed
    // with the typed error (AGENTS rule 5). Every value in and around the
    // former panic window must return BackupError::Truncated.
    for declared in [
        u64::MAX,       // former panic (debug overflow)
        u64::MAX - 51,  // former panic (debug overflow)
        u64::MAX - 52,  // boundary: typed pre-fix, pinned here
        u64::MAX - 53,  // just below the boundary
        u64::MAX - 111, // the v2 window's edge
        u64::MAX - 112,
        1024, // plainly wrong length
    ] {
        let err = backup::decode(&crafted_envelope(declared), PASSWORD).unwrap_err();
        match &err {
            BackupError::Truncated => {}
            other => panic!("declared={declared}: expected Truncated, got {other:?}"),
        }
    }
}

/// A cheap KDF cost for the envelope tests that run it hundreds of times
/// (the header records the cost, so `decode` follows it).
const CHEAP: KdfParams = KdfParams {
    m_kib: 8,
    t: 1,
    p: 1,
};

fn sample_payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 + 7) as u8).collect()
}

#[test]
fn encode_decode_round_trips_payloads_of_all_lengths() {
    // Every file `encode` emits must decode back to exactly its payload.
    // The envelope has no padding: the encoded length is exactly
    // header + payload + MAC for every n, so odd lengths (e.g. 7) and
    // the 64-byte case round-trip byte-identically.
    for n in 0..=64_usize {
        let payload = sample_payload(n);
        let encoded = backup::encode_with_params(&payload, PASSWORD, &CHEAP).unwrap();
        assert_eq!(
            encoded.len(),
            backup::HEADER_LEN + n + backup::MAC_LEN,
            "envelope must be exactly header + payload + MAC (no padding), n={n}"
        );
        let decoded = backup::decode(&encoded, PASSWORD)
            .unwrap_or_else(|e| panic!("decode failed for n={n}: {e:?}"));
        assert_eq!(decoded, payload.as_slice(), "round-trip mismatch at n={n}");
    }
    // The default cost is the vault's, and a new salt is drawn every time.
    let a = backup::encode(b"image", PASSWORD).unwrap();
    let b = backup::encode(b"image", PASSWORD).unwrap();
    let cost = KdfParams::current();
    assert_eq!(a[12..16], cost.m_kib.to_le_bytes());
    assert_eq!(a[16..20], cost.t.to_le_bytes());
    assert_eq!(a[20..24], cost.p.to_le_bytes());
    assert_ne!(a[24..40], b[24..40], "the salt is new for every backup");
    assert_eq!(backup::decode(&a, PASSWORD).unwrap(), b"image");
}

/// P6-X02 (finding 201): the MAC covers the whole file. One changed bit in
/// ANY byte (magic, version, KDF cost, salt, password check, length,
/// payload, MAC) is refused, and `decode` never hands the payload out.
/// A mutation that skips the MAC comparison fails here (the payload and MAC
/// bytes), one that skips the password check fails at bytes 24..72.
#[test]
fn one_changed_bit_anywhere_in_a_v2_file_is_refused() {
    let payload = sample_payload(300);
    let good = backup::encode_with_params(&payload, PASSWORD, &CHEAP).unwrap();
    assert_eq!(backup::decode(&good, PASSWORD).unwrap(), payload.as_slice());
    let header = backup::HEADER_LEN;
    for at in 0..good.len() {
        for bit in [0x01_u8, 0x80] {
            let mut bad = good.clone();
            bad[at] ^= bit;
            let err = match backup::decode(&bad, PASSWORD) {
                Ok(_) => panic!("byte {at} ^ {bit:#04x}: a changed file was accepted"),
                Err(e) => e,
            };
            let as_expected = match at {
                0..=7 => matches!(err, BackupError::BadMagic),
                8..=11 => matches!(err, BackupError::UnsupportedVersion(_)),
                // The KDF cost: refused by the bounds, or it changes the keys.
                12..=23 => matches!(err, BackupError::KdfParams | BackupError::Authentication),
                // The salt and the password check tag.
                24..=71 => matches!(err, BackupError::Authentication),
                72..=79 => matches!(err, BackupError::Truncated),
                _ => {
                    assert!(at >= header);
                    matches!(err, BackupError::Tampered)
                }
            };
            assert!(as_expected, "byte {at} ^ {bit:#04x}: {err:?}");
        }
    }
    // Cut short or grown by one byte.
    for bad in [good[..good.len() - 1].to_vec(), [&good[..], &[0]].concat()] {
        assert!(matches!(
            backup::decode(&bad, PASSWORD),
            Err(BackupError::Truncated)
        ));
    }
}

/// A wrong password is its own typed error, as is a file that someone
/// without the password sealed again under a password of their own.
#[test]
fn a_wrong_password_and_a_resealed_file_are_refused() {
    let payload = sample_payload(100);
    let good = backup::encode_with_params(&payload, PASSWORD, &CHEAP).unwrap();
    for wrong in [&b"backup-test-passworD"[..], b"", b"backup-test-password "] {
        assert!(matches!(
            backup::decode(&good, wrong),
            Err(BackupError::Authentication)
        ));
    }
    // The attack of finding 201, as far as it can go without the password:
    // edit the image and wrap it again.
    let mut edited = payload.clone();
    edited[10] ^= 0xff;
    let resealed = backup::encode_with_params(&edited, b"the attacker's own", &CHEAP).unwrap();
    assert!(matches!(
        backup::decode(&resealed, PASSWORD),
        Err(BackupError::Authentication)
    ));
    // Or keep the real header (salt, password check) and MAC, and swap the
    // image in between.
    let mut spliced = good.clone();
    spliced[backup::HEADER_LEN..backup::HEADER_LEN + 100].copy_from_slice(&edited);
    assert!(matches!(
        backup::decode(&spliced, PASSWORD),
        Err(BackupError::Tampered)
    ));
}

/// The password goes through the vault's NFC rule: a composed and a
/// decomposed accent are the same password.
#[test]
fn the_backup_password_is_nfc_normalised() {
    let composed = "caf\u{e9}-backup-password".as_bytes();
    let decomposed = "cafe\u{301}-backup-password".as_bytes();
    assert_ne!(composed, decomposed);
    let file = backup::encode_with_params(b"image", decomposed, &CHEAP).unwrap();
    assert_eq!(backup::decode(&file, composed).unwrap(), b"image");
}

/// A version 1 file (magic, version 1, length, payload, an unkeyed SHA-256
/// of the payload), exactly as the first format wrote it.
fn v1_file(payload: &[u8]) -> Vec<u8> {
    use bitcoin::hashes::{Hash, sha256};
    let mut v = Vec::new();
    v.extend_from_slice(backup::MAGIC);
    v.extend_from_slice(&1_u32.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    v.extend_from_slice(payload);
    v.extend_from_slice(&sha256::Hash::hash(payload).to_byte_array());
    v
}

/// P6-X02: a well-formed version 1 file is refused with its own typed
/// error, whatever the password, and restore writes nothing. Reading it
/// would keep the hole: anyone can make a "version 1" file.
#[test]
fn a_version_1_file_is_refused_with_its_own_error() {
    let dir = testing::temp_dir("v1");
    let db_path = dir.join("wallet.sqlite");
    let db = WalletDb::create(&db_path).unwrap();
    populate(&db).unwrap();
    let backup_path = dir.join("wallet-backup.rtbak");
    backup::backup(&db, &backup_path, PASSWORD).unwrap();
    let good = std::fs::read(&backup_path).unwrap();
    let image = backup::decode(&good, PASSWORD).unwrap();

    for old in [v1_file(image), v1_file(b""), v1_file(b"x")[..13].to_vec()] {
        assert!(matches!(
            backup::decode(&old, PASSWORD),
            Err(BackupError::LegacyVersion)
        ));
    }
    let old_path = dir.join("old.rtbak");
    std::fs::write(&old_path, v1_file(image)).unwrap();
    let target = dir.join("never-written.sqlite");
    let err = backup::restore(&old_path, &target, PASSWORD).unwrap_err();
    assert!(
        matches!(err, StoreError::Backup(BackupError::LegacyVersion)),
        "{err:?}"
    );
    assert!(!target.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The read of a picked file is bounded: a folder is an I/O error, and a
/// file over the cap is refused by its size, unread.
#[test]
fn a_picked_file_is_read_bounded() {
    let dir = testing::temp_dir("bounded");
    let err = backup::read_file(&dir).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)), "{err:?}");
    assert!(!err.to_string().contains(&*dir.to_string_lossy()), "{err}");

    // A sparse file one byte over the cap (no disk space is used).
    #[cfg(unix)]
    {
        let big = dir.join("huge.rtbak");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(backup::MAX_FILE_LEN + 1).unwrap();
        drop(f);
        let started = std::time::Instant::now();
        let err = backup::verify(&big, PASSWORD).unwrap_err();
        assert!(
            matches!(err, StoreError::Backup(BackupError::TooLarge)),
            "{err:?}"
        );
        assert!(started.elapsed().as_secs() < 5, "the file was read");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Card C-J2-4: every wallet database connection is opened defensively
/// (`trusted_schema = OFF`, SQLite's defensive mode), on create and on
/// open, before its first statement.
#[test]
fn a_wallet_database_is_opened_defensively() {
    use rusqlite::config::DbConfig;
    let dir = testing::temp_dir("defensive");
    let db_path = dir.join("wallet.sqlite");
    let created = WalletDb::create(&db_path).unwrap();
    populate(&created).unwrap();
    drop(created);
    let plain = rusqlite::Connection::open(&db_path).unwrap();
    assert!(
        !plain
            .db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
            .unwrap(),
        "precondition: SQLite's default is not defensive"
    );
    drop(plain);
    let opened = WalletDb::open(&db_path).unwrap();
    let conn = opened.conn();
    assert!(conn.db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE).unwrap());
    let trusted: i64 = conn
        .query_row("PRAGMA trusted_schema", [], |r| r.get(0))
        .unwrap();
    assert_eq!(trusted, 0);
    // Defensive mode at work: the schema table cannot be written.
    conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
    assert!(
        conn.execute("DELETE FROM sqlite_master WHERE name = 'address_book'", [])
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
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
    backup::backup(&db, &backup_path, PASSWORD).unwrap();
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

    backup::restore(&backup_path, &db_path, PASSWORD).unwrap();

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
    backup::backup(&db, &backup_path, PASSWORD)
        .expect("a reader on another connection must not stop the backup");
    reader.execute_batch("COMMIT").unwrap();

    let restored_path = dir.join("restored.sqlite");
    backup::restore(&backup_path, &restored_path, PASSWORD).unwrap();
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
