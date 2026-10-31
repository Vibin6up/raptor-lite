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
//! v2 (P3-A1-2):
//! - `sml_snapshots` gains a `state BLOB` column holding the serialized
//!   `SmlState` (the snapshot). Raptoreum commits no SML Merkle root in the
//!   block header (Core develop@458a069 has none), so `merkle_root` stores
//!   the snapshot block's hash as the row's identity;
//! - `quorums` is rebuilt: it now carries the full `CFinalCommitment` bytes
//!   (`commitment`) plus `llmq_type`, and `height` is nullable — the diff
//!   carries no mined height (PLAN §5.6), P3-A1-3 resolves it from the
//!   commitment transaction. Lookups by mined height use the
//!   `(llmq_type, height)` index.
//!
//! There is **no `blocks` table**: chain state is a disposable cache
//! (PLAN 467–468) — deleting `chain/` must always be safe.

use rusqlite::Connection;

use crate::store::error::StoreError;

/// Current schema version.
pub const SCHEMA_VERSION: i64 = 2;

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
),
Migration::new(
    2,
    &[
        // `sml_snapshots` gains the serialized `SmlState` blob (NULL on any
        // pre-v2 rows; none ever existed — the table was schema-only).
        "ALTER TABLE sml_snapshots ADD COLUMN state BLOB",
        // `quorums` rebuilt: full commitment bytes + llmq_type, nullable
        // mined height (PLAN §5.6 — A1-3 fills it from the commitment tx).
        // The v1 table is schema-only, so recreating loses nothing; the
        // defensive copy keeps any row that does exist (llmq_type 0 = unknown).
        "CREATE TABLE IF NOT EXISTS quorums_v2 (
                quorum_hash BLOB    NOT NULL,
                llmq_type   INTEGER NOT NULL,
                height      INTEGER,
                commitment  BLOB    NOT NULL,
                public_key  BLOB    NOT NULL,
                received_at INTEGER NOT NULL,
                PRIMARY KEY (quorum_hash, llmq_type)
            )",
        "INSERT OR IGNORE INTO quorums_v2 (quorum_hash, llmq_type, height, commitment, public_key, received_at)
             SELECT quorum_hash, 0, height, members, sig, received_at FROM quorums",
        "DROP TABLE quorums",
        "ALTER TABLE quorums_v2 RENAME TO quorums",
        "CREATE INDEX IF NOT EXISTS idx_quorums_llmq_height ON quorums (llmq_type, height)",
    ],
),
];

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
    fn migrate_fresh_applies_v1_and_v2() {
        let db = Connection::open(":memory:").expect("open");
        let n = migrate(&db).expect("migrate");
        assert_eq!(n, 2);
        let v: i64 = db
            .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
            .expect("version");
        assert_eq!(v, 2);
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
        // v2: `sml_snapshots` gained the state blob column
        let has_state: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sml_snapshots') WHERE name='state'",
                [],
                |r| r.get(0),
            )
            .expect("state col");
        assert_eq!(has_state, 1, "sml_snapshots.state missing");
        // v2: `quorums` carries the commitment + llmq_type columns
        for c in [
            "quorum_hash",
            "llmq_type",
            "height",
            "commitment",
            "public_key",
            "received_at",
        ] {
            let has: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('quorums') WHERE name=?1",
                    rusqlite::params![c],
                    |r| r.get(0),
                )
                .expect("col");
            assert_eq!(has, 1, "quorums.{c} missing");
        }
        // v2: mined-height lookup index
        let idx: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_quorums_llmq_height'",
                [],
                |r| r.get(0),
            )
            .expect("index");
        assert_eq!(idx, 1, "idx_quorums_llmq_height missing");
    }

    #[test]
    fn migrate_is_idempotent() {
        let db = Connection::open(":memory:").expect("open");
        assert_eq!(migrate(&db).expect("first"), 2);
        assert_eq!(migrate(&db).expect("second"), 0);
    }

    /// A v1-era database (v1 statements applied, version marked 1) migrates to
    /// v2; legacy quorum rows survive the table rebuild.
    #[test]
    fn migrate_v1_to_v2_on_existing_store() {
        let db = Connection::open(":memory:").expect("open");
        ensure_schema_version(&db).expect("schema_version");
        for stmt in MIGRATIONS[0].sql {
            db.execute(stmt, []).expect("v1 stmt");
        }
        db.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (1, 0)",
            [],
        )
        .expect("mark v1");
        // a legacy quorum row: members/sig under the v1 names
        db.execute(
            "INSERT INTO quorums (quorum_hash, height, members, sig, received_at)
             VALUES (?1, 5, ?2, ?3, 7)",
            rusqlite::params![vec![9u8; 32], vec![1u8; 4], vec![2u8; 6]],
        )
        .expect("seed");
        db.execute(
            "INSERT INTO sml_snapshots (height, merkle_root, received_at) VALUES (3, ?1, 7)",
            rusqlite::params![vec![7u8; 32]],
        )
        .expect("seed snapshot");

        let n = migrate(&db).expect("migrate");
        assert_eq!(n, 1, "only v2 should apply");

        // the legacy quorum row survived, mapped onto the new columns
        let (height, llmq, commitment, pubkey): (i64, i64, Vec<u8>, Vec<u8>) = db
            .query_row(
                "SELECT height, llmq_type, commitment, public_key FROM quorums WHERE quorum_hash = ?1",
                rusqlite::params![vec![9u8; 32]],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("row");
        assert_eq!((height, llmq), (5, 0));
        assert_eq!(commitment, vec![1u8; 4]);
        assert_eq!(pubkey, vec![2u8; 6]);
        // the pre-v2 snapshot row still exists, with a NULL state blob
        let (h, state): (i64, Option<Vec<u8>>) = db
            .query_row("SELECT height, state FROM sml_snapshots", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("snapshot row");
        assert_eq!((h, state), (3, None));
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
