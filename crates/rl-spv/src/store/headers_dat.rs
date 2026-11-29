//! `headers.dat`: the 80-byte header records (PLAN §4.6).
//!
//! Layout: a file of [`RECORD_SIZE`] (80) byte records, record `i` holding
//! the header at `store_base_height + i`. The whole file is kept in a
//! byte-addressable buffer (the mmap the plan asks for, minus the syscall —
//! see the ERRATA entry: no memmap2 version offers a *safe* read-write
//! file mapping, and AGENTS.md rule 4 confines raw code to the ghostrider
//! FFI module); [`HeadersDat::flush`] writes the dirty tail back and syncs
//! it. The on-disk length is exactly the written record count: headroom
//! beyond the data lives in the buffer only (`open` and `append` grow the
//! buffer, never the file), and a kill, crash or power loss therefore
//! leaves either the previous flush's file (valid) or one with a zero
//! tail — never zero records the next open would trust.
//!
//! Defence in depth at open (P6-H1): [`HeadersDat::open`] walks back from
//! the last record and drops trailing records that are all zero bytes, or
//! whose `prev_block` is not the hash of the record below — leftovers of
//! builds that pre-grew the file, of torn flushes, and of mid-file
//! corruption (chain state is a disposable cache; the driver re-fetches
//! what was dropped). The file is truncated to what survives and one
//! stderr line is printed. If record 0 itself is all zero the store opens
//! empty, and the caller's cold-start path re-seeds the base (the
//! warm-window top-up re-adds the checkpoint's pre-headers).
//!
//! The base height lives in `chain.sqlite` (`meta`); a stale `headers.dat`
//! therefore never gets silently mis-indexed — the base comes from the
//! database, not the file. Chain state is a disposable cache (PLAN §4.3):
//! deleting `chain/` must always be safe (the cold-open path, proven in
//! `tests/store_roundtrip.rs`).
//!
//! Integrity: every append checks the **prev link** against the last stored
//! record ([`StoreError::BrokenLink`]), and [`HeadersDat::check_links`]
//! re-verifies the whole file after a reopen — a corrupted link byte is a
//! typed error, never a panic.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use crate::store::checkpoints::Checkpoint;
use crate::store::error::StoreError;
use crate::store::{RECORD_SIZE, U256};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash256;

/// An open `headers.dat` plus its indexing context.
#[derive(Debug)]
pub struct HeadersDat {
    /// Backing file (used to write the dirty tail back on flush).
    file: File,
    /// The whole file as records, in memory (byte-addressable like an mmap;
    /// see the module docs for why this is a buffer instead of a mapping).
    buf: Vec<u8>,
    /// Earliest offset that has been modified since the last flush.
    flush_from: usize,
    /// Path of the backing file.
    path: std::path::PathBuf,
    /// Height of record 0.
    base_height: u64,
    /// Number of valid records currently written.
    count: u64,
}

impl HeadersDat {
    /// Open (creating if needed) the `headers.dat` inside `dir`, anchored at
    /// `base_height`.
    ///
    /// Pre-existing data is validated: the file size must be a whole number
    /// of 80-byte records (otherwise [`StoreError::TruncatedRecord`]), and
    /// the torn-tail repair runs (P6-H1) — trailing records that are all
    /// zero bytes, or whose `prev_block` is not the hash of the record
    /// below, are dropped and the file is truncated to what survives
    /// (one stderr line when anything is dropped). `initial_records`
    /// reserves headroom beyond the existing content **in the in-memory
    /// buffer only**: the on-disk file never runs ahead of the written
    /// records, so a kill between a `set_len` and a `sync_data` can never
    /// leave zero records behind for the next open to count.
    pub fn open(dir: &Path, base_height: u64, initial_records: u64) -> Result<Self, StoreError> {
        fs::create_dir_all(dir).map_err(StoreError::Io)?;
        let path = dir.join("headers.dat");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Never truncate: this path also reopens an existing
            // `headers.dat` whose records must be preserved and validated.
            .truncate(false)
            .open(&path)
            .map_err(StoreError::Io)?;
        let existing = file.metadata().map_err(StoreError::Io)?.len();
        let rem = existing % RECORD_SIZE;
        if rem != 0 {
            return Err(StoreError::TruncatedRecord {
                file_len: existing,
                rem,
            });
        }
        let mut buf = vec![0u8; existing as usize];
        file.seek(SeekFrom::Start(0)).map_err(StoreError::Io)?;
        file.read_exact(&mut buf).map_err(StoreError::Io)?;
        let count = repair_torn_tail(&buf, base_height);
        if count < existing / RECORD_SIZE {
            let dropped = existing / RECORD_SIZE - count;
            file.set_len(count * RECORD_SIZE).map_err(StoreError::Io)?;
            file.sync_data().map_err(StoreError::Io)?;
            if count == 0 {
                eprintln!(
                    "headers.dat: dropped {dropped} torn record(s); store opens empty — \
                     cold start reseeds from base {base_height}"
                );
            } else {
                eprintln!(
                    "headers.dat: dropped {dropped} torn record(s) above height {}",
                    base_height.saturating_add(count).saturating_sub(1)
                );
            }
        }
        // Headroom beyond the written records lives in the buffer only —
        // the backing file is extended by `flush` writing the dirty tail,
        // never ahead of the data (P6-H1).
        let target_len = (initial_records.max(count)) * RECORD_SIZE;
        buf.resize(target_len as usize, 0);
        Ok(Self {
            file,
            buf,
            flush_from: target_len as usize,
            path,
            base_height,
            count,
        })
    }

    /// The path of the backing file.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The height of record 0.
    pub fn base_height(&self) -> u64 {
        self.base_height
    }

    /// Number of records written so far.
    pub fn len(&self) -> u64 {
        self.count
    }

    /// Whether no records are written yet.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The height covered by the last record (`None` when empty).
    pub fn tip_height(&self) -> Option<u64> {
        // `then_some`'s argument evaluates eagerly, so the `count > 0` guard
        // below would still underflow at `count == 0`; branch instead.
        match self.count {
            0 => None,
            _ => Some(self.base_height + self.count - 1),
        }
    }

