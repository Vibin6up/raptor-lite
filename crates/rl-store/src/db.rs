//! `wallet.sqlite` handle: create/open with WAL mode, forward migration on
//! open, and the small row helpers this crate owns (settings, checkpoint).
//! Wallet-level CRUD for keys/addresses/txs/utxos belongs to the wallet
//! lane (P2-B2/B4) on top of this schema.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::Connection;

use crate::error::StoreError;
use crate::migrations;

/// How long a wallet-DB statement waits on another connection's lock before
/// `SQLITE_BUSY` (P6-V04, finding 012).
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Prepared statements each wallet connection keeps for reuse (P6-V41c,
/// finding 069 item 5): the ledger and query layers run their statements
/// through `prepare_cached`, more distinct ones than rusqlite's default 16.
const STATEMENT_CACHE: usize = 128;

/// The page cache of a wallet connection, in KiB (64 MB; memory is taken as
/// pages are read, so a small wallet's connection stays small).
const PAGE_CACHE_KIB: i64 = 64 * 1024;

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

/// Open-time hardening for a wallet database file, which is data from disk
/// (closing-review card C-J2-4): `trusted_schema = OFF`, so SQL functions
/// and virtual tables named by the file's own schema (views, triggers,
/// defaults, checks, generated columns) cannot run anything harmful, and
/// SQLite's defensive mode, which refuses writes to the schema table and
/// to shadow tables. Every [`WalletDb`] connection sets both before its
/// first statement; `rl-core` sets them on the raw connection that reads a
/// restored image's schema version.
pub fn harden(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.execute_batch("PRAGMA trusted_schema = OFF;")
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

    /// P6-V04-F1 (finding 012 items 4-5): open an existing wallet database
    /// read-only (`SQLITE_OPEN_READ_ONLY`) with the same 5 s `busy_timeout`,
    /// for readers that run while another process holds the data folder
    /// (the CLI's read-only commands beside the GUI or `sync --follow`).
    /// Nothing is migrated, tightened or written: a database whose schema
    /// is not the current one is refused, since only a writer may migrate.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        use rusqlite::OpenFlags;
        let path = path.as_ref();
        if !path.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("wallet database not found: {}", path.display()),
            )
            .into());
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
        harden(&conn)?;
        let have = migrations::current_version(&conn)?;
        let want = migrations::MIGRATIONS.last().map_or(0, |m| m.version);
        if have != want {
            return Err(std::io::Error::other(format!(
                "wallet database {} is at schema v{have}, not the current v{want}: \
                 open it once with a write command or the app first",
                path.display()
            ))
            .into());
        }
        // A reader never checkpoints (P6-G01's pending checkpoint is the
        // writer's), so its drop writes nothing either.
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            checkpoint_pending: AtomicBool::new(false),
        })
    }

    /// Whether this handle reads only ([`Self::open_read_only`]).
    pub fn is_read_only(&self) -> bool {
        self.conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false)
    }

    /// WAL journal mode (PLAN §6.2), foreign keys, NORMAL synchronous
    /// (the standard WAL pairing), then forward migrations.
    ///
    /// P6-F006 item 2: `secure_delete = ON` so that freed pages (e.g. the
    /// old vault row's ciphertext after a `change_password`) are zeroed
    /// rather than left for a file copy to recover — a user who rotates a
    /// weak password expects the old one to stop working on this file.
    ///
    /// P6-X152: the page cache holds a large wallet's coin table (at most
    /// [`PAGE_CACHE_KIB`], used as pages are read). With SQLite's 2 MB a read
    /// of every coin in key order fetched the same pages from the file again
    /// and again (44,000 reads a second on Windows).
    ///
    /// P6-V04 (finding 012): a 5 s `busy_timeout`, so a write that meets
    /// another connection's lock (a brief overlap with a read-only tool or a
    /// backup) waits instead of failing at once with `SQLITE_BUSY`.
    /// rusqlite's `Connection::open` already sets 5 s by default; the
    /// explicit call pins it here, so a dependency change cannot drop it.
    fn prepare(conn: &Connection) -> Result<(), StoreError> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
        harden(conn)?;
        // P6-X127: a database made by a newer Raptor Lite is refused before
        // any write-capable pragma (`journal_mode = WAL` rewrites the file's
        // header on a non-WAL source) or any migration lands in it — forward
        // migrations can only move forward, so opening such a file would
        // otherwise silently "work". The version read is a pure SELECT, so
        // nothing is written to it; SQLite's own `-wal`/`-shm` side files may
        // appear while it is opened for the read.
        if migrations::current_version(conn)? > migrations::latest_version() {
            return Err(StoreError::NewerWallet);
        }
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(StoreError::JournalMode(mode));
        }
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON;",
        )?;
        conn.pragma_update(None, "cache_size", -PAGE_CACHE_KIB)?;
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

    /// Write a consistent copy of the database to `out`, a file that must
    /// not exist yet, with `VACUUM INTO` (one read transaction: a write or
    /// checkpoint on another connection can neither tear nor block it).
    /// P6-V23-F1, for [`crate::backup::backup`].
    pub fn snapshot_into(&self, out: &Path) -> Result<(), StoreError> {
        let target = out.to_str().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path is not UTF-8")
        })?;
        self.conn.execute("VACUUM INTO ?1", [target])?;
        Ok(())
    }

    /// Current schema version.
    pub fn current_version(&self) -> Result<u32, StoreError> {
        Ok(migrations::current_version(&self.conn)?)
    }

    /// Forward-migrate an already-open database; idempotent.
    pub fn migrate(&self) -> Result<u32, StoreError> {
        // P6-X127: same guard as `prepare` — a database past the newest
        // migration this build knows is never migrated (it could only move
        // forward, never down to match a newer app's schema).
        if migrations::current_version(&self.conn)? > migrations::latest_version() {
            return Err(StoreError::NewerWallet);
        }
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

#[cfg(test)]
mod busy_timeout_tests {
    use super::*;

    /// P6-V04 (finding 012): the wallet connection waits 5 s on another
    /// connection's lock instead of failing at once.
    #[test]
    fn wallet_connection_sets_busy_timeout() {
        let dir = std::env::temp_dir().join(format!("rl-store-v04-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("w.sqlite");
        drop(WalletDb::create(&path).expect("create"));
        let db = WalletDb::open(&path).expect("open");
        let ms: i64 = db
            .conn()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .expect("pragma");
        assert_eq!(ms, 5000);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V04-F1 (finding 012 items 4-5): a read-only handle reads, sees a
    /// live writer's commits, waits 5 s on locks, and refuses every write.
    #[test]
    fn read_only_open_reads_beside_a_writer_and_never_writes() {
        let dir = std::env::temp_dir().join(format!("rl-store-v04f1-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("w.sqlite");
        let rw = WalletDb::create(&path).expect("create");
        rw.settings_set("k", "one").expect("set");

        let ro = WalletDb::open_read_only(&path).expect("open read-only");
        assert!(ro.is_read_only());
        assert!(!rw.is_read_only());
        assert_eq!(ro.settings_get("k").expect("get").as_deref(), Some("one"));
        let ms: i64 = ro
            .conn()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .expect("pragma");
        assert_eq!(ms, 5000);
        assert!(
            ro.settings_set("k", "two").is_err(),
            "a read-only handle writes nothing"
        );

        // The writer keeps writing; the reader sees its commit.
        rw.settings_set("k", "three").expect("writer still writes");
        assert_eq!(ro.settings_get("k").expect("get").as_deref(), Some("three"));
        drop(ro);
        drop(rw);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A read-only open cannot migrate, so an old (or foreign) schema is
    /// refused, never half-read.
    #[test]
    fn read_only_open_refuses_a_schema_it_cannot_migrate() {
        let dir = std::env::temp_dir().join(format!("rl-store-v04f1-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("w.sqlite");
        let conn = Connection::open(&path).expect("open");
        conn.execute_batch("CREATE TABLE t (a INTEGER);")
            .expect("table");
        drop(conn);
        let err = WalletDb::open_read_only(&path).expect_err("schema v0 is refused");
        assert!(err.to_string().contains("schema v0"), "{err}");
        assert!(
            WalletDb::open_read_only(dir.join("missing.sqlite")).is_err(),
            "a missing file is not created"
        );
        assert!(!dir.join("missing.sqlite").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
