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
    for expected in ["txid", "raw", "status", "height", "time"] {
        assert!(
            txs.contains(&expected.to_string()),
            "transactions.{expected} missing"
        );
    }
    let utxos = table_columns(conn, "utxos")?;
    for expected in ["txid", "vout", "address", "amount_sat", "flags"] {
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
        assert_eq!(version, 1, "v0 → v1");
        assert_schema_matches(&conn).unwrap();
    }

    // WalletDb::open on the same file migrates idempotently and sees v1.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 1);
    assert_schema_matches(db.conn()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn double_migration_is_a_noop() {
    let dir = testing::temp_dir("mig2");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let v1 = db.current_version().unwrap();
    assert_eq!(v1, 1);

    // A second migration run applies nothing.
    let v2 = db.migrate().unwrap();
    assert_eq!(v2, 1, "double migration must stay at v1");
    let ledger_rows: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ledger_rows, 1, "no new ledger row on a no-op migration");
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
    assert_eq!(db.current_version().unwrap(), 1);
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