    /// Append a header as the next dense record.
    ///
    /// The append height is implied (dense file): `base_height` when empty,
    /// else `tip + 1`. Two typed checks run first:
    /// - an explicit `height` argument that does not equal the implied one
    ///   is [`StoreError::UnknownHeight`];
    /// - the header's `prev_block` must equal the hash of the last stored
    ///   record (and for a base-0 store, the first record's prev must be
    ///   null) — a mismatch is [`StoreError::BrokenLink`].
    ///
    /// Returns the height the header was written at.
    pub fn append(&mut self, header: &BlockHeader) -> Result<u64, StoreError> {
        let height = match self.tip_height() {
            None => self.base_height,
            Some(t) => t + 1,
        };
        self.check_link(height, header)?;
        let buf = encode_header(header)?;
        let off = (self.count as usize) * (RECORD_SIZE as usize);
        if off + RECORD_SIZE as usize > self.buf.len() {
            // Beyond the headroom in the buffer: double the buffer only
            // (P6-H1). The backing file is extended by `flush` writing the
            // dirty tail — its on-disk length never runs ahead of the data.
            let new_len = (self.count as usize * 2 * (RECORD_SIZE as usize))
                .max(off + (RECORD_SIZE as usize));
            self.buf.resize(new_len, 0);
        }
        self.buf[off..off + RECORD_SIZE as usize].copy_from_slice(&buf);
        if off < self.flush_from {
            self.flush_from = off;
        }
        self.count += 1;
        Ok(height)
    }

    /// Verify `header` may be stored at `height` (prev-link check only;
    /// callers own the height arithmetic).
    fn check_link(&mut self, height: u64, header: &BlockHeader) -> Result<(), StoreError> {
        if height < self.base_height || (self.count > 0 && height != self.base_height + self.count)
        {
            return Err(StoreError::UnknownHeight {
                height,
                base: self.base_height,
                len: self.count,
            });
        }
        // Normalize the wire-ordered `prev_block` to display byte order
        // (see `crate::chain::hashes`) before comparing: `last_hash` below is
        // the display-order `BlockHeader::hash()` value.
        let prev = header.prev_block;
        if self.count == 0 {
            if self.base_height == 0 && prev != BlockHash::ZERO {
                return Err(StoreError::BrokenLink {
                    expected: BlockHash::ZERO,
                    got: prev,
                });
            }
            return Ok(());
        }
        // Link against the last stored record.
        let last = self.read_at(self.base_height + self.count - 1);
        let last_hash = last.map(|h| h.hash()).ok_or(StoreError::CorruptRecord {
            height: self.base_height + self.count - 1,
            reason: "last record does not decode",
        })?;
        if prev != last_hash {
            return Err(StoreError::BrokenLink {
                expected: last_hash,
                got: prev,
            });
        }
        Ok(())
    }

    /// Re-verify the whole file after a reopen: every record must decode,
    /// and (except the base record) its `prev_block` must equal the hash of
    /// the record below it. A corrupted link byte yields
    /// [`StoreError::BrokenLink`] (or [`StoreError::CorruptRecord`] for an
    /// undecodable record) — typed, never a panic.
    pub fn check_links(&mut self) -> Result<(), StoreError> {
        let mut prev_hash: Option<BlockHash> = None;
        for idx in 0..self.count {
            let height = self.base_height + idx;
            let raw = match self.raw_at(height) {
                Some(r) => r,
                None => break,
            };
            let rec = BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|_| {
                StoreError::CorruptRecord {
                    height,
                    reason: "record does not decode",
                }
            })?;
            let h = rec.hash();
            let prev = rec.prev_block;
            match prev_hash {
                Some(p) if p != prev => {
                    return Err(StoreError::BrokenLink {
                        expected: p,
                        got: prev,
                    });
                }
                None if self.base_height == 0 && prev != BlockHash::ZERO => {
                    return Err(StoreError::BrokenLink {
                        expected: BlockHash::ZERO,
                        got: prev,
                    });
                }
                _ => {}
            }
            prev_hash = Some(h);
        }
        Ok(())
    }

    /// Read the decoded header record at `height` (`None` outside the
    /// written range).
    pub fn read_at(&mut self, height: u64) -> Option<BlockHeader> {
        let raw = self.raw_at(height)?;
        BlockHeader::decode(&mut Decoder::new(&raw)).ok()
    }

    /// The raw 80 bytes of the record at `height`.
    pub fn raw_at(&self, height: u64) -> Option<[u8; 80]> {
        if height < self.base_height {
            return None;
        }
        let idx = height - self.base_height;
        if idx >= self.count {
            return None;
        }
        let off = (idx as usize) * (RECORD_SIZE as usize);
        let mut out = [0u8; 80];
        out.copy_from_slice(&self.buf[off..off + RECORD_SIZE as usize]);
        Some(out)
    }

    /// All stored records, exactly as written (record 0 = `base_height`).
    /// The downward extension finalizer appends these bytes to the temp
    /// file before renaming it over the dat.
    #[must_use]
    pub fn raw_records(&self) -> &[u8] {
        &self.buf[..(self.count as usize) * (RECORD_SIZE as usize)]
    }

    /// The raw record bytes from `from_height` through the tip (the
    /// prune's staging payload — P6-A2k). An error when `from_height` is
    /// below the store's base.
    pub fn raw_tail(&self, from_height: u64) -> Result<&[u8], StoreError> {
        if from_height < self.base_height {
            return Err(StoreError::CorruptRecord {
                height: from_height,
                reason: "raw tail starts below the store's base",
            });
        }
        let off = ((from_height - self.base_height) as usize) * (RECORD_SIZE as usize);
        Ok(&self.buf[off..(self.count as usize) * (RECORD_SIZE as usize)])
    }

    /// Verify a suffix of the file (P6-A2k): every record from
    /// `from_height` through the tip decodes, and its `prev_block` equals
    /// the hash of the record below it — including the first record's
    /// parent link when that parent sits inside the store. The prune
    /// runs this before swapping in the pruned layout, so a corrupt tail
    /// is surfaced (typed, never a panic) instead of being kept.
    pub fn verify_tail(&self, from_height: u64) -> Result<(), StoreError> {
        let from = from_height.max(self.base_height);
        let mut prev_hash: Option<BlockHash> = if from > self.base_height {
            let raw = self.raw_at(from - 1).ok_or(StoreError::CorruptRecord {
                height: from - 1,
                reason: "parent record missing",
            })?;
            let rec = BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|_| {
                StoreError::CorruptRecord {
                    height: from - 1,
                    reason: "parent record does not decode",
                }
            })?;
            Some(rec.hash())
        } else {
            None
        };
        let start_idx = from - self.base_height;
        for idx in start_idx..self.count {
            let height = self.base_height + idx;
            let raw = self.raw_at(height).ok_or(StoreError::CorruptRecord {
                height,
                reason: "record missing",
            })?;
            let rec = BlockHeader::decode(&mut Decoder::new(&raw)).map_err(|_| {
                StoreError::CorruptRecord {
                    height,
                    reason: "record does not decode",
                }
            })?;
            if let Some(p) = prev_hash
                && p != rec.prev_block
            {
                return Err(StoreError::BrokenLink {
                    expected: p,
                    got: rec.prev_block,
                });
            }
            prev_hash = Some(rec.hash());
        }
        Ok(())
    }

    /// Deliberate truncate (A5-1-ER F3): drop every record at or above
    /// `drop_from` — the lowest height that failed background PoW audit —
    /// so the tip sits just below the failed height. A failed header is
    /// Audit class (below the tip window), so it cleared the synchronous
    /// gate and is already stored; without this rollback the next run
    /// resumes from the stored tip and the bad-PoW prefix poisons the
    /// store for good (the ban stops the peer, not the data). The base
    /// record (`base_height`) is never dropped — a roll-back below it
    /// clamps to it.
    ///
    /// Crash-safe under the existing flush/close rules: the tip is
    /// recorded only by the file length (the record count), and
    /// [`HeadersDat::flush`] always truncates the on-disk file back to
    /// `count` records — so the truncation lands on the next flush (the
    /// driver's `close`, which `SyncDriver::run` performs on every exit).
    /// A crash before the flush recovers the pre-truncate state: the
    /// failed headers are simply audited and truncated again. Never
    /// corrupt.
    ///
    /// Returns the new tip height (`None` when the store is empty).
    pub fn truncate_below(&mut self, drop_from: u64) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let keep = (drop_from.saturating_sub(self.base_height))
            .min(self.count)
            .max(1);
        if keep < self.count {
            self.count = keep;
            // Defensive hygiene: zero the dropped region so stale bytes can
            // never be mistaken for data (appends overwrite whole records
            // and `flush` truncates the file anyway; a zeroed tail also
            // keeps any buffer-level debugging honest).
            let end = (keep as usize) * (RECORD_SIZE as usize);
            self.buf[end..].fill(0);
        }
        self.tip_height()
    }

    /// Write the dirty tail of the buffer back to the file and sync it,
    /// then shrink the file to `count` records if the count went down
    /// (a `truncate_below` since the last flush) — and sync again (P6-H1).
    ///
    /// The on-disk file is left exactly `count` records. Because the file
    /// is only ever extended by writing real records (never `set_len` ahead
    /// of them), a kill at any point leaves either the previous flush's
    /// file — valid — or one with a zero tail that [`HeadersDat::open`]'s
    /// repair drops.
    pub fn flush(&mut self) -> Result<(), StoreError> {
        let end = self.count as usize * RECORD_SIZE as usize;
        debug_assert!(end <= self.buf.len());
        if self.flush_from < end {
            self.file
                .seek(SeekFrom::Start(self.flush_from as u64))
                .map_err(StoreError::Io)?;
            self.file
                .write_all(&self.buf[self.flush_from..end])
                .map_err(StoreError::Io)?;
            self.file.sync_data().map_err(StoreError::Io)?;
        }
        self.flush_from = self.buf.len();
        if self.file.metadata().map_err(StoreError::Io)?.len() > end as u64 {
            self.file.set_len(end as u64).map_err(StoreError::Io)?;
            self.file.sync_data().map_err(StoreError::Io)?;
        }
        Ok(())
    }
}

