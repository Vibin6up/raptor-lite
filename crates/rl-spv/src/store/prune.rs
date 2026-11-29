//! Header pruning after a completed scan (P6-A2k — PLAN §4.6).
//!
//! "After a scan completes, keep headers from (latest checkpoint − 60) to
//! tip plus headers of blocks containing wallet txs (with their merkle
//! proofs); older ranges can be re-fetched." A later restore from an older
//! birthday re-fetches what it needs through the downward-extension path
//! (P5-FX-016a — [`super::headers_dat::append_extension_records`] +
//! [`super::headers_dat::finish_extension`]); pruning gives that space
//! back (PLAN §2.3: < 60 MB steady, ≈ 120 MB transient during a
//! full-history restore).
//!
//! # What is kept
//!
//! [`target`] computes the lowest height a prune keeps — the minimum of
//! the floors that anything verification-needs pins:
//!
//! - `(latest checkpoint at or below the tip) − 60`: the newest checkpoint
//!   plus the 60-header DGW window below it — a cold store seeds exactly
//!   that window below its base (PLAN §3.3 / §5.4), and the next block's
//!   DGU check looks back `dgw_blocks_avg` (60) headers;
//! - the wallet's lowest confirming-block height (those blocks' headers
//!   anchor the ledger rows' merkle proofs);
//! - the lowest ChainLock-pinned height (a pin below the floor would be
//!   unverifiable).
//!
//! Nothing else is kept. The tip record is always kept (the floors are
//! capped at the tip).
//!
//! # Crash safety
//!
//! A prune is staged, never an in-place edit of `headers.dat`:
//!
//! 1. verify the tail that will be kept decodes and links
//!    ([`super::headers_dat::HeadersDat::verify_tail`]);
//! 2. write the tail to the staging file [`PRUNE_TMP_FILE`] and fsync it;
//! 3. arm the sidecar [`PRUNE_PENDING_FILE`] — three lines: old base,
//!    target, old record count — via tmp+rename, and fsync the directory;
//! 4. rename the staging file over `headers.dat` and fsync the directory;
//! 5. commit the new `base_height` to the store's metadata (sqlite);
//! 6. drop the sidecar and fsync the directory.
//!
//! A crash anywhere in steps 2–6 leaves a store that opens:
//! [`recover_pending_prune`] (run by [`super::Store::open`]) classifies the
//! sidecar state against the on-disk dat:
//!
//! - sidecar present, old base ≠ the stored base → the base moved after
//!   arming (a downward extension, or the prune's own step 5 landed) → the
//!   pending prune is stale; drop the sidecar and the stray staging file,
//!   open at the stored base;
//! - sidecar present, staging present, old base == stored base → the crash
//!   landed before step 4; the dat still holds the pre-prune layout —
//!   verify the staging bytes are the dat's own tail and complete the swap
//!   (steps 4–6); a mismatched staging is dropped, deferring the prune to
//!   the next completed scan;
//! - sidecar present, staging gone → the rename (step 4) landed; the dat
//!   is the post-prune layout when its record count matches the sidecar's
//!   expectation (and its chain verifies) — commit the base and disarm.
//!   A count matching the old layout means the rename was lost (staging
//!   gone, dat untouched) — drop the sidecar, open at the old base; the
//!   prune simply runs again after the next scan;
//! - any other state → a typed error, the store does not open silently.
//!
//! Without a sidecar, a stray staging file is a crash before step 3: it
//! is dropped on open.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::headers_dat::{set_meta, sync_dir};
use super::{RECORD_SIZE, Store, StoreError};
use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::{Decodable, Decoder};

/// The prune's staging file: the post-prune tail, written before the
/// sidecar arms and renamed over `headers.dat` once armed.
pub const PRUNE_TMP_FILE: &str = "headers.dat.prune-tmp";
/// The armed-prune sidecar (three lines: old base, target, old record
/// count). Present only between arming and disarming; a crash in that
/// window is resolved by [`recover_pending_prune`] on the next open.
pub const PRUNE_PENDING_FILE: &str = "base.prune-pending";
/// The header window a cold store seeds below its base (PLAN §3.3):
/// Raptoreum's DGW average — the newest checkpoint must stay this many
/// headers above a pruned base, or the window for the next block's DGU
/// check would not be covered.
pub const PRUNE_WINDOW: u64 = crate::pow::PowParams::MAINNET.dgw_blocks_avg;

