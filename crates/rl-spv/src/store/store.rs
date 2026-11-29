//! The `chain/` directory store: `headers.dat` (80-byte records) +
//! `chain.sqlite` (schema, meta, checkpoints).
//!
//! Chain state is a **disposable cache** (PLAN §4.3): deleting `chain/`
//! must always be safe — a fresh directory cold-opens with the embedded
//! checkpoint table ([`Store::open_cold`]) and sync rebuilds everything.
//! There is deliberately no `blocks` table (PLAN 467–468).

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::chain::header_chain::{ChainError, HeaderChain};
use crate::store::checkpoints::{self, Checkpoint, CheckpointTable};
use crate::store::error::StoreError;
use crate::store::headers_dat::HeadersDat;
use rl_primitives::block::BlockHeader;

/// A fully opened chain store.
#[derive(Debug)]
pub struct Store {
    /// The `chain/` directory.
    pub dir: PathBuf,
    conn: Connection,
    /// The header records file.
    pub dat: HeadersDat,
    /// The validated checkpoint table (persisted in `chain.sqlite`).
    pub checkpoints: CheckpointTable,
}

impl Store {
    /// The `chain.sqlite` connection, so each P3 module (SML, ChainLocks, sporks) keeps its
    /// own SQL in its own files instead of growing this one (P3 S0).
    pub fn db(&self) -> &Connection {
        &self.conn
    }

    /// Open an existing store directory.
    ///
    /// - migrates `chain.sqlite` forward if needed;
    /// - loads the persisted checkpoint table and re-validates it (the five
    ///   Core checkpoints must be present, min-work enforced — typed errors);
    /// - opens `headers.dat` at the persisted base height.
    ///
    /// Every failure class is a typed [`StoreError`] — never a panic. A
    /// directory that was never initialised (no `chain.sqlite`) fails with
    /// [`StoreError::MissingStore`]; use [`Store::open_cold`] to create one.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        fs_ok(dir)?;
        let db = dir.join("chain.sqlite");
        if !db.exists() {
            return Err(StoreError::MissingStore {
                dir: dir.to_path_buf(),
            });
        }
        let conn = open_sqlite(&db)?;
        crate::store::migrations::migrate(&conn)?;

        let rows = crate::store::headers_dat::read_checkpoint_rows(&conn)?;
        let table = CheckpointTable::load(&rows)?;

        // P6-X45d (X45c-d1 review C4): resolve a downward-extension swap
        // a crash stopped between its rename and its base commit — the
        // dat's layout decides the base, before the dat is read.
        // P6-X82 (X45d review C8/C9): the base read moved inside the
        // resolution — under the swap lock, through a strict meta read,
        // so it cannot interleave with a swap.
        let base = crate::store::headers_dat::recover_pending_extension(dir, &conn)?;

        // P6-A2k: resolve a pending header prune left by a crash before the
        // dat is read — it decides which base the on-disk layout uses.
        let base = crate::store::prune::recover_pending_prune(dir, &conn, base)?;