fn encode_header(h: &BlockHeader) -> Result<[u8; 80], StoreError> {
    let mut e = Encoder::new();
    h.encode(&mut e).map_err(StoreError::Encode)?;
    let v = e.finish();
    if v.len() != RECORD_SIZE as usize {
        return Err(StoreError::RecordSizeMismatch {
            got: v.len(),
            expected: RECORD_SIZE,
        });
    }
    let mut out = [0u8; 80];
    out.copy_from_slice(&v);
    Ok(out)
}

fn decode_record(raw: &[u8]) -> Option<BlockHeader> {
    BlockHeader::decode(&mut Decoder::new(raw)).ok()
}

/// Torn-tail repair at open (P6-H1): walk back from the last record and
/// drop trailing records that are all zero bytes, or whose `prev_block`
/// is not the hash of the record below. Covers files written by older
/// builds (a pre-grown zero tail), files torn by a kill or power loss in
/// a `flush`, and mid-file corruption — a linkage break at any record is
/// treated as a torn tail: everything at or above the break is dropped
/// and the driver re-fetches it (chain state is a disposable cache, PLAN
/// §4.3); the pre-fix behaviour — a permanent "linkage broken" loop the
/// fork probe could never recover — is exactly the bug this repairs.
/// After the walk the surviving prefix is consistent for any realistic
/// corruption pattern: a corrupt record makes its child fail the hash
/// check, and an undecodable parent fails its child the same way
/// (escaping would need a second preimage collision). [`HeadersDat::check_links`]
/// remains the belt-and-braces re-verification for callers.
///
/// Bounded by the whole file: an all-zero record costs one 80-byte
/// compare (no hashing), a non-zero dropped record one SHA-256d each —
/// for the real-world 14,831-record shape the walk is sub-millisecond.
fn repair_torn_tail(buf: &[u8], base_height: u64) -> u64 {
    let total = (buf.len() / (RECORD_SIZE as usize)) as u64;
    let mut keep = total;
    while keep > 0 {
        let idx = (keep - 1) as usize;
        let off = idx * (RECORD_SIZE as usize);
        let raw = &buf[off..off + (RECORD_SIZE as usize)];
        if raw.iter().all(|&b| b == 0) {
            // A zero record decodes to a "header" nothing links to: it is
            // torn headroom, never data.
            keep -= 1;
            continue;
        }
        if idx == 0 {
            // Record 0 has no parent inside the store; only a base-0
            // store pins it to the null hash.
            if base_height == 0
                && decode_record(raw).is_some_and(|h| h.prev_block != BlockHash::ZERO)
            {
                return 0;
            }
            break;
        }
        let parent_off = (idx - 1) * (RECORD_SIZE as usize);
        let parent = &buf[parent_off..parent_off + (RECORD_SIZE as usize)];
        let parent_hash = match decode_record(parent) {
            Some(h) => h.hash(),
            None => {
                keep -= 1;
                continue;
            }
        };
        match decode_record(raw) {
            Some(h) if h.prev_block == parent_hash => break,
            _ => keep -= 1,
        }
    }
    keep
}