/// The lowest height a post-scan prune keeps — the minimum of the
/// verification floors described in the module docs, capped at the tip
/// (the tip record is always kept). `None` when no floor is known or the
/// floor does not sit above `base` (nothing to prune).
#[must_use]
pub fn target(
    base: u64,
    tip: u64,
    latest_checkpoint: Option<u64>,
    min_wallet_tx: Option<u64>,
    min_chainlock: Option<u64>,
) -> Option<u64> {
    let mut floor = u64::MAX;
    if let Some(cp) = latest_checkpoint {
        // A checkpoint above the tip (a table newer than the stored chain)
        // pins its window to the tip — never keep fewer than the 60
        // headers below the tip.
        let cp = cp.min(tip);
        floor = floor.min(cp.saturating_sub(PRUNE_WINDOW));
    }
    if let Some(h) = min_wallet_tx {
        floor = floor.min(h);
    }
    if let Some(h) = min_chainlock {
        floor = floor.min(h);
    }
    if floor == u64::MAX {
        return None;
    }
    let floor = floor.min(tip);
    (floor > base).then_some(floor)
}

/// Prune the store's records below `keep_from` (which stays). Returns the
/// number of dropped records (`0` when there is nothing to prune).
///
/// Only call this AFTER a completed scan — never mid-scan (the scanner
/// reads the store's headers as it goes). The caller must re-take the
/// store afterwards: the on-disk layout changed, and the in-memory
/// records buffer of this handle is stale.
pub fn prune_headers(store: &Store, keep_from: u64) -> Result<u64, StoreError> {
    let base = store.dat.base_height();
    let Some(tip) = store.dat.tip_height() else {
        return Ok(0);
    };
    if keep_from <= base || keep_from > tip {
        return Ok(0);
    }
    // Step 1 — the tail must decode and link before anything is written.
    store.dat.verify_tail(keep_from)?;
    let dir = &store.dir;
    let staging = dir.join(PRUNE_TMP_FILE);
    // Step 2 — stage the tail (the in-memory buffer is the source; the
    // on-disk file may carry unflushed headroom, so never copy from it).
    let tail = store.dat.raw_tail(keep_from)?;
    let mut f = File::create(&staging).map_err(StoreError::Io)?;
    f.write_all(tail).map_err(StoreError::Io)?;
    f.sync_all().map_err(StoreError::Io)?;
    drop(f);
    sync_dir(dir)?;
    // Step 3 — arm the sidecar (tmp + rename + directory fsync).
    let records = store.dat.len();
    let sidecar = format!("{base}\n{keep_from}\n{records}\n");
    write_fs_synced(&dir.join(PRUNE_PENDING_FILE), sidecar.as_bytes())?;
    // Step 4 — swap the tail in.
    fs::rename(&staging, dir.join("headers.dat")).map_err(StoreError::Io)?;
    sync_dir(dir)?;
    // Step 5 — commit the new base.
    set_meta(store.db(), "base_height", &keep_from.to_string())?;
    // Step 6 — disarm.
    fs::remove_file(dir.join(PRUNE_PENDING_FILE)).map_err(StoreError::Io)?;
    sync_dir(dir)?;
    Ok(keep_from - base)
}

