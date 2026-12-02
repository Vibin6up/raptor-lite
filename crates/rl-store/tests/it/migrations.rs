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
    "asset_meta",
    "second_factor",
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
    // P6-X157 (v12): the imported keys' pubkeys.
    let addresses = table_columns(conn, "addresses")?;
    assert!(
        addresses.contains(&"pubkey".to_string()),
        "addresses.pubkey missing"
    );
    let txs = table_columns(conn, "transactions")?;
    for expected in [
        "txid",
        "raw",
        "status",
        "height",
        "time",
        "relay_peer_count",
        "first_seen",
        "is_own",
        "instant_locked",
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
        "asset_id",
        "asset_amount",
        "asset_unique_id",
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
    let asset_meta = table_columns(conn, "asset_meta")?;
    for expected in [
        "asset_id",
        "name",
        "decimals",
        "is_unique",
        "reference_hash",
        "source",
        "fetched_at",
    ] {
        assert!(
            asset_meta.contains(&expected.to_string()),
            "asset_meta.{expected} missing"
        );
    }
    let second_factor = table_columns(conn, "second_factor")?;
    for expected in [
        "id",
        "enabled",
        "reset_kind",
        "failed",
        "wait_until",
        "last_step",
    ] {
        assert!(
            second_factor.contains(&expected.to_string()),
            "second_factor.{expected} missing"
        );
    }
    let book = table_columns(conn, "address_book")?;
    for expected in ["address", "label", "kind"] {
        assert!(
            book.contains(&expected.to_string()),
            "address_book.{expected} missing"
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

/// P6-X127: a wallet database made by a newer Raptor Lite (its schema version
/// is past the newest migration this build knows) is refused on `open`,
/// before anything is written to it — forward migrations cannot downgrade.
/// The main file's bytes are unchanged; only SQLite's own `-wal`/`-shm` side
/// files may appear while the file is opened for the read.
#[test]
fn newer_wallet_database_is_refused_before_anything_is_written() {
    let dir = testing::temp_dir("x127-newer");
    let path = dir.join("wallet.sqlite");

    // A real wallet db (WAL mode, migrated to the newest version)…
    drop(WalletDb::create(&path).expect("create"));
    // …bumped past it: a schema_version row newer than this build.
    {
        let conn = Connection::open(&path).expect("raw open");
        let newer = rl_store::migrations::latest_version() + 1;
        conn.execute(
            "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
            rusqlite::params![newer, "made by a newer Raptor Lite"],
        )
        .expect("bump the schema version past this build");
    }
    let before = std::fs::read(&path).expect("read the main file before");

    let err = WalletDb::open(&path).expect_err("a newer wallet is refused");
    assert!(
        matches!(err, rl_store::StoreError::NewerWallet),
        "expected NewerWallet, got: {err}"
    );
    assert_eq!(
        err.to_string(),
        "This wallet was made by a newer version of Raptor Lite. Update the app to open it."
    );

    // The refused open wrote nothing to the main file.
    assert_eq!(
        before,
        std::fs::read(&path).expect("read the main file after"),
        "the refused open must not change the main file's bytes"
    );
    let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(version, 12, "v0 → v12");
        assert_schema_matches(&conn).unwrap();
    }

    // WalletDb::open on the same file migrates idempotently and sees v12.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    assert_schema_matches(db.conn()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn double_migration_is_a_noop() {
    let dir = testing::temp_dir("mig2");
    let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
    let latest = db.current_version().unwrap();
    assert_eq!(latest, 12);

    // A second migration run applies nothing.
    let again = db.migrate().unwrap();
    assert_eq!(again, 12, "double migration must stay at v12");
    let ledger_rows: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ledger_rows, 12, "no new ledger row on a no-op migration");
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
    assert_eq!(db.current_version().unwrap(), 12);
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
/// migrates forward to v12 on open, keeping every existing row and
/// backfilling the new columns with sane defaults (P3-B1-1, P4-B2-1,
/// P4-A3, P6-A2f, P6-BOOK-1).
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
            "INSERT INTO utxos (txid, vout, address, amount_sat, height, status, flags, asset_id)
             VALUES (?1, 0, 'Raddress', 0, 42, 'Confirmed', 4, 'deadbeef')",
            rusqlite::params![txid],
        )
        .unwrap();
        drop(conn);
    }

    // Opening migrates 1 → 12 and keeps both rows intact.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);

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

    #[derive(Debug, PartialEq)]
    struct UtxoRow {
        address: String,
        amount: i64,
        spent_txid: Option<Vec<u8>>,
        spent_vin: Option<i64>,
        is_coinbase: i64,
        asset_amount: Option<i64>,
        asset_unique_id: Option<i64>,
    }
    let row = db
        .conn()
        .query_row(
            "SELECT address, amount_sat, spent_by_txid, spent_by_vin, is_coinbase, asset_amount, asset_unique_id FROM utxos WHERE txid = ?1 AND vout = 0",
            rusqlite::params![txid],
            |r| {
                Ok(UtxoRow {
                    address: r.get(0)?,
                    amount: r.get(1)?,
                    spent_txid: r.get(2)?,
                    spent_vin: r.get(3)?,
                    is_coinbase: r.get(4)?,
                    asset_amount: r.get(5)?,
                    asset_unique_id: r.get(6)?,
                })
            },
        )
        .unwrap();
    assert_eq!(row.address, "Raddress");
    assert_eq!(row.amount, 0);
    assert!(row.spent_txid.is_none(), "pre-v2 coins are unspent");
    assert!(row.spent_vin.is_none());
    assert_eq!(row.is_coinbase, 0);
    assert!(
        row.asset_amount.is_none(),
        "pre-v3 asset rows back-fill via the ledger"
    );
    assert!(row.asset_unique_id.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

/// A database that only ever ran schema v4 (every wallet before P6-A2f)
/// opens, gains the confirmed-txid index, keeps its rows, and the index
/// actually serves the enumeration (EXPLAIN QUERY PLAN).
#[test]
fn v4_database_opens_and_gains_the_confirmed_index() {
    let dir = testing::temp_dir("migv5");
    let path = dir.join("wallet.sqlite");
    let confirmed = [9u8; 32];
    let final_tx = [10u8; 32];
    let pending = [11u8; 32];

    // Build a v4-only database: the v1..v4 steps recorded in the schema
    // ledger the same way `apply` does, plus one row per status the index
    // cares about (and two it must ignore).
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
        for m in [
            rl_store::migrations::v1_initial::MIGRATION,
            rl_store::migrations::v2_ledger::MIGRATION,
            rl_store::migrations::v3_assets::MIGRATION,
            rl_store::migrations::v4_asset_meta::MIGRATION,
        ] {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 4);

        let insert = |txid: &[u8; 32], status: &str, height: Option<i64>| {
            let sql = if height.is_some() {
                "INSERT INTO transactions (txid, raw, status, height, time) \
                 VALUES (?1, NULL, ?2, ?3, 1_700_000_000)"
            } else {
                "INSERT INTO transactions (txid, raw, status, height, time) \
                 VALUES (?1, NULL, ?2, NULL, 1_700_000_000)"
            };
            match height {
                Some(h) => conn
                    .execute(sql, rusqlite::params![txid, status, h])
                    .unwrap(),
                None => conn.execute(sql, rusqlite::params![txid, status]).unwrap(),
            }
        };
        insert(&confirmed, "Confirmed", Some(10));
        insert(&final_tx, "Final", Some(11));
        insert(&pending, "Pending", None);
        drop(conn);
    }

    // Opening migrates 4 → … → 12, keeps every row, and creates the index.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    let rows: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM transactions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 3);
    let index: String = db
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'index' AND name = 'idx_transactions_confirmed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(index.contains("WHERE status = 'Confirmed'"), "{index}");

    // The enumeration rides the partial index (not a table scan), and the
    // index holds exactly the one Confirmed row.
    let mut plan_stmt = db
        .conn()
        .prepare(
            "EXPLAIN QUERY PLAN SELECT txid FROM transactions \
             WHERE status = 'Confirmed' ORDER BY txid",
        )
        .unwrap();
    let plan: String = plan_stmt
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(plan.contains("idx_transactions_confirmed"), "plan: {plan}");
    let mut stmt = db
        .conn()
        .prepare("SELECT txid FROM transactions WHERE status = 'Confirmed' ORDER BY txid")
        .unwrap();
    let enumerated = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(enumerated, vec![confirmed.to_vec()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A database that only ever ran schema v5 (every wallet before
/// P6-BOOK-1) opens, gains the `kind` column, and its mixed address book
/// splits by ownership: a row whose address has an `addresses` row
/// becomes `own`, the rest stay `contact` — labels untouched, so history
/// keeps resolving through both halves (P6-BOOK-1).
#[test]
fn v5_database_backfills_the_book_kind_by_ownership() {
    let dir = testing::temp_dir("migv6");
    let path = dir.join("wallet.sqlite");

    // Build a v5-only database: the v1..v5 steps recorded in the schema
    // ledger the same way `apply` does, plus one of the wallet's own
    // addresses and a mixed book (one own label, two contact labels).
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
        for m in [
            rl_store::migrations::v1_initial::MIGRATION,
            rl_store::migrations::v2_ledger::MIGRATION,
            rl_store::migrations::v3_assets::MIGRATION,
            rl_store::migrations::v4_asset_meta::MIGRATION,
            rl_store::migrations::v5_tx_status::MIGRATION,
        ] {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 5);

        conn.execute(
            "INSERT INTO addresses (account, chain, derivation_index, address) \
             VALUES (0, 0, 0, 'RMyOldAddr')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO address_book (address, label) VALUES ('RMyOldAddr', 'OldKey')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO address_book (address, label) VALUES ('RForeignPayee', 'Rent')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO address_book (address, label) VALUES ('ROtherPayee', 'Groceries')",
            [],
        )
        .unwrap();
        drop(conn);
    }

    // Opening migrates 5 → 6 → 7 → 8 and splits the book by ownership, leaving
    // every label untouched.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    let read = |a: &str| {
        db.conn()
            .query_row(
                "SELECT label, kind FROM address_book WHERE address = ?1",
                rusqlite::params![a],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(
        read("RMyOldAddr"),
        ("OldKey".to_string(), "own".to_string()),
        "an owned address backfills to own"
    );
    assert_eq!(
        read("RForeignPayee"),
        ("Rent".to_string(), "contact".to_string()),
        "a foreign address stays a contact"
    );
    assert_eq!(
        read("ROtherPayee"),
        ("Groceries".to_string(), "contact".to_string()),
        "a second foreign address stays a contact"
    );
    let kinds: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM address_book WHERE kind = 'own'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kinds, 1, "exactly the owned row splits off");

    // The CHECK keeps the column to its two kinds.
    let err = db
        .conn()
        .execute("UPDATE address_book SET kind = 'bogus'", [])
        .unwrap_err();
    assert!(err.to_string().contains("CHECK"), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-W7: a database that last ran schema v6 opens, gains `is_own`,
/// and the marker is backfilled with the LEGACY heuristic the old
/// startup reload used — a `Pending` row with `relay_peer_count < 2`
/// can only be an own broadcast (a foreign row reaches `Pending` only
/// with ≥ 2 relayers). A row already grown to ≥ 2 stays unmarked:
/// exactly the rows the old reload already missed, so an upgraded
/// wallet never loses coverage it had; from the upgrade on, every new
/// `OwnBroadcast` is marked at write time.
#[test]
fn v6_database_backfills_is_own_by_the_legacy_heuristic() {
    let dir = testing::temp_dir("migv7");
    let path = dir.join("wallet.sqlite");

    // Build a v6-only database (the v1..v6 steps recorded in the
    // schema ledger the same way `apply` does) plus one row per case
    // the heuristic distinguishes.
    let own_pending = [21u8; 32];
    let re_relayed = [22u8; 32];
    let foreign = [23u8; 32];
    let confirmed = [24u8; 32];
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
        for m in [
            rl_store::migrations::v1_initial::MIGRATION,
            rl_store::migrations::v2_ledger::MIGRATION,
            rl_store::migrations::v3_assets::MIGRATION,
            rl_store::migrations::v4_asset_meta::MIGRATION,
            rl_store::migrations::v5_tx_status::MIGRATION,
            rl_store::migrations::v6_address_book_kind::MIGRATION,
        ] {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 6);

        let insert = |txid: &[u8; 32], status: &str, relay: i64| {
            conn.execute(
                "INSERT INTO transactions (txid, raw, status, height, time, relay_peer_count)                  VALUES (?1, ?2, ?3, NULL, 1_700_000_000, ?4)",
                rusqlite::params![txid, vec![0u8, 1, 2], status, relay],
            )
            .unwrap()
        };
        insert(&own_pending, "Pending", 0);
        insert(&re_relayed, "Pending", 2);
        insert(&foreign, "Pending", 2);
        insert(&confirmed, "Confirmed", 0);
        drop(conn);
    }

    // Opening migrates 6 → 7 → 8 and marks only the own-shaped row.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    let is_own = |txid: &[u8; 32]| {
        db.conn()
            .query_row(
                "SELECT is_own FROM transactions WHERE txid = ?1",
                rusqlite::params![txid],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(
        is_own(&own_pending),
        1,
        "a Pending row under two relayers is an own broadcast"
    );
    assert_eq!(
        is_own(&re_relayed),
        0,
        "a row already grown to two relayers stays unmarked (the old reload missed it too)"
    );
    assert_eq!(is_own(&foreign), 0, "a foreign row is never marked");
    assert_eq!(is_own(&confirmed), 0, "a mined row is not pending");

    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-BADGE-1: a database that last ran schema v7 opens, gains
/// `instant_locked`, and the flag is backfilled from the row's status —
/// a row still at `Instant` was locked (1); every other row (the locked
/// rows that already mined pre-upgrade are `Confirmed`/`Final`) stays 0
/// and keeps today's wording. A re-run of the step is a no-op: the
/// pragma guard skips the `ALTER TABLE`, and the backfill re-sets only
/// what it already set.
#[test]
fn v7_database_backfills_instant_locked() {
    let dir = testing::temp_dir("migv8");
    let path = dir.join("wallet.sqlite");

    // Build a v7-only database (the v1..v7 steps recorded in the schema
    // ledger the same way `apply` does) plus one row per status the
    // backfill must distinguish.
    let instant = [31u8; 32];
    let confirmed = [32u8; 32];
    let final_row = [33u8; 32];
    let pending = [34u8; 32];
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
        for m in [
            rl_store::migrations::v1_initial::MIGRATION,
            rl_store::migrations::v2_ledger::MIGRATION,
            rl_store::migrations::v3_assets::MIGRATION,
            rl_store::migrations::v4_asset_meta::MIGRATION,
            rl_store::migrations::v5_tx_status::MIGRATION,
            rl_store::migrations::v6_address_book_kind::MIGRATION,
            rl_store::migrations::v7_tx_is_own::MIGRATION,
        ] {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 7);

        let insert = |txid: &[u8; 32], status: &str, height: i64| {
            conn.execute(
                "INSERT INTO transactions (txid, raw, status, height, time, relay_peer_count)
                 VALUES (?1, ?2, ?3, ?4, 1_700_000_000, 0)",
                rusqlite::params![txid, vec![0u8, 1, 2], status, height],
            )
            .unwrap()
        };
        insert(&instant, "Instant", 0);
        insert(&confirmed, "Confirmed", 42);
        insert(&final_row, "Final", 100);
        insert(&pending, "Pending", 0);
        drop(conn);
    }

    // Opening migrates 7 → 8 and marks only the still-Instant row.
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    let instant_locked = |txid: &[u8; 32]| {
        db.conn()
            .query_row(
                "SELECT instant_locked FROM transactions WHERE txid = ?1",
                rusqlite::params![txid],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(
        instant_locked(&instant),
        1,
        "a still-Instant row was locked"
    );
    assert_eq!(
        instant_locked(&confirmed),
        0,
        "a mined row that locked pre-upgrade keeps today's wording"
    );
    assert_eq!(instant_locked(&final_row), 0, "same for a Final row");
    assert_eq!(instant_locked(&pending), 0, "a never-locked row stays 0");

    // Re-running the step is a no-op: the version holds, the ledger grows
    // nothing, and the backfill re-sets only what it already set.
    let again = db.migrate().unwrap();
    assert_eq!(again, 12, "re-run stays at v12");
    let ledger_rows: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ledger_rows, 12, "no new ledger row on a re-run");
    assert_eq!(instant_locked(&instant), 1);
    assert_eq!(instant_locked(&pending), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V16b: a database that last ran schema v8 (every wallet before
/// two-step unlock) opens at v9. It gains the `second_factor` table with
/// its one default row (two-step unlock off, no strikes), and the vault
/// row is byte-identical: the migration touches no secret.
#[test]
fn v8_database_gains_the_second_factor_row_and_keeps_the_vault() {
    let dir = testing::temp_dir("migv9");
    let path = dir.join("wallet.sqlite");
    let nonce = [3u8; 24];
    let blob = vec![9u8; 80];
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
        for m in [
            rl_store::migrations::v1_initial::MIGRATION,
            rl_store::migrations::v2_ledger::MIGRATION,
            rl_store::migrations::v3_assets::MIGRATION,
            rl_store::migrations::v4_asset_meta::MIGRATION,
            rl_store::migrations::v5_tx_status::MIGRATION,
            rl_store::migrations::v6_address_book_kind::MIGRATION,
            rl_store::migrations::v7_tx_is_own::MIGRATION,
            rl_store::migrations::v8_tx_instant_locked::MIGRATION,
        ] {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 8);
        assert!(
            table_columns(&conn, "second_factor").unwrap().is_empty(),
            "a v8 file has no second_factor table"
        );
        conn.execute(
            "INSERT INTO vault (id, nonce, blob) VALUES (1, ?1, ?2)",
            rusqlite::params![nonce, blob],
        )
        .unwrap();
    }

    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    assert_schema_matches(db.conn()).unwrap();

    let (rows, enabled, failed, wait_until): (i64, i64, i64, i64) = db
        .conn()
        .query_row(
            "SELECT COUNT(*), SUM(enabled), SUM(failed), SUM(wait_until) FROM second_factor",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((rows, enabled, failed, wait_until), (1, 0, 0, 0));
    let (kind, step): (Option<String>, Option<i64>) = db
        .conn()
        .query_row(
            "SELECT reset_kind, last_step FROM second_factor WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((kind, step), (None, None));
    // Exactly one row: a second is refused, and so is an unknown hint.
    assert!(
        db.conn()
            .execute("INSERT INTO second_factor (id) VALUES (2)", [])
            .is_err()
    );
    assert!(
        db.conn()
            .execute("UPDATE second_factor SET reset_kind = 'bogus'", [])
            .is_err()
    );

    let (n2, b2): (Vec<u8>, Vec<u8>) = db
        .conn()
        .query_row("SELECT nonce, blob FROM vault WHERE id = 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(n2, nonce.to_vec());
    assert_eq!(b2, blob, "the migration must not touch the vault row");
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V41c (finding 069 item 6): the v10 partial indexes.
const V10_INDEXES: &[&str] = &[
    "idx_transactions_unfinal",
    "idx_utxos_unspent",
    "idx_utxos_coinbase_height",
    "idx_utxos_immature",
];

fn index_names(conn: &Connection) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name")?;
    stmt.query_map([], |r| r.get::<_, String>(0))?.collect()
}

#[test]
fn v10_indexes_apply_on_a_fresh_db_and_on_a_v9_copy() {
    let dir = testing::temp_dir("v10");

    // A fresh database gets every index.
    let db = WalletDb::create(dir.join("fresh.sqlite")).unwrap();
    assert_eq!(db.current_version().unwrap(), 12);
    let names = index_names(db.conn()).unwrap();
    for ix in V10_INDEXES {
        assert!(names.iter().any(|n| n == ix), "fresh db lacks {ix}");
    }
    drop(db);

    // A v9 file with rows, built step by step like an older install.
    let path = dir.join("v9.sqlite");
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
        for m in rl_store::migrations::MIGRATIONS.iter().take(9) {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(rl_store::migrations::current_version(&conn).unwrap(), 9);
        let names = index_names(&conn).unwrap();
        for ix in V10_INDEXES {
            assert!(!names.iter().any(|n| n == ix), "a v9 file has no {ix}");
        }
        let txid = vec![0x11u8; 32];
        conn.execute(
            "INSERT INTO transactions (txid, status, height, time) VALUES (?1, 'Confirmed', 7, 1)",
            rusqlite::params![txid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO utxos (txid, vout, address, amount_sat, height, spent_by_txid, spent_by_vin)
             VALUES (?1, 0, 'a', 5, 7, NULL, NULL), (?1, 1, 'b', 6, 7, ?2, 0)",
            rusqlite::params![txid, vec![0x22u8; 32]],
        )
        .unwrap();
    }
    let db = WalletDb::open(&path).unwrap();
    assert_eq!(db.current_version().unwrap(), 12, "v9 → v12");
    assert_schema_matches(db.conn()).unwrap();
    let names = index_names(db.conn()).unwrap();
    for ix in V10_INDEXES {
        assert!(names.iter().any(|n| n == ix), "migrated db lacks {ix}");
    }
    let (txs, coins, unspent): (i64, i64, i64) = db
        .conn()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM transactions), COUNT(*), SUM(spent_by_txid IS NULL) FROM utxos",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (txs, coins, unspent),
        (1, 2, 1),
        "rows survive the migration"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X152: the v11 indexes and their columns.
const V11_INDEXES: &[(&str, &[Option<&str>])] = &[
    ("idx_transactions_time", &[Some("time"), Some("txid")]),
    ("idx_transactions_type", &[None, Some("txid")]),
    ("idx_transactions_asset", &[None, Some("txid")]),
    ("idx_transactions_unmined", &[Some("txid"), Some("status")]),
    ("idx_transactions_unfinal", &[Some("txid"), Some("status")]),
    (
        "idx_utxos_unspent",
        &[Some("txid"), Some("vout"), Some("spent_by_txid")],
    ),
    (
        "idx_utxos_spent_by",
        &[Some("spent_by_txid"), Some("txid"), Some("vout")],
    ),
    ("idx_utxos_asset", &[Some("txid")]),
    ("idx_utxos_future", &[Some("txid"), Some("vout")]),
];

#[test]
fn v11_indexes_apply_on_a_fresh_db_and_on_a_v10_copy() {
    let dir = testing::temp_dir("v11");
    let columns = |conn: &Connection, ix: &str| -> Vec<Option<String>> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
            .unwrap();
        stmt.query_map([ix], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let check = |db: &WalletDb| {
        assert_eq!(db.current_version().unwrap(), 12);
        for (ix, want) in V11_INDEXES {
            let want: Vec<Option<String>> = want.iter().map(|c| c.map(str::to_owned)).collect();
            assert_eq!(columns(db.conn(), ix), want, "{ix}");
        }
    };
    let db = WalletDb::create(dir.join("fresh.sqlite")).unwrap();
    check(&db);
    drop(db);

    // A v10 file with rows: they survive, and the old indexes are replaced.
    let path = dir.join("v10.sqlite");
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
        for m in rl_store::migrations::MIGRATIONS.iter().take(10) {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.description],
            )
            .unwrap();
        }
        assert_eq!(
            columns(&conn, "idx_transactions_time"),
            [Some("time".to_owned())]
        );
        for (k, raw) in [vec![3u8, 0, 7, 0, 1], vec![2, 0, 0, 0, 1]]
            .iter()
            .enumerate()
        {
            conn.execute(
                "INSERT INTO transactions (txid, raw, status, height, time)
                 VALUES (?1, ?2, 'Confirmed', 7, ?3)",
                rusqlite::params![vec![k as u8; 32], raw, 100 + k as i64],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO utxos (txid, vout, address, amount_sat, height, spent_by_txid, spent_by_vin)
             VALUES (?1, 0, 'a', 5, 7, NULL, NULL), (?1, 1, 'b', 6, 7, ?2, 0)",
            rusqlite::params![vec![0u8; 32], vec![1u8; 32]],
        )
        .unwrap();
    }
    let db = WalletDb::open(&path).unwrap();
    check(&db);
    assert_schema_matches(db.conn()).unwrap();
    let (futures, spent, unspent): (i64, i64, i64) = db
        .conn()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM transactions WHERE substr(raw, 3, 2) = x'0700'),
                    (SELECT COUNT(*) FROM utxos WHERE spent_by_txid = ?1),
                    (SELECT COUNT(*) FROM utxos WHERE spent_by_txid IS NULL)",
            [vec![1u8; 32]],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((futures, spent, unspent), (1, 1, 1));
    // A bigger page cache than SQLite's 2 MB (a large wallet's coin table).
    let kib: i64 = db
        .conn()
        .query_row("PRAGMA cache_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kib, -64 * 1024);
    let _ = std::fs::remove_dir_all(&dir);
}