/// Persist one checkpoint row into the `checkpoints` table (upsert by
/// height). Called by [`crate::store::Store::persist_checkpoint`].
pub(crate) fn persist_checkpoint_row(
    conn: &rusqlite::Connection,
    cp: &Checkpoint,
) -> Result<(), StoreError> {
    let hash: Vec<u8> = cp.hash.as_bytes().to_vec();
    let mroot: Vec<u8> = cp.merkle_root.as_bytes().to_vec();
    let work: Vec<u8> = cp.chainwork.to_be_bytes::<32>().to_vec();
    conn.execute(
        "INSERT INTO checkpoints (height, hash, nbits, time, chainwork, merkle_root)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(height) DO UPDATE SET
           hash = excluded.hash,
           nbits = excluded.nbits,
           time = excluded.time,
           chainwork = excluded.chainwork,
           merkle_root = excluded.merkle_root",
        rusqlite::params![cp.height as i64, hash, cp.nbits, cp.time, work, mroot],
    )
    .map_err(StoreError::Sql)?;
    Ok(())
}

/// Read every persisted checkpoint row, ascending by height.
pub(crate) fn read_checkpoint_rows(
    conn: &rusqlite::Connection,
) -> Result<Vec<Checkpoint>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT height, hash, nbits, time, chainwork, merkle_root
             FROM checkpoints ORDER BY height ASC",
        )
        .map_err(StoreError::Sql)?;
    let rows = stmt
        .query_map([], |row| {
            let height: i64 = row.get(0)?;
            let hash: Vec<u8> = row.get(1)?;
            let nbits: u32 = row.get(2)?;
            let time: u32 = row.get(3)?;
            let work: Vec<u8> = row.get(4)?;
            let mroot: Vec<u8> = row.get(5)?;
            Ok((height as u64, hash, nbits, time, work, mroot))
        })
        .map_err(StoreError::Sql)?;
    let mut out = Vec::new();
    for r in rows {
        let (height, hash, nbits, time, work, mroot) = r.map_err(StoreError::Sql)?;
        if hash.len() != 32 || mroot.len() != 32 || work.len() != 32 {
            return Err(StoreError::CorruptRecord {
                height,
                reason: "checkpoint row of wrong width",
            });
        }
        let mut h = [0u8; 32];
        let mut mr = [0u8; 32];
        let mut w = [0u8; 32];
        h.copy_from_slice(&hash);
        mr.copy_from_slice(&mroot);
        w.copy_from_slice(&work);
        out.push(Checkpoint {
            height,
            hash: Hash256::from_stored(h),
            nbits,
            time,
            chainwork: U256::from_be_bytes(w),
            merkle_root: Hash256::from_stored(mr),
        });
    }
    Ok(out)
}

/// Upsert a `meta` key/value pair.
pub(crate) fn set_meta(
    conn: &rusqlite::Connection,
    key: &str,
    value: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )
    .map_err(StoreError::Sql)?;
    Ok(())
}

/// Delete a `meta` key (nothing to do when absent).
pub(crate) fn del_meta(conn: &rusqlite::Connection, key: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM meta WHERE key = ?1", rusqlite::params![key])
        .map_err(StoreError::Sql)?;
    Ok(())
}

/// Read a `meta` value (`None` when absent). Swallows SQL errors —
/// kept for the callers that only want the value or nothing. A reader
/// that must distinguish a damaged table from an absent key uses
/// [`get_meta_strict`].
pub(crate) fn get_meta(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        rusqlite::params![key],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// P6-X82 (X45d review C8): read a `meta` value, surfacing SQL errors
/// instead of swallowing them ([`get_meta`]). `Ok(None)` when absent.
pub(crate) fn get_meta_strict(
    conn: &rusqlite::Connection,
    key: &str,
) -> Result<Option<String>, StoreError> {
    match conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        rusqlite::params![key],
        |row| row.get::<_, String>(0),
    ) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(StoreError::Sql(e)),
    }
}

// ── Downward extension (Fable 016 / PLAN §5.4) ────────────────────────
//
// A wallet that needs history below the store's base extends the dat
// DOWN to an older checkpoint: verified records `[a..b)` are built in a
// temp file while the live store keeps running at its base `b`, then the
// temp file is atomically renamed over `headers.dat` and the new base is
// committed to the meta. A crash at any point leaves a usable store
// (see [`finish_extension`] for the ordering contract), and the temp
// file makes the next attempt resume where this one stopped.

/// The temp file name an in-flight downward extension builds in before
/// replacing `headers.dat`.
pub const EXTEND_TMP_FILE: &str = "headers.dat.extend-tmp";
/// P5-FX-016f: the staging file of a window-carrying extension/rebuild
/// (the temp file itself can only hold the fetched `[a..b)` prefix, but
/// the final dat also gains the 60-record window below `a`).
pub const EXTEND_FINAL_FILE: &str = "headers.dat.extend-final";

/// The temp file's path inside a store directory.
#[must_use]
pub fn extend_tmp_path(dir: &Path) -> std::path::PathBuf {
    dir.join(EXTEND_TMP_FILE)
}

fn decode_header_bytes(bytes: &[u8]) -> Result<BlockHeader, StoreError> {
    let mut d = Decoder::new(bytes);
    BlockHeader::decode(&mut d).map_err(StoreError::Decode)
}

/// Append already-verified 80-byte header records to the extension temp
/// file, fsyncing after each batch so a crash never loses a verified
/// batch.
pub fn append_extension_records(dir: &Path, records: &[BlockHeader]) -> Result<(), StoreError> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(extend_tmp_path(dir))
        .map_err(StoreError::Io)?;
    for r in records {
        f.write_all(&encode_header(r)?).map_err(StoreError::Io)?;
    }
    f.sync_data().map_err(StoreError::Io)?;
    Ok(())
}