/// Resolve a pending prune left by a crash (see the module docs for the
/// states). Runs BEFORE `headers.dat` is read, with the stored base in
/// hand; returns the base the open should use.
pub fn recover_pending_prune(dir: &Path, conn: &Connection, base: u64) -> Result<u64, StoreError> {
    let pending = dir.join(PRUNE_PENDING_FILE);
    let staging = dir.join(PRUNE_TMP_FILE);
    if !pending.exists() {
        // No sidecar: a stray staging file is a crash before arming — drop
        // it (it names no state).
        if staging.exists() {
            fs::remove_file(&staging).map_err(StoreError::Io)?;
            sync_dir(dir)?;
        }
        return Ok(base);
    }
    let content = fs::read_to_string(&pending).map_err(StoreError::Io)?;
    let mut lines = content.lines();
    let parse = |l: Option<&str>| l.and_then(|s| s.trim().parse::<u64>().ok());
    let old_base = parse(lines.next());
    let target_h = parse(lines.next());
    let records_old = parse(lines.next());
    let (old_base, target_h, records_old) = match (old_base, target_h, records_old) {
        (Some(a), Some(b), Some(c)) if lines.next().is_none() => (a, b, c),
        _ => {
            return Err(StoreError::CorruptRecord {
                height: base,
                reason: "prune sidecar is unreadable",
            });
        }
    };
    if old_base != base {
        // The base moved after arming (a downward extension, or this
        // prune's own base commit landed before the disarm): the pending
        // prune no longer describes the dat. Drop it; the prune runs
        // again after the next completed scan.
        return disarm(dir, &pending, &staging, Ok(base));
    }
    if target_h <= base || target_h > base + records_old {
        // A sidecar whose numbers cannot describe a prune of this dat —
        // treat it as stale (never as a new floor).
        return disarm(dir, &pending, &staging, Ok(base));
    }
    let dat = dir.join("headers.dat");
    if staging.exists() {
        // Crash before step 4: the dat still holds the pre-prune layout.
        let Some(dat_bytes) = read_dat_or_missing(&dat)? else {
            // P6-X100 (G2, X82b review item 2): the pre-prune dat is gone
            // (data loss) — the staged tail cannot be verified against it,
            // so the prune cannot be completed. Disarm and keep the base;
            // the header run reseeds the empty dat (its G1 cold open).
            return disarm(dir, &pending, &staging, Ok(base));
        };
        if !dat_bytes.len().is_multiple_of(RECORD_SIZE as usize) {
            return Err(StoreError::TruncatedRecord {
                file_len: dat_bytes.len() as u64,
                rem: dat_bytes.len() as u64 % RECORD_SIZE,
            });
        }
        let n = dat_bytes.len() as u64 / RECORD_SIZE;
        if n != records_old {
            // The dat changed size since arming — the staging bytes no
            // longer describe its tail. Defer the prune.
            return disarm(dir, &pending, &staging, Ok(base));
        }
        let expected_len = (records_old - (target_h - base)) * RECORD_SIZE;
        let stg = fs::read(&staging).map_err(StoreError::Io)?;
        if stg.len() == expected_len as usize
            && stg == dat_bytes[((target_h - base) as usize) * RECORD_SIZE as usize..]
        {
            // Complete the interrupted prune (steps 4–6).
            fs::rename(&staging, &dat).map_err(StoreError::Io)?;
            sync_dir(dir)?;
            set_meta(conn, "base_height", &target_h.to_string())?;
            fs::remove_file(&pending).map_err(StoreError::Io)?;
            sync_dir(dir)?;
            return Ok(target_h);
        }
        // Staging present but wrong — defer the prune.
        return disarm(dir, &pending, &staging, Ok(base));
    }
    // Crash after step 4: the rename landed, the staging file is gone.
    let Some(dat_bytes) = read_dat_or_missing(&dat)? else {
        // P6-X100 (G2, X82b review item 2): the headers file is gone
        // (data loss) — no layout to verify, so nothing to commit. Disarm
        // and keep the base; the header run reseeds the empty dat (its G1
        // cold open).
        return disarm(dir, &pending, &staging, Ok(base));
    };
    if !dat_bytes.len().is_multiple_of(RECORD_SIZE as usize) {
        return Err(StoreError::TruncatedRecord {
            file_len: dat_bytes.len() as u64,
            rem: dat_bytes.len() as u64 % RECORD_SIZE,
        });
    }
    let n = dat_bytes.len() as u64 / RECORD_SIZE;
    if n == records_old {
        // The rename was lost (or never happened): the dat is the
        // pre-prune layout, whole. Defer the prune.
        return disarm(dir, &pending, &staging, Ok(base));
    }
    if n == records_old - (target_h - base) && chain_verifies(&dat_bytes) {
        // The post-prune layout, verified. Commit the base and disarm.
        set_meta(conn, "base_height", &target_h.to_string())?;
        fs::remove_file(&pending).map_err(StoreError::Io)?;
        sync_dir(dir)?;
        return Ok(target_h);
    }
    Err(StoreError::CorruptRecord {
        height: target_h,
        reason: "a pending prune left the dat in an unverifiable state",
    })
}

