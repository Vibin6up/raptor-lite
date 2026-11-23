//! `wallet.sqlite` handle: create/open with WAL mode, forward migration on
//! open, and the small row helpers this crate owns (settings, checkpoint).
//! Wallet-level CRUD for keys/addresses/txs/utxos belongs to the wallet
//! lane (P2-B2/B4) on top of this schema.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::Connection;

use crate::error::StoreError;
use crate::migrations;

/// P6-F006 item 1: tighten a wallet database file (and its `-wal` / `-shm`
/// siblings, when present) to owner-only `0600`. Returns `true` when the
/// main file was group- or other-readable before the fix — the "fix-on-open"
/// case the caller logs exactly once. Best-effort: a permission failure (a
/// filesystem without Unix modes, or a path we do not own) leaves the wallet
/// usable; the mode simply is not tightened. Unix only — on Windows
/// `%APPDATA%` is per-user already, so no change.
#[cfg(unix)]
fn tighten_wallet_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let fixed = match std::fs::metadata(path) {
        Ok(md) if md.is_file() => {
            let was_readable = md.permissions().mode() & 0o044 != 0;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            was_readable
        }
        _ => false,
    };
    // The WAL/SHM siblings carry the same secret material until the next
    // checkpoint; tighten them too when they exist.
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        for suffix in ["-wal", "-shm"] {
            let mut sib = path.to_path_buf();
            sib.set_file_name(format!("{name}{suffix}"));
            if sib.is_file() {
                let _ = std::fs::set_permissions(&sib, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    fixed
}

/// A wallet database: `wallet.sqlite` (PLAN §4.6 `wallets/<name>.sqlite`).
/// `Debug` prints only the path — never secret material (the vault blob
/// lives in a row, not on this handle).
#[derive(Debug)]
pub struct WalletDb {
    conn: Connection,
    path: PathBuf,
    /// P6-G01 (finding 045): a WAL checkpoint is still owed — `true` when
    /// `change_password`'s post-commit checkpoint stayed busy after its
    /// retries. The pre-change envelope sits in the WAL until it runs;
    /// `run_pending_checkpoint` clears it on success.
    checkpoint_pending: AtomicBool,
}

impl WalletDb {
    /// Create a new wallet database at `path` (or open an existing one,
    /// which migrates forward if behind) and migrate to the latest schema.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open(&path)?;
        Self::prepare(&conn)?;
        // P6-F006 item 1: a fresh `wallet.sqlite` must be owner-only 0600.
        // With the usual umask 022 SQLite creates it 0644 (group/other
        // readable), so tighten it (and any -wal/-shm siblings) right after
        // create. Best-effort: a mode failure does not fail creation.
        #[cfg(unix)]
        tighten_wallet_file(&path);
        Ok(Self {
            conn,
            path,
            checkpoint_pending: AtomicBool::new(false),
        })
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
        // P6-F006 item 1: on open, if the wallet file is group/other
        // readable (a host that ran with a permissive umask, or an install
        // predating this rule), tighten it to 0600 and log one line.
        // Best-effort; the wallet stays usable on a mode failure.
        #[cfg(unix)]
        if tighten_wallet_file(path) {
            eprintln!(
                "raptor-lite: wallet database {} was group/other-readable; set to 0600",
                path.display()
            );
        }
        let db = Self {
            conn,
            path: path.to_path_buf(),
            checkpoint_pending: AtomicBool::new(false),
        };
        // P6-G01 (finding 045): a crash between `change_password`'s commit
        // and its checkpoint leaves the pre-change envelope in the WAL. One
        // checkpoint here covers that shape; a busy WAL (another connection
        // still holds a read snapshot) is ignored — the pending checkpoint
        // retries at the next quiet moment (lock, drop, open).
        match db.checkpoint() {
            Ok(()) | Err(StoreError::WalBusy) => {}
            Err(e) => return Err(e),
        }
        Ok(db)
    }

    /// WAL journal mode (PLAN §6.2), foreign keys, NORMAL synchronous
    /// (the standard WAL pairing), then forward migrations.
    ///
    /// P6-F006 item 2: `secure_delete = ON` so that freed pages (e.g. the
    /// old vault row's ciphertext after a `change_password`) are zeroed
    /// rather than left for a file copy to recover — a user who rotates a
    /// weak password expects the old one to stop working on this file.
    fn prepare(conn: &Connection) -> Result<(), StoreError> {
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(StoreError::JournalMode(mode));
        }
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON;",
        )?;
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

    /// P6-G01 (finding 045): run the checkpoint that `change_password` left
    /// pending (its post-commit checkpoint stayed busy — a reader still
    /// holds a WAL snapshot, likely during a sync). No-op when nothing is
    /// pending. The flag clears only on success; a failure leaves it set so
    /// the next quiet moment (lock, drop, open) retries.
    pub fn run_pending_checkpoint(&self) -> Result<(), StoreError> {
        if !self.checkpoint_pending.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.checkpoint()?;
        self.checkpoint_pending.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// P6-G01 (finding 045): settle the WAL after a committed password
    /// change — up to 3 `checkpoint()` attempts, 50 ms apart (a busy reader
    /// during a sync is transient). Returns `true` once the WAL is
    /// truncated (the pre-change envelope is gone from disk). If it stays
    /// busy, sets the pending flag so [`Self::run_pending_checkpoint`]
    /// retries at the next quiet moment and returns `false` (the caller
    /// logs one line).
    pub(crate) fn settle_checkpoint_after_commit(&self) -> bool {
        const ATTEMPTS: u32 = 3;
        for attempt in 0..ATTEMPTS {
            if self.checkpoint().is_ok() {
                return true;
            }
            if attempt + 1 < ATTEMPTS {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        self.checkpoint_pending.store(true, Ordering::Relaxed);
        false
    }
}

impl Drop for WalletDb {
    fn drop(&mut self) {
        // P6-G01 (finding 045): one last shot at the pending checkpoint —
        // by the time the wallet drops the live readers are usually gone.
        // The error is ignored: closing the handle must never fail.
        if self.checkpoint_pending.load(Ordering::Relaxed) {
            let _ = self.checkpoint();
        }
    }
}
