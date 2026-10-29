//! `wallet.sqlite` handle: create/open with WAL mode, forward migration on
//! open, and the small row helpers this crate owns (settings, checkpoint).
//! Wallet-level CRUD for keys/addresses/txs/utxos belongs to the wallet
//! lane (P2-B2/B4) on top of this schema.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::error::StoreError;
use crate::migrations;

/// A wallet database: `wallet.sqlite` (PLAN §4.6 `wallets/<name>.sqlite`).
/// `Debug` prints only the path — never secret material (the vault blob
/// lives in a row, not on this handle).
#[derive(Debug)]
pub struct WalletDb {
    conn: Connection,
    path: PathBuf,
}

impl WalletDb {
    /// Create a new wallet database at `path` (or open an existing one,
    /// which migrates forward if behind) and migrate to the latest schema.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open(&path)?;
        Self::prepare(&conn)?;
        Ok(Self { conn, path })
    }

    /// Open an existing wallet database, migrating any pending migrations.
    /// Fails if the file does not exist (use [`WalletDb::create`] for that).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("wallet database not found: {}", path.display()),
            )
            .into());
        }
        let conn = Connection::open(path)?;
        Self::prepare(&conn)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// WAL journal mode (PLAN §6.2), foreign keys, NORMAL synchronous
    /// (the standard WAL pairing), then forward migrations.
    fn prepare(conn: &Connection) -> Result<(), StoreError> {
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(StoreError::JournalMode(mode));
        }
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
        migrations::apply(conn)?;
        Ok(())
    }

    /// Path of the database file (backups read from it).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow the raw connection (for wallet-lane CRUD built on this schema).
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Current schema version.
    pub fn current_version(&self) -> Result<u32, StoreError> {
        Ok(migrations::current_version(&self.conn)?)
    }

    /// Forward-migrate an already-open database; idempotent.
    pub fn migrate(&self) -> Result<u32, StoreError> {
        Ok(migrations::apply(&self.conn)?)
    }

    /// Read one setting; `None` if absent.
    pub fn settings_get(&self, key: &str) -> Result<Option<String>, StoreError> {
        use rusqlite::OptionalExtension;
        let value: Option<String> = self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(value)
    }

    /// Insert or update one setting.
    pub fn settings_set(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                 value      = excluded.value,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    /// Checkpoint the WAL into the main file (TRUNCATE) so a subsequent
    /// file copy is a self-contained snapshot. Fails with `WalBusy` while
    /// another connection is writing.
    pub fn checkpoint(&self) -> Result<(), StoreError> {
        let (busy, _truncated, _pages): (i64, i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        if busy != 0 {
            return Err(StoreError::WalBusy);
        }
        Ok(())
    }
}