/// P6-X45b (X52b review C3): cut the extension temp file back to its
/// first `keep` records (fsynced) and return the last ≤ 61 of them in
/// stored order. The records past `keep` passed linkage and the diffbits
/// gate only; the fetch found them not to lead to the next checkpoint
/// row (`live::extend_headers`). `keep` is at least 1 (the anchor) and
/// at most the file's whole records: anything else is a typed error and
/// the file is left alone.
pub fn rewind_extension_records(dir: &Path, keep: u64) -> Result<Vec<BlockHeader>, StoreError> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(extend_tmp_path(dir))
        .map_err(StoreError::Io)?;
    let whole = f.metadata().map_err(StoreError::Io)?.len() / RECORD_SIZE;
    if keep == 0 || keep > whole {
        return Err(StoreError::CorruptRecord {
            height: keep,
            reason: "extension temp file does not hold the rewind point",
        });
    }
    f.set_len(keep * RECORD_SIZE).map_err(StoreError::Io)?;
    f.sync_data().map_err(StoreError::Io)?;
    let from = keep.saturating_sub(61);
    f.seek(SeekFrom::Start(from * RECORD_SIZE))
        .map_err(StoreError::Io)?;
    let mut data = vec![0u8; ((keep - from) * RECORD_SIZE) as usize];
    f.read_exact(&mut data).map_err(StoreError::Io)?;
    data.chunks_exact(RECORD_SIZE as usize)
        .map(decode_header_bytes)
        .collect()
}

/// P6-X45c (X45b review C8): [`rewind_extension_records`] for a rewind
/// to a checkpoint row. The record the cut would keep last (record
/// `keep - 1`) must hash to `row_hash`; it is read BEFORE anything is
/// cut. When it does not, the temp file cannot be resumed from that row
/// (a cut would leave the next attempt a cursor no peer links to), so
/// the whole temp file is deleted and a typed error returned: the next
/// pass starts the extension again from its anchor.
pub fn rewind_extension_to_row(
    dir: &Path,
    keep: u64,
    row_hash: BlockHash,
) -> Result<Vec<BlockHeader>, StoreError> {
    let path = extend_tmp_path(dir);
    let kept_last = {
        let mut f = File::open(&path).map_err(StoreError::Io)?;
        let whole = f.metadata().map_err(StoreError::Io)?.len() / RECORD_SIZE;
        if keep == 0 || keep > whole {
            return Err(StoreError::CorruptRecord {
                height: keep,
                reason: "extension temp file does not hold the rewind point",
            });
        }
        f.seek(SeekFrom::Start((keep - 1) * RECORD_SIZE))
            .map_err(StoreError::Io)?;
        let mut b = [0u8; RECORD_SIZE as usize];
        f.read_exact(&mut b).map_err(StoreError::Io)?;
        decode_header_bytes(&b)
    };
    if !kept_last.is_ok_and(|h| h.hash() == row_hash) {
        fs::remove_file(&path).map_err(StoreError::Io)?;
        sync_dir(dir)?;
        return Err(StoreError::CorruptRecord {
            height: keep,
            reason: "extension temp file's record at the rewind row is not the checkpoint row (temp file deleted)",
        });
    }
    rewind_extension_records(dir, keep)
}

/// P6-X45c (X45b review C3): does a completed extension prefix link to
/// the store it is about to be joined with? `current` is the store's
/// record bytes (record 0 = the old base `b`); the temp file's record
/// `prefix_records - 1` is the header at `b - 1`. `true` when record 0's
/// `prev_block` is that header's hash. The stretch between the last
/// checkpoint row below `b` and `b - 1` is committed to by nothing else.
/// A temp file shorter than the prefix, or an empty `current`, is a
/// typed error.
pub fn extension_prefix_links(
    dir: &Path,
    current: &[u8],
    prefix_records: u64,
) -> Result<bool, StoreError> {
    let short = StoreError::CorruptRecord {
        height: prefix_records,
        reason: "extension temp file shorter than its fetched prefix",
    };
    if prefix_records == 0 {
        return Err(short);
    }
    let Some(base) = current.get(..RECORD_SIZE as usize) else {
        return Err(StoreError::CorruptRecord {
            height: prefix_records,
            reason: "the store holds no base record to link the extension to",
        });
    };
    let base = decode_header_bytes(base)?;
    let mut f = File::open(extend_tmp_path(dir)).map_err(StoreError::Io)?;
    if f.metadata().map_err(StoreError::Io)?.len() / RECORD_SIZE < prefix_records {
        return Err(short);
    }
    f.seek(SeekFrom::Start((prefix_records - 1) * RECORD_SIZE))
        .map_err(StoreError::Io)?;
    let mut b = [0u8; RECORD_SIZE as usize];
    f.read_exact(&mut b).map_err(StoreError::Io)?;
    Ok(decode_header_bytes(&b)?.hash() == base.prev_block)
}

