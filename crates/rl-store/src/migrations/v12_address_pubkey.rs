//! Migration 12 — a nullable `pubkey` column on `addresses` (P6-X157).
//!
//! The scan filters carry each watched key's public key, so a spend in
//! blocks already in flight matches by its scriptSig's pubkey and is booked
//! in the same pass as the coin it spends. The HD keys' pubkeys come from the
//! xpub index. An imported key's pubkey lived only in the encrypted vault,
//! which a locked wallet cannot read: its `addresses` row now keeps it
//! (public data, like the address it hashes to).
//!
//! The column is filled where the imported rows are written (restore,
//! import, and every unlock's re-write). An existing row stays NULL until
//! the wallet's next unlock, and a NULL row simply has no pubkey element.
//!
//! A column added by hand before (a hand-built database) is left as it is.

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 12,
    description: "addresses.pubkey (the imported keys' public keys for the scan filters)",
    up,
};

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('addresses') WHERE name = 'pubkey'",
        [],
        |r| r.get(0),
    )?;
    if !has {
        conn.execute_batch("ALTER TABLE addresses ADD COLUMN pubkey BLOB;")?;
    }
    Ok(())
}
