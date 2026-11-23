//! Migration 9 — the plain `second_factor` row (Fable 066, card P6-V16b).
//!
//! Two-step unlock (2FA) keeps its authenticator secret and reset-code hash
//! inside the encrypted vault. This table holds only what the app must read
//! or write without the password (see [`crate::second_factor`]):
//!
//! - `enabled`, `reset_kind`: hints for the lock screen. The vault decides;
//!   a deleted or flipped hint bypasses nothing.
//! - `failed`, `wait_until`: the wrong-code counter and its backoff, saved
//!   so a restart does not reset them.
//! - `last_step`: the last accepted time step (a code works once).
//!
//! Exactly one row (`id = 1`), created here with the defaults: two-step
//! unlock off, no strikes. An existing wallet therefore unlocks as before.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 9,
    description: "second_factor: the plain two-step unlock row (hints, wrong-code backoff, last step)",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    // `IF NOT EXISTS` / `OR IGNORE`: the ledger runs this step once per
    // database; a re-run on a hand-built one is a no-op.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS second_factor (
            id         INTEGER PRIMARY KEY CHECK (id = 1),          -- exactly one row
            enabled    INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)), -- hint only
            reset_kind TEXT    CHECK (reset_kind IN ('words', 'code')),      -- hint only
            failed     INTEGER NOT NULL DEFAULT 0,                  -- wrong codes in a row
            wait_until INTEGER NOT NULL DEFAULT 0,                  -- unix seconds; 0 = no wait
            last_step  INTEGER                                      -- last accepted time step
        );
        INSERT OR IGNORE INTO second_factor (id) VALUES (1);",
    )
}
