//! Migration 4 — asset metadata cache (P4-A3, spec 06 / PLAN §6.8).
//!
//! Adds `asset_meta`, the resolver's local cache (ladder step 1): one row
//! per asset id (the txid display hex of the creating NewAsset tx) with
//! whatever the best source reached knows about it:
//! - `name` / `decimals` / `is_unique` / `reference_hash`: from the proven
//!   NewAsset payload (`verified`) or an explorer reply (`unverified`); a
//!   `raw` row (nothing resolved) stores no metadata fields.
//! - `source`: which ladder rung produced the row — the cache stores the
//!   source WITH the row (decision 1), so a later reader can tell a
//!   proven value from an unverified one. `decimals` is `NULL` only on a
//!   row whose source did not carry it (a `raw` row, or an explorer reply
//!   without a `Decimalpoint` field).
//!
//! Writes are rank-monotone (`verified` > `unverified` > `raw`): a re-run
//! never downgrades a row that a stronger source already filled (the
//! resolver applies this in its upsert; the CHECK keeps `source` honest).

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 4,
    description: "asset_meta cache table (verified/unverified/raw metadata, PLAN §6.8)",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS asset_meta (
            asset_id     TEXT    PRIMARY KEY,
            name         TEXT    NOT NULL DEFAULT '',
            decimals     INTEGER CHECK (decimals IS NULL OR (decimals >= 0 AND decimals <= 8)),
            is_unique    INTEGER NOT NULL DEFAULT 0,
            reference_hash TEXT  NOT NULL DEFAULT '',
            source       TEXT    NOT NULL CHECK (source IN ('verified', 'unverified', 'raw')),
            fetched_at   TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
        )",
        [],
    )?;
    Ok(())
}