/// Read the dat's bytes; a missing file (item 1's data loss) is its own
/// outcome — `None`, which the caller disarms over. Every other read error
/// stays an error (P6-X100, G2).
fn read_dat_or_missing(dat: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    match fs::read(dat) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(StoreError::Io(e)),
    }
}

/// Drop the sidecar (and any stray staging file) and fsync the directory.
fn disarm(
    dir: &Path,
    pending: &Path,
    staging: &Path,
    result: Result<u64, StoreError>,
) -> Result<u64, StoreError> {
    let out = result?;
    fs::remove_file(pending).map_err(StoreError::Io)?;
    if staging.exists() {
        fs::remove_file(staging).map_err(StoreError::Io)?;
    }
    sync_dir(dir)?;
    Ok(out)
}

/// Every 80-byte record in `bytes` decodes and its `prev_block` equals the
/// hash of the record below it (the first record's link is unchecked — a
/// pruned store has no base-0 genesis to check against).
fn chain_verifies(bytes: &[u8]) -> bool {
    if bytes.is_empty() || !bytes.len().is_multiple_of(RECORD_SIZE as usize) {
        return false;
    }
    let mut prev_hash: Option<BlockHash> = None;
    for chunk in bytes.chunks_exact(RECORD_SIZE as usize) {
        let rec = match BlockHeader::decode(&mut Decoder::new(chunk)) {
            Ok(r) => r,
            Err(_) => return false,
        };
        if let Some(p) = prev_hash
            && p != rec.prev_block
        {
            return false;
        }
        prev_hash = Some(rec.hash());
    }
    true
}

/// Write `bytes` to `path` fsync-durable: write to `path.tmp`, fsync,
/// rename over `path`, fsync the directory.
fn write_fs_synced(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp).map_err(StoreError::Io)?;
    f.write_all(bytes).map_err(StoreError::Io)?;
    f.sync_all().map_err(StoreError::Io)?;
    drop(f);
    fs::rename(&tmp, path).map_err(StoreError::Io)?;
    sync_dir(path.parent().unwrap_or_else(|| Path::new(".")))?;
    Ok(())
}

/// The prune staging/pending files under `dir` (for tests and operators).
#[must_use]
pub fn staging_paths(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join(PRUNE_TMP_FILE), dir.join(PRUNE_PENDING_FILE))
}

/// Read the armed-prune sidecar back (tests).
#[must_use]
pub fn read_sidecar(dir: &Path) -> Option<(u64, u64, u64)> {
    let content = fs::read_to_string(dir.join(PRUNE_PENDING_FILE)).ok()?;
    let mut lines = content.lines();
    Some((
        lines.next()?.parse().ok()?,
        lines.next()?.parse().ok()?,
        lines.next()?.parse().ok()?,
    ))
}

/// The staging-file name is distinct from the downward-extension temp
/// file so a pending extension and a pending prune can never fight over
/// the same bytes (each has its own sidecar-free contract; the extension
/// verifies its own progress file).
#[must_use]
pub fn extension_temp_is_distinct(dir: &Path) -> bool {
    staging_paths(dir).0 != super::headers_dat::extend_tmp_path(dir)
}

/// Convenience for tests: the effective record count of a `headers.dat`
/// on disk.
#[must_use]
pub fn on_disk_records(dat: &Path) -> Option<u64> {
    let len = fs::metadata(dat).ok()?.len();
    if len.is_multiple_of(RECORD_SIZE) {
        Some(len / RECORD_SIZE)
    } else {
        None
    }
}