/// Read an in-flight extension's progress from its temp file.
///
/// The temp file holds verified records `[a..start)` (`a` the anchor —
/// the target checkpoint's height). A trailing partial record left by a
/// crash mid batch-write is truncated back to whole records. Returns
/// `(start, window, cursor)`:
/// - `start` — the first height a fresh fetch must request (`a + n`);
/// - `window` — up to the last 61 records in stored order (oldest first,
///   the direct parent of `start` last), ready as the difficulty window;
/// - `cursor` — the hash of the record at `start - 1` (the getheaders
///   locator for the resumed fetch).
///
/// `None` when no temp file exists or it is empty: a fresh extension
/// starts by fetching the anchor at `a`. `anchor_hash` must be the
/// checkpoint-row hash at `a` (genesis when `a == 0`).
///
/// P6-X45c fix round (X45c review C9): a temp file whose record 0 is
/// not that anchor belongs to another extension (a restore with another
/// birthday resolved the cover to another row while the first extension
/// was unfinished). It is deleted and `None` returned: the extension
/// starts fresh at `a`. Before, this was a typed error on every pass
/// and the extension stayed stuck until the file was removed by hand.
pub fn read_extension_progress(
    dir: &Path,
    a: u64,
    anchor_hash: BlockHash,
) -> Result<Option<(u64, Vec<BlockHeader>, BlockHash)>, StoreError> {
    let path = extend_tmp_path(dir);
    if !path.exists() {
        return Ok(None);
    }
    // P6-X45c (X45b review C7): opened for writing too. `set_len` on a
    // read-only handle fails, and a partial record then failed every
    // resume until the file was deleted by hand.
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(StoreError::Io)?;
    let size = f.metadata().map_err(StoreError::Io)?.len();
    let whole = size / RECORD_SIZE;
    if whole * RECORD_SIZE != size {
        // Crash mid batch-write: truncate the partial record.
        f.set_len(whole * RECORD_SIZE).map_err(StoreError::Io)?;
        f.sync_data().map_err(StoreError::Io)?;
    }
    if whole == 0 {
        return Ok(None);
    }
    let mut data = vec![0u8; (whole * RECORD_SIZE) as usize];
    f.read_exact(&mut data).map_err(StoreError::Io)?;
    let rec = |i: u64| -> Result<BlockHeader, StoreError> {
        let off = (i as usize) * (RECORD_SIZE as usize);
        let mut b = [0u8; RECORD_SIZE as usize];
        b.copy_from_slice(&data[off..off + RECORD_SIZE as usize]);
        decode_header_bytes(&b)
    };
    // Record 0 must be the anchor (its row hash was checked at fetch
    // time): a mismatch means this temp file belongs to another
    // extension. It is not resumed; it is deleted, and the caller
    // starts fresh (P6-X45c fix round, C9).
    if !rec(0).is_ok_and(|h| h.hash() == anchor_hash) {
        drop(f);
        fs::remove_file(&path).map_err(StoreError::Io)?;
        sync_dir(dir)?;
        return Ok(None);
    }
    // P6-X82 (X45c-d1 review C4): the resume looks past record 0 —
    // every record must link to its predecessor (record 0's hash is
    // the anchor's, checked above). A torn write or a rewritten record
    // in the MIDDLE of the file would otherwise be resumed into: the
    // fetch would start from a cursor the chain no longer holds. The
    // file is deleted and the extension starts fresh, as for a foreign
    // anchor.
    let mut prev = anchor_hash;
    for i in 1..whole {
        let Some(h) = rec(i).ok() else {
            drop(f);
            fs::remove_file(&path).map_err(StoreError::Io)?;
            sync_dir(dir)?;
            return Ok(None);
        };
        if h.prev_block != prev {
            drop(f);
            fs::remove_file(&path).map_err(StoreError::Io)?;
            sync_dir(dir)?;
            return Ok(None);
        }
        prev = h.hash();
    }
    let from = whole.saturating_sub(61);
    let mut window = Vec::with_capacity((whole - from) as usize);
    let mut cursor = BlockHash::ZERO;
    for i in from..whole {
        let h = rec(i)?;
        cursor = h.hash();
        window.push(h);
    }
    Ok(Some((a + whole, window, cursor)))
}

/// Finalize a completed downward extension: append the store's current
/// records to the temp file (idempotently — a partial previous attempt's
/// tail is not re-appended), fsync the temp file and its directory,
/// then atomically rename the temp file over `headers.dat` and commit
/// the new base height to the meta (`swap_in`).
///
/// **P5-FX-016f (window).** A non-empty `window` (the 60-header DGW
/// window below the new base — PLAN §3.3) changes the layout: the
/// final dat is `window ++ prefix ++ current`, which the temp file
/// alone cannot hold (it starts at the anchor, no room below it). The
/// assembled dat is written to a staging file
/// ([`EXTEND_FINAL_FILE`]), fsync'd, then renamed over `headers.dat`;
/// the (complete) temp file is removed. With `prefix_records == 0` the
/// temp file is not involved at all — a pure window rebuild of an
/// existing dat (fresh-dir seeding of a base without embedded
/// pre-headers).
///
/// **Crash contract** (P6-X45d, X45c-d1 review C4). The meta and the
/// dat never disagree after any failure or crash point:
/// - before the rename: the dat is untouched (base `b`), the temp
///   file (when any) resumes the next attempt; a rename that fails
///   returns its error with the meta still at `b`;
/// - between the rename and the base commit: the pending marker
///   ([`EXTEND_PENDING_KEY`]) names the new base and the rename's
///   source file; the next open (`recover_pending_extension`, run by
///   [`super::Store::open`]) keeps
///   `b` while the source is still there and commits the new base once
///   it is gone. Before X45d the base was committed first, so a failed
///   rename or a crash there left the new base over the old dat;
/// - window layout, after the rename (P6-X45c fix round, X45c review
///   C8): the temp file is removed only once the staging file has been
///   renamed over `headers.dat`, so a swap that fails keeps the fetched
///   prefix for the next attempt (before, it was removed first and a
///   failed swap lost it). That removal and the last directory sync are
///   best-effort (X45c-d1 review C1): the swap has landed by then. A
///   temp file left there holds verified records, and a later
///   extension either resumes it (same anchor) or deletes it
///   ([`read_extension_progress`]).
///
/// Directory syncs go through `sync_dir` (nothing to do on Windows,
/// where a directory cannot be opened as a file).
///
/// `current` is the store's exact record bytes (record 0 = the old base
/// `b`); `prefix_records` is how many records the fetched prefix
/// `[a..b)` contributed; `window` is the 60 headers at
/// `new_base .. new_base + 60` (empty = the legacy layout, unchanged).
///
/// **P6-X45c (X45b review C3).** With a prefix, the store's record 0
/// must name the prefix's last record as its parent
/// ([`extension_prefix_links`]); a prefix that does not link is a typed
/// `CorruptRecord` error and nothing is written (no meta commit, no
/// rename, the temp file stays as it is).
pub fn finish_extension(
    dir: &Path,
    conn: &rusqlite::Connection,
    current: &[u8],
    prefix_records: u64,
    new_base: u64,
    window: &[BlockHeader],
) -> Result<(), StoreError> {
    let path = extend_tmp_path(dir);
    let cur = (current.len() / RECORD_SIZE as usize) as u64;
    if prefix_records > 0 && !extension_prefix_links(dir, current, prefix_records)? {
        return Err(StoreError::CorruptRecord {
            height: new_base,
            reason: "extension prefix does not link to the store's base record",
        });
    }
    if window.is_empty() {
        // Legacy layout: the temp file IS the new dat (unchanged
        // behaviour — byte-identical to the pre-016f code path).
        let have = fs::metadata(&path).map_err(StoreError::Io)?.len() / RECORD_SIZE;
        if have < prefix_records {
            return Err(StoreError::CorruptRecord {
                height: new_base,
                reason: "extension temp file shorter than its fetched prefix",
            });
        }
        let tail_done = have - prefix_records;
        if tail_done < cur {
            let off = (tail_done as usize) * (RECORD_SIZE as usize);
            let mut f = OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(StoreError::Io)?;
            f.write_all(&current[off..]).map_err(StoreError::Io)?;
            fsync_file(&f)?;
        }
        // Make the temp file's entry durable before renaming it into
        // place; `swap_in` makes the rename durable before the base
        // commit.
        sync_dir(dir)?;
        return swap_in(dir, conn, EXTEND_TMP_FILE, new_base);
    }
    // Window layout: stage `window ++ prefix ++ current` and swap it in.
    let prefix: Vec<u8> = if prefix_records == 0 {
        Vec::new()
    } else {
        let have = fs::metadata(&path).map_err(StoreError::Io)?.len() / RECORD_SIZE;
        if have < prefix_records {
            return Err(StoreError::CorruptRecord {
                height: new_base,
                reason: "extension temp file shorter than its fetched prefix",
            });
        }
        let mut f = File::open(&path).map_err(StoreError::Io)?;
        let mut data = vec![0u8; (prefix_records as usize) * (RECORD_SIZE as usize)];
        f.read_exact(&mut data).map_err(StoreError::Io)?;
        data
    };
    let staging = dir.join(EXTEND_FINAL_FILE);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&staging)
            .map_err(StoreError::Io)?;
        for w in window {
            f.write_all(&encode_header(w)?).map_err(StoreError::Io)?;
        }
        f.write_all(&prefix).map_err(StoreError::Io)?;
        f.write_all(current).map_err(StoreError::Io)?;
        fsync_file(&f)?;
    }
    // Swap and commit the base. The temp file's bytes are in the
    // staging file, but it stays until the swap has happened: a rename
    // that fails must not cost the fetched prefix (P6-X45c fix round,
    // X45c review C8).
    sync_dir(dir)?;
    swap_in(dir, conn, EXTEND_FINAL_FILE, new_base)?;
    // P6-X45d (X45c-d1 review C1): the swap has landed and the base is
    // committed, so removing the temp file and syncing the directory
    // are tidying only. A failure there no longer reports the finished
    // swap as failed (the caller then kept its old store for a wasted
    // pass); a temp file left behind is resumed or deleted by the next
    // extension ([`read_extension_progress`]).
    let _ = fs::remove_file(&path);
    let _ = sync_dir(dir);
    Ok(())
}

