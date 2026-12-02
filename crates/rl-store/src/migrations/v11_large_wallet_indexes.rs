//! Migration 11 — indexes for large wallets (P6-X152: a 900 MB wallet of
//! 125,000 transactions). Indexes only: no table changes.
//!
//! A wallet transaction's `raw` can be many kilobytes, and SQLite stores
//! `status`, `height` and `time` behind it: a query that looks at every row
//! reads every body from disk. Each index lets such a query read only the
//! rows it keeps:
//!
//! - `idx_transactions_type (substr(raw, 3, 2), txid)`: the transaction type
//!   (the version field's upper 16 bits). Futures and the asset creates,
//!   updates and mints are a handful of rows; before, each read of them
//!   walked every body.
//! - `idx_transactions_asset`: the bodies that hold the bytes `rtm`, as every
//!   asset output's script does (a few others may too: the reader decodes).
//! - `idx_transactions_time (time, txid)`: v1's index with the txid, so the
//!   history is walked in its order (and its filters answered) without a row
//!   being read; only the rows of the page shown are.
//! - `idx_transactions_unmined (txid, status) WHERE status NOT IN
//!   ('Confirmed', 'Final')`: the transactions no block holds.
//! - `idx_transactions_unfinal (txid, status) WHERE status != 'Final'`: v10's
//!   index with the status. SQLite checks the condition of a partial index
//!   again, and without the column that check read the row.
//! - `idx_utxos_unspent (txid, vout, spent_by_txid) WHERE spent_by_txid IS
//!   NULL`: v10's index with the output number (and the condition's column),
//!   so the scan's watch list reads it alone.
//! - `idx_utxos_spent_by (spent_by_txid, txid, vout)`: the coins a
//!   transaction spends (the watch list's other half, and the rows a reorg
//!   or a conflict frees).
//! - `idx_utxos_asset (txid) WHERE asset_id IS NOT NULL` and
//!   `idx_utxos_future (txid, vout) WHERE (flags & 2) != 0`: the coins that
//!   carry an asset, and the future-locked ones (most wallets have none).
//!
//! `IF NOT EXISTS`: re-running on a hand-built database is a no-op.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 11,
    description: "indexes for large wallets (history, type, assets, unmined, watch list, asset and future coins)",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_transactions_type
             ON transactions (substr(raw, 3, 2), txid);
         CREATE INDEX IF NOT EXISTS idx_transactions_asset
             ON transactions (instr(raw, x'72746d'), txid)
             WHERE instr(raw, x'72746d') > 0;
         DROP INDEX IF EXISTS idx_transactions_time;
         CREATE INDEX IF NOT EXISTS idx_transactions_time ON transactions (time, txid);
         CREATE INDEX IF NOT EXISTS idx_transactions_unmined
             ON transactions (txid, status) WHERE status NOT IN ('Confirmed', 'Final');
         DROP INDEX IF EXISTS idx_transactions_unfinal;
         CREATE INDEX IF NOT EXISTS idx_transactions_unfinal
             ON transactions (txid, status) WHERE status != 'Final';
         DROP INDEX IF EXISTS idx_utxos_unspent;
         CREATE INDEX IF NOT EXISTS idx_utxos_unspent
             ON utxos (txid, vout, spent_by_txid) WHERE spent_by_txid IS NULL;
         CREATE INDEX IF NOT EXISTS idx_utxos_spent_by
             ON utxos (spent_by_txid, txid, vout) WHERE spent_by_txid IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_utxos_asset
             ON utxos (txid) WHERE asset_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_utxos_future
             ON utxos (txid, vout) WHERE (flags & 2) != 0;",
    )
}
