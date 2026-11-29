//! Migration 7 — an `is_own` column on `transactions` (P6-W7).
//!
//! The startup reload of the own-tx rebroadcast registry (P5-FX-011,
//! The owner's D8) reads the ledger's unmined `OwnBroadcast` rows, but the
//! row itself carried no "we broadcast this" marker: an own row is born
//! `Pending` with a relay count of 0, and a foreign row reaches
//! `Pending` only with ≥ 2 relayers — so the reload filtered on
//! `relay_peer_count < 2`. The corner (P5-FX-RB-R N1): `on_seen` grows
//! the relay count on ANY existing row, so our own tx re-relayed back by
//! 2+ peers while still unmined reaches `Pending` + relay ≥ 2, misses
//! the filter after a restart, and is never re-broadcast (the 48 h drop
//! is registry-driven, so it never fires for such a row either).
//!
//! Migration 7 gives the row the missing marker: `on_own_broadcast` sets
//! `is_own = 1`, and the reload reads `status = 'Pending' AND is_own = 1`
//! — exactly the own-unmined set, whatever the relay count has grown to,
//! while foreign rows (never marked) stay out.
//!
//! Backfill: pre-upgrade rows carry no marker, so the legacy heuristic —
//! the very filter the old reload used — marks them: every `Pending` row
//! with `relay_peer_count < 2` is an own row (foreign rows reach
//! `Pending` only with ≥ 2 relayers). Rows already grown to ≥ 2 stay
//! unmarked — the same rows the old reload already missed, so an
//! upgraded wallet never loses coverage it had; from the upgrade on,
//! every new `OwnBroadcast` is marked and the full set is covered.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 7,
    description: "transactions.is_own: mark own-broadcast rows for the restart reload",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    // The ledger runs this step exactly once per database; the pragma
    // guard makes a re-run (or a hand-built database) a no-op anyway,
    // since `ALTER TABLE ADD COLUMN` errors on an existing column.
    let has_is_own: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('transactions') WHERE name = 'is_own'",
        [],
        |r| Ok(r.get::<_, i64>(0)? > 0),
    )?;
    if !has_is_own {
        conn.execute(
            "ALTER TABLE transactions ADD COLUMN is_own INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // Backfill with the legacy heuristic (see the module docs). Idempotent:
    // re-running only re-sets the same rows to 1.
    conn.execute(
        "UPDATE transactions SET is_own = 1 \
         WHERE is_own = 0 AND status = 'Pending' AND relay_peer_count < 2",
        [],
    )?;
    Ok(())
}
