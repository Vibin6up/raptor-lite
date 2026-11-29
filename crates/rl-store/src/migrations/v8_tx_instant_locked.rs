//! Migration 8 — an `instant_locked` column on `transactions` (P6-BADGE-1).
//!
//! The ledger moves an `Instant` tx to `Confirmed(height)` when it is mined
//! and forgot the lock afterwards, so nothing could tell a locked, mined tx
//! from an unlocked one (the owner, 11-19, PLAN §6.3: Activity shows
//! "Confirmed" as soon as a locked payment sits in one block, and that
//! badge needs the lock fact to survive mining).
//!
//! The row has no flags field — the only `flags` column is `utxos.flags`
//! (coin flags) — so the per-txid fact gets its own column. The ledger
//! sets it whenever a verified lock for the txid is processed, also when
//! the tx is already in a block (flag only, no transition); the flag
//! survives Confirmed, Final and a restart.
//!
//! Backfill: a row still at `Instant` before the upgrade was locked —
//! mark it. Rows that were locked but already mined pre-upgrade are now
//! `Confirmed`/`Final` and stay 0: they keep today's wording, which is
//! fine (Claude 11-20).

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 8,
    description: "transactions.instant_locked: keep the InstantSend lock fact after mining",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    // The ledger runs this step exactly once per database; the pragma
    // guard makes a re-run (or a hand-built database) a no-op anyway,
    // since `ALTER TABLE ADD COLUMN` errors on an existing column.
    let has_instant_locked: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('transactions') WHERE name = 'instant_locked'",
        [],
        |r| Ok(r.get::<_, i64>(0)? > 0),
    )?;
    if !has_instant_locked {
        conn.execute(
            "ALTER TABLE transactions ADD COLUMN instant_locked INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // Backfill: rows still at `Instant` were locked — mark them. Idempotent:
    // re-running only re-sets the same rows to 1.
    conn.execute(
        "UPDATE transactions SET instant_locked = 1 \
         WHERE instant_locked = 0 AND status = 'Instant'",
        [],
    )?;
    Ok(())
}