        let dat = HeadersDat::open(dir, base, 0)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            conn,
            dat,
            checkpoints: table,
        })
    }

    /// Cold-open: initialise a fresh `chain/` directory from the embedded
    /// checkpoint table (disposable-cache guarantee, PLAN §4.3).
    ///
    /// `base_height` becomes record 0 of `headers.dat`; the checkpoint table
    /// is persisted and re-validated before anything else is written.
    pub fn open_cold(dir: &Path, base_height: u64) -> Result<Self, StoreError> {
        fs_ok(dir)?;
        let mut conn = open_sqlite(&dir.join("chain.sqlite"))?;
        crate::store::migrations::migrate(&conn)?;

        // P6-X82b (X82 review F1): the row seeding, the pending-marker
        // delete and the base write land in ONE transaction — a kill
        // mid-open then leaves either the pre-open state or the full
        // post-open state, never rows without a base (the shape that
        // left the next open uninitialised before), and never a
        // partially seeded row table (the older partial-rows case).
        // Immediate: a write by another connection waits, and can't make the
        // rows read here too old to write after.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(StoreError::Sql)?;
        let rows = crate::store::headers_dat::read_checkpoint_rows(&tx)?;
        if rows.is_empty() {
            let seed = CheckpointTable::load(checkpoints::MAINNET)?;
            for cp in seed.as_slice() {
                crate::store::headers_dat::persist_checkpoint_row(&tx, cp)?;
            }
        }
        // Rows that don't validate leave the store as it was.
        let table = CheckpointTable::load(&crate::store::headers_dat::read_checkpoint_rows(&tx)?)?;
        // P6-X45d: a cold start sets the base itself, so no extension
        // swap's pending marker may outlive it and move the base later.
        crate::store::headers_dat::del_meta(&tx, crate::store::headers_dat::EXTEND_PENDING_KEY)?;
        crate::store::headers_dat::set_meta(&tx, "base_height", &base_height.to_string())?;
        tx.commit().map_err(StoreError::Sql)?;

        let dat = HeadersDat::open(dir, base_height, 1_024)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            conn,
            dat,
            checkpoints: table,
        })
    }

    /// The persisted, validated checkpoint table.
    pub fn checkpoint_table(&self) -> &CheckpointTable {
        &self.checkpoints
    }

    /// The lowest pinned ChainLock height this store knows (P6-A2k): the
    /// prune's keep floors must stay at or below it, or the pin's block
    /// would no longer verify. `None` when nothing is pinned.
    #[must_use]
    pub fn min_chainlock_height(&self) -> Option<u64> {
        let mut stmt = self
            .conn
            .prepare("SELECT MIN(height) FROM chainlocks")
            .ok()?;
        let min: Option<i64> = stmt.query_row((), |r| r.get(0)).ok()?;
        min.filter(|&h| h >= 0).map(|h| h as u64)
    }

    /// Persist one loaded checkpoint row (upsert by height) and reload the
    /// validated table. Re-validation runs on every load — a row that fails
    /// it yields a typed error even if it was written earlier.
    pub fn persist_checkpoint(&mut self, cp: Checkpoint) -> Result<(), StoreError> {
        crate::store::headers_dat::persist_checkpoint_row(&self.conn, &cp)?;
        let rows = crate::store::headers_dat::read_checkpoint_rows(&self.conn)?;
        self.checkpoints = CheckpointTable::load(&rows)?;
        Ok(())
    }

    /// Append a connected header as the next dense record in `headers.dat`
    /// (prev-link verified) and return the height it was written at.
    pub fn append(&mut self, header: &BlockHeader) -> Result<u64, StoreError> {
        let h = self.dat.append(header)?;
        Ok(h)
    }

    /// Read a stored header back (`None` outside the written range).
    pub fn read_header(&mut self, height: u64) -> Option<BlockHeader> {
        self.dat.read_at(height)
    }

    /// Deliberate truncate (A5-1-ER F3): roll the store back below
    /// `drop_from` — the lowest height that failed audit — so the tip sits
    /// just below it. The base record is never dropped. Returns the new
    /// tip height (`None` when the store is empty). See
    /// [`HeadersDat::truncate_below`] for the crash-safety contract; the
    /// rollback lands on the next flush (`close`).
    pub fn truncate_below(&mut self, drop_from: u64) -> Option<u64> {
        self.dat.truncate_below(drop_from)
    }

    /// Verify the prev links of the whole `headers.dat` after a reopen
    /// (corrupted link byte → [`StoreError::BrokenLink`]).
    pub fn check_links(&mut self) -> Result<(), StoreError> {
        self.dat.check_links()
    }

    /// Build in-memory chain state over the stored headers: seed the
    /// persisted checkpoint table (genesis included), then connect every
    /// stored header in order.
    ///
    /// The work floor is enforced while connecting — a stored branch below
    /// the `nMinimumChainWork` height fails with a typed [`ChainError`].
    pub fn build_chain(&mut self) -> Result<HeaderChain, ChainError> {
        let mut chain = HeaderChain::new();
        chain.seed_table(&self.checkpoints)?;
        let base = self.dat.base_height();
        let tip = match self.dat.tip_height() {
            Some(t) => t,
            None => return Ok(chain),
        };
        for h in base..=tip {
            match self.dat.read_at(h) {
                Some(hdr) => {
                    chain.connect(&hdr)?;
                }
                None => {
                    return Err(ChainError::UnknownNode {
                        hash: rl_primitives::block::BlockHash::ZERO,
                    });
                }
            }
        }
        Ok(chain)
    }

    /// Close: flush the records buffer and the database.
    pub fn close(&mut self) -> Result<(), StoreError> {
        self.dat.flush()?;
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(StoreError::Sql)?;
        Ok(())
    }
}

fn fs_ok(dir: &Path) -> Result<(), StoreError> {
    std::fs::create_dir_all(dir).map_err(StoreError::Io)
}

fn open_sqlite(path: &Path) -> Result<Connection, StoreError> {
    Connection::open(path).map_err(StoreError::Sql)
}

/// Re-export the checkpoint helpers under the store namespace.
pub use checkpoints::header_window_root;

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-X100 (G3, X82b review item 3): `open_cold` re-validates the
    /// checkpoint table BEFORE the transaction commits the base write.
    /// A row that does not validate (a wrong Core hash) in a store with
    /// no base row must fail the open AND leave `base_height` absent —
    /// a failed cold open must not stamp a base over an unverifiable
    /// table (that shape would hand the next open a base with a table
    /// it cannot trust). Red with the validation moved after the commit.
    #[test]
    fn a_nonvalidating_table_keeps_open_cold_baseless() {
        let dir = std::env::temp_dir().join(format!("rl-x100-open-cold-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("create the dir");

        // Seed a valid store, then break the 61900 row's hash and drop
        // the base row: rows that do not validate, no base.
        {
            let mut s = Store::open_cold(&dir, 5145).expect("seed the store");
            s.close().expect("close the seed");
            let conn = Connection::open(dir.join("chain.sqlite")).expect("reopen");
            conn.execute(
                "UPDATE checkpoints SET hash = ?1 WHERE height = 61900",
                rusqlite::params![vec![0xABu8; 32]],
            )
            .expect("corrupt the 61900 row");
            conn.execute(
                "DELETE FROM meta WHERE key = 'base_height'",
                rusqlite::params![],
            )
            .expect("drop the base row");
        }

        // The cold open fails on the hash mismatch ...
        let err =
            Store::open_cold(&dir, 1234).expect_err("an unverifiable table fails the cold open");
        match err {
            StoreError::CheckpointHashMismatch { height } => assert_eq!(height, 61900),
            other => panic!("expected a checkpoint hash mismatch, got {other:?}"),
        }

        // ... and it must NOT have stamped a base: the base row is
        // still absent afterwards.
        let conn = Connection::open(dir.join("chain.sqlite")).expect("reopen");
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key = 'base_height'",
                rusqlite::params![],
                |r| r.get(0),
            )
            .expect("count the base row");
        assert_eq!(n, 0, "base_height is NOT there after the failed open");
        std::fs::remove_dir_all(&dir).ok();
    }
}
