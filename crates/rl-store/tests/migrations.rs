//! Migration framework tests (mirrors the A2 chain-storage framework):
//! v0 database → forward-migrate → schema matches; double migration no-ops;
//! WAL mode.

use rusqlite::Connection;

use rl_store::WalletDb;
use rl_store::testing;

const TABLES: &[&str] = &[
    "keys",
    "addresses",
    "address_book",
    "transactions",
    "utxos",
    "settings",
    "vault",
];

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    rows.collect()
}

fn assert_schema_matches(conn: &Connection) -> Result<(), rusqlite::Error> {
    for table in TABLES {
        let cols = table_columns(conn, table)?;
        assert!(
            !cols.is_empty(),
            "table `{table}` is missing after migration"
        );
    }
    let keys = table_columns(conn, "keys")?;
    for expected in ["account", "chain", "xpub"] {
        assert!(
            keys.contains(&expected.to_string()),
            "keys.{expected} missing"
        );
    }
    let txs = table_columns(conn, "transactions")?;
    for expected in [
        "txid",
        "raw",
        "status",
        "height",
        "time",
        "relay_peer_count",
        "first_seen",
    ] {
        assert!(
            txs.contains(&expected.to_string()),
            "transactions.{expected} missing"
        );
    }
    let utxos = table_columns(conn, "utxos")?;
    for expected in [
        "txid",
        "vout",
        "address",
        "amount_sat",
        "flags",
        "spent_by_txid",
        "spent_by_vin",
        "is_coinbase",
    ] {
        assert!(
            utxos.contains(&expected.to_string()),
            "utxos.{expected} missing"
        );
    }
    let vault = table_columns(conn, "vault")?;
    for expected in ["nonce", "blob"] {
        assert!(
            vault.contains(&expected.to_string()),
            "vault.{expected} missing"
        );
    }
    let settings = table_columns(conn, "settings")?;
    for expected in ["key", "value"] {
        assert!(
            settings.contains(&expected.to_string()),
            "settings.{expected} missing"
        );
    }
    Ok(())
}

/// A freshly created sqlite file with no tables is a v0 database.
fn create_v0_file(path: &std::path::Path) -> Result<(), rl_store::StoreError> {
    let conn = Connection::open(path)?;
    assert_eq!(rl_store::migrations::current_version(&conn)?, 0);
    drop(conn);
    Ok(())
}

#[test]
fn v0_database_forward_migrates_and_schema_matches() {
    let dir = testing::temp_dir("mig");
    let path = dir.join("wallet.sqlite");

    // Forward-migrate the v0 database.
    create_v0_file(&path).unwrap();
    {
        let conn = Connection::open(&path).unwrap();
        let version = rl_store::migrations::apply(&conn).unwrap();
        assert_eq!(version, 2, "v0 → v2");
        assert_schema_matches(&conn).unwrap();
    }

    // WalletDb::open on the same file migrates idempotently and sees v2.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 2);
    assert_schema_matches(db.conn()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn double_migration_is_a_noop() {
    let dir = testing::temp_dir("mig2");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let v2 = db.current_version().unwrap();
    assert_eq!(v2, 2);

    // A second migration run applies nothing.
    let v3 = db.migrate().unwrap();
    assert_eq!(v3, 2, "double migration must stay at v2");
    let ledger_rows: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ledger_rows, 2, "no new ledger row on a no-op migration");
    let description: String = db
        .conn()
        .query_row("SELECT description FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert!(description.contains("initial wallet schema"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_wallet_db_is_wal_mode_and_migrated() {
    let dir = testing::temp_dir("wal");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let mode: String = db
        .conn()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal", "wallet.sqlite must run in WAL mode");
    assert_eq!(db.current_version().unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opening_missing_file_is_typed_io_error() {
    let dir = testing::temp_dir("missing");
    let err = WalletDb::open(dir.join("nope.sqlite")).unwrap_err();
    match err {
        rl_store::StoreError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("expected Io(NotFound), got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A database that only ever ran schema v1 (as shipped before P3-B1-1)
/// migrates forward to v2 on open, keeping every existing row and
/// backfilling the new columns with sane defaults (P3-B1-1).
#[test]
fn v1_to_v2_migration_keeps_existing_rows() {
    let dir = testing::temp_dir("migv2");
    let path = dir.join("wallet.sqlite");
    let txid = [7u8; 32];

    // Build a v1-only database: apply just the v1 step, record it in the
    // schema ledger the same way `apply` does, and insert one row of each
    // kind the migration touches.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "CREATE TABLE schema_version (
                version     INTEGER NOT NULL PRIMARY KEY,
                description TEXT    NOT NULL,
                applied_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
            )",
            [],
        )
        .unwrap();
        (rl_store::migrations::v1_initial::MIGRATION.up)(&conn).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (1, 'v1')",
            [],
        )
        .unwrap();
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 1);

        let raw = vec![0u8, 1, 2, 3];
        conn.execute(
            "INSERT INTO transactions (txid, raw, status, height, block_hash, time, amount_in_sat, amount_out_sat, fee_sat)
             VALUES (?1, ?2, 'Confirmed', 42, NULL, 1_700_000_000, 5000, 4900, 100)",
            rusqlite::params![txid, raw],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags)
             VALUES (?1, 0, 'Raddress', 4900, 42, 'Confirmed', 0)",
            rusqlite::params![txid],
        )
        .unwrap();
        drop(conn);
    }

    // Opening migrates 1 → 2 and keeps both rows intact.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 2);

    let (status, height, time, relay, first_seen): (String, Option<i64>, i64, i64, i64) = db
        .conn()
        .query_row(
            "SELECT status, height, time, relay_peer_count, first_seen FROM transactions WHERE txid = ?1",
            rusqlite::params![txid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(status, "Confirmed");
    assert_eq!(height, Some(42));
    assert_eq!(time, 1_700_000_000);
    assert_eq!(relay, 1, "pre-v2 rows default to 1 relay peer");
    assert_eq!(first_seen, 1_700_000_000, "first_seen backfills from time");

    let (address, amount, spent_txid, spent_vin, is_coinbase): (
        String,
        i64,
        Option<Vec<u8>>,
        Option<i64>,
        i64,
    ) = db
        .conn()
        .query_row(
            "SELECT address, amount_sat, spent_by_txid, spent_by_vin, is_coinbase FROM utxos WHERE txid = ?1 AND vout = 0",
            rusqlite::params![txid],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(address, "Raddress");
    assert_eq!(amount, 4900);
    assert!(spent_txid.is_none(), "pre-v2 coins are unspent");
    assert!(spent_vin.is_none());
    assert_eq!(is_coinbase, 0);

    let _ = std::fs::remove_dir_all(&dir);
}
