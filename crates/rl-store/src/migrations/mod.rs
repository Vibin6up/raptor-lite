//! Forward-only schema migrations for `wallet.sqlite`, mirroring the A2
//! chain-storage framework (P2-A2): a `schema_version` ledger plus an
//! ordered list of `up` steps in this module. Migrations only move forward;
//! downgrading is a manual, out-of-band operation. Each migration runs in
//! its own transaction, so a failed step leaves the database at the last
//! good version.

pub mod v10_hot_query_indexes;
pub mod v11_large_wallet_indexes;
pub mod v12_address_pubkey;
pub mod v1_initial;
pub mod v2_ledger;
pub mod v3_assets;
pub mod v4_asset_meta;
pub mod v5_tx_status;
pub mod v6_address_book_kind;
pub mod v7_tx_is_own;
pub mod v8_tx_instant_locked;
pub mod v9_second_factor;

use rusqlite::Connection;

/// One forward migration step.
pub struct Migration {
    /// Monotonic schema version this step installs (1-based, ascending).
    pub version: u32,
    /// Human-readable name recorded in `schema_version`.
    pub description: &'static str,
    /// The step. Must be idempotent-safe within a transaction: it runs
    /// exactly once per database (the ledger is consulted first).
    pub up: fn(&Connection) -> Result<(), rusqlite::Error>,
}

/// All migrations, in ascending version order.
pub const MIGRATIONS: &[Migration] = &[
    v1_initial::MIGRATION,
    v2_ledger::MIGRATION,
    v3_assets::MIGRATION,
    v4_asset_meta::MIGRATION,
    v5_tx_status::MIGRATION,
    v6_address_book_kind::MIGRATION,
    v7_tx_is_own::MIGRATION,
    v8_tx_instant_locked::MIGRATION,
    v9_second_factor::MIGRATION,
    v10_hot_query_indexes::MIGRATION,
    v11_large_wallet_indexes::MIGRATION,
    v12_address_pubkey::MIGRATION,
];

const SCHEMA_VERSION_DDL: &str = "
CREATE TABLE IF NOT EXISTS schema_version (
    version     INTEGER NOT NULL PRIMARY KEY,
    description TEXT    NOT NULL,
    applied_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
";

/// The newest schema version this build knows (the last migration). A
/// database whose `schema_version` exceeds it was made by a newer Raptor
/// Lite: forward migrations can only move forward, so opening such a file
/// would silently "work" — it must be refused instead.
pub fn latest_version() -> u32 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

/// Current schema version of `conn`; a database with no `schema_version`
/// table is version 0 (freshly created, nothing applied yet).
pub fn current_version(conn: &Connection) -> Result<u32, rusqlite::Error> {
    let has_table: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )
}

/// Apply every pending migration in version order. Idempotent: calling it
/// on an up-to-date database applies nothing and returns the current
/// version.
pub fn apply(conn: &Connection) -> Result<u32, rusqlite::Error> {
    conn.execute_batch(SCHEMA_VERSION_DDL)?;
    let mut version = current_version(conn)?;
    for m in MIGRATIONS.iter() {
        if m.version <= version {
            continue;
        }
        let tx = conn.unchecked_transaction()?;
        (m.up)(&tx)?;
        tx.execute(
            "INSERT INTO schema_version (version, description) VALUES (?1, ?2)",
            rusqlite::params![m.version, m.description],
        )?;
        tx.commit()?;
        version = m.version;
    }
    Ok(version)
}
