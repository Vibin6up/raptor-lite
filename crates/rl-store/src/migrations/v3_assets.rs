//! Migration 3 — asset columns (P4-B2-1, spec 06).
//!
//! Adds to `utxos`, for asset-transfer outputs (which carry 0 RTM):
//! - `asset_amount`: `CAssetTransfer.nAmount` in base units (i64; positive
//!   is a transfer, negative a burn — a received coin always has ≥ 0).
//!   `NULL` for non-asset rows.
//! - `asset_unique_id`: the first unique id held, present iff the transfer
//!   is unique; `NULL` otherwise (unique assets count ids as
//!   `nAmount / COIN`).
//!
//! Pre-existing asset rows are added with both columns `NULL`; the ledger
//! back-fills them from their stored raw tx on the next open (rl-wallet
//! owns raw-tx decoding — rl-store depends on no crate that parses
//! transactions). The `asset_amount` CHECK keeps the two columns honest:
//! an amount only exists on a row that carries an asset id.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 3,
    description: "asset columns on utxos: asset_amount + asset_unique_id (back-filled by the ledger)",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute(
        "ALTER TABLE utxos ADD COLUMN asset_amount INTEGER CHECK (asset_amount IS NULL OR asset_id IS NOT NULL)",
        [],
    )?;
    conn.execute(
        "ALTER TABLE utxos ADD COLUMN asset_unique_id INTEGER CHECK (asset_unique_id IS NULL OR asset_unique_id >= 0)",
        [],
    )?;
    Ok(())
}
