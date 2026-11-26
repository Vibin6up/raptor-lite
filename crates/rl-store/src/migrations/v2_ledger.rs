//! Migration 2 — ledger columns (P3-B1-1, PLAN §6.3 / §5.13).
//!
//! Adds exactly the columns the `rl-wallet::ledger` state machine needs:
//! - `transactions.relay_peer_count`: how many distinct peers relayed the
//!   tx to us unconfirmed. `Unverified` moves to `Pending` at 2 (or on
//!   our own broadcast, which the ledger records in memory-of-state via
//!   its status, not in a column). Pre-v2 rows get `1`: a stored row was
//!   seen by someone, and 1 is the honest minimum.
//! - `transactions.first_seen`: unix seconds of first observation. While
//!   a tx is unconfirmed it doubles as the stored `time`; pre-v2 rows
//!   backfill from `time` (block time or lock time — the best known
//!   value for them).
//! - `utxos.spent_by_txid` / `spent_by_vin`: who consumed the coin, set
//!   when the spending tx is mined (a conflicting unconfirmed spend does
//!   NOT mark the coin spent).
//! - `utxos.is_coinbase`: `1` when the coin came from a coinbase output.
//!   Coinbase/smartnode rewards need 101 confirmations (consensus maturity
//!   100, PLAN §5.13, plus Core's wallet rule; P6-X36) before they may be
//!   spent, so the ledger keeps them out of Available until mature (the
//!   Locked balance arrives in P3-B1-2; its Maturing part in P6-X36).

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 2,
    description: "ledger columns: relay_peer_count + first_seen on transactions; spent_by_txid/vin + is_coinbase on utxos",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute(
        "ALTER TABLE transactions ADD COLUMN relay_peer_count INTEGER NOT NULL DEFAULT 1",
        [],
    )?;
    conn.execute(
        "ALTER TABLE transactions ADD COLUMN first_seen INTEGER NOT NULL DEFAULT 0",
        [],
    )?;
    // Pre-v2 rows have no first-seen time; `time` (block time or lock
    // time) is their best-known value, so backfill from it.
    conn.execute(
        "UPDATE transactions SET first_seen = time WHERE first_seen = 0",
        [],
    )?;
    conn.execute(
        "ALTER TABLE utxos ADD COLUMN spent_by_txid BLOB CHECK (spent_by_txid IS NULL OR length(spent_by_txid) = 32)",
        [],
    )?;
    conn.execute(
        "ALTER TABLE utxos ADD COLUMN spent_by_vin INTEGER CHECK (spent_by_vin IS NULL OR spent_by_vin >= 0)",
        [],
    )?;
    conn.execute(
        "ALTER TABLE utxos ADD COLUMN is_coinbase INTEGER NOT NULL DEFAULT 0 CHECK (is_coinbase IN (0, 1))",
        [],
    )?;
    Ok(())
}
