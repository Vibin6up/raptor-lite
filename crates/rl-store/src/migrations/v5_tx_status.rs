//! Migration 5 — status index for the confirmed-txid enumeration (P6-A2f).
//!
//! `CREATE INDEX idx_transactions_confirmed ON transactions (txid) WHERE
//! status = 'Confirmed'`: a **partial** index covering exactly the Tip-flip
//! enumeration (`SELECT txid FROM transactions WHERE status = 'Confirmed'
//! ORDER BY txid` — `Ledger::confirmed_txids`). The index stores only the
//! txids of `Confirmed` rows — in txid order, so the `ORDER BY` is free — and
//! stays small as the wallet grows, because rows flip out of `Confirmed` (to
//! `Final`) after six confirmations. A plain `(status)` index would bloat with
//! `Final` rows instead.
//!
//! `IF NOT EXISTS`: fresh databases already have the table from
//! [`super::v1_initial`]; existing wallets pick the index up on next open.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 5,
    description: "idx_transactions_confirmed: partial txid index over Confirmed rows",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_transactions_confirmed \
         ON transactions (txid) WHERE status = 'Confirmed'",
        [],
    )?;
    Ok(())
}