/// P6-X45d (X45c-d1 review C4): the meta key a finish sets while its
/// rename is in flight: `"<new base> <source file name> <records>"`
/// (the record count the source holds — X45d review C5: the recovery
/// checks the dat against it once the source is gone). The committed
/// `base_height` keeps the old base until the rename has landed.
pub const EXTEND_PENDING_KEY: &str = "extend_pending";

/// P6-X82 (X45d review C9): serializes a swap ([`swap_in`]) against a
/// recovery ([`recover_pending_extension`]): the recovery's base read
/// and marker resolution must not interleave with a swap's marker
/// write, rename, and base commit. One store owner per process makes
/// the two exclusive in practice; the lock keeps them so in a test
/// (or a future multi-threaded owner) too.
static EXTENSION_SWAP_LOCK: Mutex<()> = Mutex::new(());

/// Hold [`EXTENSION_SWAP_LOCK`] across `f`. A poisoned lock (a holder
/// panicked — only tests hold it here) recovers its guard: the
/// serialized region is re-run, never lost.
fn with_extension_swap_lock<T>(f: impl FnOnce() -> Result<T, StoreError>) -> Result<T, StoreError> {
    let _guard = EXTENSION_SWAP_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    f()
}

/// P6-X45d (X45c-d1 review C4): rename `src` (a file in `dir`) over
/// `headers.dat`, then commit `new_base`, so that no failure or crash
/// point leaves the meta naming one layout and the dat holding another.
///
/// Before, the base was committed first: a rename that failed, or a
/// crash between the two, left the new base over the old dat (every
/// height shifted), and nothing retried the extension because the base
/// no longer sat above the cover. Now:
/// 1. the pending marker ([`EXTEND_PENDING_KEY`]) is written;
///    `base_height` still names the old base, which matches the dat;
/// 2. the rename; one that fails removes the marker again (best-effort,
///    X45d review C2) and returns the error (meta and dat both still
///    old);
/// 3. the directory sync (the rename durable), then the base commit and
///    the marker's removal.
///
/// A crash between 1 and 3 is resolved by [`recover_pending_extension`]
/// on the next open: the source file still present means the rename
/// never landed (or a power loss undid it), so the old base stays; the
/// source gone means it landed, so the new base is committed then.
fn swap_in(
    dir: &Path,
    conn: &rusqlite::Connection,
    src: &str,
    new_base: u64,
) -> Result<(), StoreError> {
    with_extension_swap_lock(|| {
        // X45d review C5: how many records the new dat will hold once
        // the rename lands — the recovery compares the dat to it.
        let records = fs::metadata(dir.join(src)).map_err(StoreError::Io)?.len() / RECORD_SIZE;
        set_meta(
            conn,
            EXTEND_PENDING_KEY,
            &format!("{new_base} {src} {records}"),
        )?;
        if let Err(e) = fs::rename(dir.join(src), dir.join("headers.dat")) {
            // Nothing moved. The marker must not outlive this call: a
            // later removal of the source would read as a landed
            // rename. Best-effort (X45d review C2): the rename error
            // stands, and a marker that survives here reads as an
            // unlanded rename on the next open (the source is still
            // there) — the same old base, so dropping it then is
            // harmless.
            let _ = del_meta(conn, EXTEND_PENDING_KEY);
            return Err(StoreError::Io(e));
        }
        sync_dir(dir)?;
        commit_pending_base(conn, new_base)
    })
}

/// Commit a landed swap's base, then drop the pending marker
/// (best-effort, X45d review C2). A crash between the two leaves the
/// marker with its source gone, which the next open resolves to the
/// same base (idempotent); a failed drop does the same — the base is
/// committed either way.
fn commit_pending_base(conn: &rusqlite::Connection, new_base: u64) -> Result<(), StoreError> {
    set_meta(conn, "base_height", &new_base.to_string())?;
    let _ = del_meta(conn, EXTEND_PENDING_KEY);
    Ok(())
}

