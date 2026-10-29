//! `chain.sqlite` schema + forward-migration framework.
//!
//! `schema_version` tracks the applied version; migrations apply in
//! ascending order, each inside its own transaction. New versions append to
//! the list — existing databases migrate forward, never rewrite.
//!
//! v1 (this card) creates:
//! - `meta` — key/value store (base height, network, …);
//! - `checkpoints` — the loaded checkpoint table;
//! - `chainlocks` — schema only (P3-A2 fills it);
//! - `sml_snapshots`, `quorums` — schema only (P3-A1);
//! - `sporks` — schema only (P3-A3);
//! - `peers` — schema only (P2-A5-1 implements A1-2's `AddressStore` over it).
//!
//! There is **no `blocks` table**: chain state is a disposable cache
//! (PLAN 467–468) — deleting `chain/` must always be safe.

use rusqlite::Connection;

use crate::store::error::StoreError;

/// Current schema version.
pub const SCHEMA_VERSION: i64 = 1;

/// A single forward migration: from `prev` to `version`.
pub struct Migration {
    /// Schema version this migration produces.
    pub version: i64,
    /// SQL statements, executed inside one transaction.
    pub sql: &'static [&'static str],
}

impl Migration {
    const fn new(version: i64, sql: &'static [&'static str]) -> Self {
        Self { version, sql }
    }
}

/// All migrations, ascending. Append-only: never reorder or rewrite.
pub const MIGRATIONS: &[Migration] = &[Migration::new(
    1,
    &[
        "CREATE TABLE IF NOT EXISTS meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
        "CREATE TABLE IF NOT EXISTS checkpoints (
                height      INTEGER PRIMARY KEY,
                hash        BLOB    NOT NULL,
                nbits       INTEGER NOT NULL,
                time        INTEGER NOT NULL,
                chainwork   BLOB    NOT NULL,
                merkle_root BLOB    NOT NULL
            )",
        "CREATE TABLE IF NOT EXISTS chainlocks (
                block_hash  BLOB    PRIMARY KEY,
                height      INTEGER NOT NULL,
                quorum_hash BLOB    NOT NULL,
                sig         BLOB    NOT NULL,
                received_at INTEGER NOT NULL
            )",
        "CREATE TABLE IF NOT EXISTS sml_snapshots (
                height    INTEGER PRIMARY KEY,
                merkle_root BLOB NOT NULL,
                received_at INTEGER NOT NULL
            )",
        "CREATE TABLE IF NOT EXISTS quorums (
                quorum_hash BLOB    PRIMARY KEY,
                height      INTEGER NOT NULL,
                members     BLOB    NOT NULL,
                sig         BLOB    NOT NULL,
                received_at INTEGER NOT NULL
            )",
        "CREATE TABLE IF NOT EXISTS sporks (
                name  TEXT PRIMARY KEY,
                value INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            )",
        "CREATE TABLE IF NOT EXISTS peers (
                address  TEXT PRIMARY KEY,
                first_seen  INTEGER NOT NULL,
                last_seen   INTEGER NOT NULL,
                last_error  INTEGER,
                extra     TEXT
            )",
    ],
)];

/// Apply the `schema_version` bookkeeping table.
fn ensure_schema_version(conn: &Connection) -> Result<i64, StoreError> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version INTEGER PRIMARY KEY,
            applied_at INTEGER NOT NULL
        )",
        [],
    )
    .map_err(StoreError::Sql)?;
    let current: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .map_err(StoreError::Sql)?;
    Ok(current)
}

/// Apply any pending migrations (from `current` to `SCHEMA_VERSION`).
/// Idempotent: a fully migrated database is a no-op.
pub fn migrate(conn: &Connection) -> Result<usize, StoreError> {
    let current = ensure_schema_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    let mut applied = 0usize;
    for m in MIGRATIONS.iter().filter(|m| m.version > current) {
        let tx = conn.unchecked_transaction().map_err(StoreError::Sql)?;
        for stmt in m.sql {
            conn.execute(stmt, []).map_err(StoreError::Sql)?;
        }
        conn.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (?1, strftime('%s','now'))
             ON CONFLICT(version) DO NOTHING",
            rusqlite::params![m.version],
        )
        .map_err(StoreError::Sql)?;
        tx.commit().map_err(StoreError::Sql)?;
        applied += 1;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_fresh_applies_v1() {
        let db = Connection::open(":memory:").expect("open");
        let n = migrate(&db).expect("migrate");
        assert_eq!(n, 1);
        let v: i64 = db
            .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
            .expect("version");
        assert_eq!(v, 1);
        // all tables exist
        for t in [
            "meta",
            "checkpoints",
            "chainlocks",
            "sml_snapshots",
            "quorums",
            "sporks",
            "peers",
        ] {
            let exists: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    rusqlite::params![t],
                    |r| r.get(0),
                )
                .expect("count");
            assert_eq!(exists, 1, "table {t} missing");
        }
    }

    #[test]
    fn migrate_is_idempotent() {
        let db = Connection::open(":memory:").expect("open");
        assert_eq!(migrate(&db).expect("first"), 1);
        assert_eq!(migrate(&db).expect("second"), 0);
    }

    #[test]
    fn no_blocks_table() {
        let db = Connection::open(":memory:").expect("open");
        migrate(&db).expect("migrate");
        let blocks: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='blocks'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(blocks, 0, "a blocks table would make chain/ non-disposable");
    }
}
