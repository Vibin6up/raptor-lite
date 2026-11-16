//! Migration 6 — a `kind` column on `address_book` (P6-BOOK-1).
//!
//! The book held every label indistinguishably — including labels on the
//! wallet's OWN addresses (dump-import labels, `receive_address` labels,
//! tx-detail edits on our own inputs), which the GUI then listed as
//! sendable "contacts" alongside the payees it really is. Migration 6
//! gives the table the missing split:
//!
//! - `own` — the address is one of the wallet's own. Ownership is decided
//!   by the `addresses` table: every allocated, watch-only-allocated and
//!   imported key has a row there, so the check needs no keychain.
//! - `contact` — everything else (a payee label).
//!
//! Backfill: every existing row is reclassified by that same ownership
//! check, so an upgraded wallet keeps its labels — history resolution
//! reads every row regardless of kind and is unchanged (P6-BOOK-1: "history
//! labels keep resolving through both"). Every write made after the
//! migration carries the `kind` explicitly.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 6,
    description: "address_book.kind: split own-address labels from contacts",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    // The ledger runs this step exactly once per database; the pragma
    // guard makes a re-run (or a hand-built database) a no-op anyway,
    // since `ALTER TABLE ADD COLUMN` errors on an existing column.
    let has_kind: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('address_book') WHERE name = 'kind'",
        [],
        |r| Ok(r.get::<_, i64>(0)? > 0),
    )?;
    if !has_kind {
        conn.execute(
            "ALTER TABLE address_book \
             ADD COLUMN kind TEXT NOT NULL DEFAULT 'contact' \
             CHECK (kind IN ('contact', 'own'))",
            [],
        )?;
    }
    // Backfill by ownership: a row is `own` exactly when its address has
    // a row in the `addresses` table (the keychain's allocated addresses
    // and the imported keys decide).
    conn.execute(
        "UPDATE address_book SET kind = 'own' \
         WHERE kind = 'contact' \
           AND EXISTS (SELECT 1 FROM addresses a WHERE a.address = address_book.address)",
        [],
    )?;
    Ok(())
}