/// P6-X45d (X45c-d1 review C4): resolve a finish that a crash stopped
/// between its pending marker and its base commit ([`swap_in`]). Run by
/// [`super::Store::open`] before the dat is read; returns the base to
/// open it at.
///
/// - No marker: `base` as it is.
/// - The marker's source file still in `dir`: the rename never landed,
///   the dat holds the old layout; the marker is dropped and `base`
///   stays.
/// - The source gone: the rename landed, the dat holds the new layout;
///   the marker's base is committed and returned.
///
/// P6-X82 (X45d review C5): the marker also carries the RECORD COUNT
/// the source held. When the source is gone but the dat does not hold
/// that many records, the rename did not land on THIS dat (something
/// else sits in its place): committing the marker's base over it would
/// shift every height. The old base stays and the marker drops. Markers
/// without a count (two fields, written before the count was recorded)
/// keep the old resolution: the source's absence decides.
///
/// P6-X82 (X45d review C8): the base and the marker are read through
/// [`get_meta_strict`] — a SQL error is surfaced, not swallowed into
/// "no marker" (which would resolve the recovery around a damaged
/// meta table).
///
/// P6-X82 (X45d review C9): the whole resolution runs under
/// [`EXTENSION_SWAP_LOCK`], the base read included, so it cannot
/// interleave with a [`swap_in`].
///
/// A marker that does not parse, or names another file, is a typed
/// error (disk data never picks the file to look at).
pub(crate) fn recover_pending_extension(
    dir: &Path,
    conn: &rusqlite::Connection,
) -> Result<u64, StoreError> {
    with_extension_swap_lock(|| {
        let base = get_meta_strict(conn, "base_height")?
            .ok_or(StoreError::MissingMeta { key: "base_height" })?
            .parse::<u64>()
            .map_err(|_| StoreError::MissingMeta { key: "base_height" })?;
        let Some(marker) = get_meta_strict(conn, EXTEND_PENDING_KEY)? else {
            return Ok(base);
        };
        let bad = || StoreError::MissingMeta {
            key: EXTEND_PENDING_KEY,
        };
        let parts: Vec<&str> = marker.split(' ').collect();
        let (new_base, src, records) = match parts.as_slice() {
            // Two fields: the layout before the record count was
            // recorded (X45d and earlier).
            [nb, s] => (nb, *s, None),
            [nb, s, r] => (nb, *s, Some(r.parse::<u64>().map_err(|_| bad())?)),
            _ => return Err(bad()),
        };
        let new_base = new_base.parse::<u64>().map_err(|_| bad())?;
        if src != EXTEND_FINAL_FILE && src != EXTEND_TMP_FILE {
            return Err(bad());
        }
        if dir.join(src).try_exists().map_err(StoreError::Io)? {
            // The rename never landed: keep the old base. The marker's
            // drop is best-effort (X45d review C2): a marker that
            // survives here still reads as an unlanded rename (the
            // source is there) — the same old base.
            let _ = del_meta(conn, EXTEND_PENDING_KEY);
            return Ok(base);
        }
        if let Some(records) = records {
            // P6-X82b (X82 review F2): a dat a cleanup deleted counts
            // as zero records — a count mismatch that keeps the old
            // base and drops the marker (the open then creates an empty
            // dat the driver refills), not an open error. Any other
            // metadata failure still surfaces.
            let have = match fs::metadata(dir.join("headers.dat")) {
                Ok(m) => m.len() / RECORD_SIZE,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(StoreError::Io(e)),
            };
            if have != records {
                // The rename did not land on this dat: keep the old
                // base (best-effort marker drop, as above).
                let _ = del_meta(conn, EXTEND_PENDING_KEY);
                return Ok(base);
            }
        }
        commit_pending_base(conn, new_base)?;
        Ok(new_base)
    })
}

/// Fsync a directory, so entries created in, renamed into or removed
/// from it are durable. The one directory sync of the store (P6-X45c
/// fix round, X45c review C4 + C8): std cannot open a directory as a
/// file on Windows, where the unguarded `File::open(dir)` failed and no
/// downward extension could finish; there this does nothing.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        let d = File::open(dir).map_err(StoreError::Io)?;
        d.sync_data().map_err(StoreError::Io)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn fsync_file(f: &File) -> Result<(), StoreError> {
    f.sync_data().map_err(StoreError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory for one test (unique per pid+name).
    fn scratch(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("rl-x82-hd-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&p).expect("scratch dir");
        p
    }

    /// P6-X82 (X45d review C8): `get_meta_strict` surfaces a SQL error
    /// instead of swallowing it (`get_meta` still swallows — kept for
    /// the callers that only want the value or nothing).
    #[test]
    fn x82_get_meta_strict_surfaces_sql_errors() {
        let conn = rusqlite::Connection::open_in_memory().expect("memory db");
        conn.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)", ())
            .expect("meta table");
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('base_height', '7')",
            (),
        )
        .expect("row");
        assert_eq!(
            get_meta_strict(&conn, "base_height").expect("read"),
            Some("7".into())
        );
        assert_eq!(get_meta(&conn, "base_height"), Some("7".into()));
        assert_eq!(get_meta_strict(&conn, "absent").expect("absent"), None);
        assert_eq!(get_meta(&conn, "absent"), None);

        // A damaged table: the strict read fails, the lenient one does
        // not — exactly the difference the recovery needs.
        conn.execute("DROP TABLE meta", ()).expect("damage");
        assert!(matches!(
            get_meta_strict(&conn, "base_height"),
            Err(StoreError::Sql(_))
        ));
        assert_eq!(get_meta(&conn, "base_height"), None);
    }

    /// P6-X82 (X45d review C9): a recovery cannot run while a swap
    /// holds the lock — it WAITS for it (here: a held guard for ~400 ms
    /// delays the recovery's base read past a 250 ms mark).
    #[test]
    fn x82_a_recovery_waits_for_a_swap_holding_the_lock() {
        let dir = scratch("recover-wait");
        let conn = rusqlite::Connection::open_in_memory().expect("memory db");
        conn.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)", ())
            .expect("meta table");
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('base_height', '42')",
            (),
        )
        .expect("row");

        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = EXTENSION_SWAP_LOCK
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            tx.send(()).expect("holder signalled");
            std::thread::sleep(std::time::Duration::from_millis(400));
        });
        rx.recv().expect("lock held");
        let start = std::time::Instant::now();
        let base = recover_pending_extension(&dir, &conn).expect("recovery");
        let waited = start.elapsed();
        assert_eq!(base, 42);
        assert!(
            waited >= std::time::Duration::from_millis(250),
            "the recovery ran before the swap let go ({waited:?})"
        );
        holder.join().expect("holder");
        std::fs::remove_dir_all(&dir).ok();
    }
}
