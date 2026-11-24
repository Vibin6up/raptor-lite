//! Migration 10 — partial indexes for the hot ledger reads (P6-V41c,
//! finding 069 item 6). Indexes only: no table changes.
//!
//! Each index stores only the rows its query reads, so it stays small as
//! the wallet's history grows (the pattern of [`super::v5_tx_status`]):
//!
//! - `idx_transactions_unfinal (txid) WHERE status != 'Final'`: the sync
//!   driver's watch set reads the not-yet-`Final` txids on every pass
//!   (`Ledger::unfinal_txids_on`). Before: a full `transactions` scan.
//! - `idx_utxos_unspent (txid) WHERE spent_by_txid IS NULL`: the unspent
//!   coins, read by `Ledger::balances` and the Futures chip's keep-set.
//!   Before: a full `utxos` scan, spent history included.
//! - `idx_utxos_coinbase_height (height) WHERE is_coinbase = 1`: the
//!   coinbase coins young enough to still be immature, read by the
//!   Immature-flag refresh on every tip, block and reorg. Before: every
//!   mined coinbase row (a full `utxos` scan).
//! - `idx_utxos_immature (txid) WHERE (flags & 1) != 0`: the coins whose
//!   Immature flag is set, the refresh's other half.
//!
//! The Final rule's per-tip read of the `Confirmed` rows needs no new
//! index: it reads through v5's `idx_transactions_confirmed`.
//!
//! `IF NOT EXISTS`: re-running on a hand-built database is a no-op.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 10,
    description: "partial indexes for the hot ledger reads (unfinal, unspent, coinbase refresh)",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_transactions_unfinal
             ON transactions (txid) WHERE status != 'Final';
         CREATE INDEX IF NOT EXISTS idx_utxos_unspent
             ON utxos (txid) WHERE spent_by_txid IS NULL;
         CREATE INDEX IF NOT EXISTS idx_utxos_coinbase_height
             ON utxos (height) WHERE is_coinbase = 1;
         CREATE INDEX IF NOT EXISTS idx_utxos_immature
             ON utxos (txid) WHERE (flags & 1) != 0;",
    )
}
