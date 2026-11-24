//! Portable wallet backup: a copy of `wallet.sqlite` wrapped in a
//! self-describing envelope with an integrity checksum verified BEFORE
//! restore (PLAN §6.2; format in ADR-0005).
//!
//! Envelope layout (all little-endian):
//! ```text
//! [8]  magic            = "RTMVLT01"
//! [4]  format version   = 1
//! [8]  payload length N (bytes of the following file image)
//! [N]  payload          = the wallet database file (a VACUUM INTO snapshot)
//! [32] SHA-256(payload)
//! ```
//!
//! The secrets inside stay AEAD-encrypted under the wallet password; the
//! envelope adds integrity (magic + checksum), not a second encryption
//! layer. The SHA-256 comes from the `bitcoin::hashes` module (AGENTS rule
//! 6 allows `hashes`).

use std::path::Path;

use bitcoin::hashes::{Hash, HashEngine, sha256::Hash as Sha256};

use crate::db::WalletDb;
use crate::error::{BackupError, StoreError};

/// 8-byte envelope magic.
pub const MAGIC: &[u8; 8] = b"RTMVLT01";
/// Envelope format version.
pub const FORMAT_VERSION: u32 = 1;
/// Header size: magic + version + payload length.
pub const HEADER_LEN: usize = 8 + 4 + 8;
/// Trailing checksum size (SHA-256).
pub const CHECKSUM_LEN: usize = 32;

/// Wrap a database file image into the backup envelope (magic, version,
/// length, payload, SHA-256).
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + CHECKSUM_LEN);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&sha256(payload));
    out
}

/// Parse and verify a backup envelope; returns the database file image.
/// Fails closed: bad magic, unknown version, length mismatch or checksum
/// mismatch are all distinct typed errors — the payload is never returned
/// unverified. The disk-supplied length field is compared with checked
/// arithmetic, so a crafted oversized value can only ever yield
/// `BackupError::Truncated`, never a panic (AGENTS rule 5).
pub fn decode(file: &[u8]) -> Result<&[u8], BackupError> {
    if file.len() < HEADER_LEN + CHECKSUM_LEN {
        return Err(BackupError::Truncated);
    }
    if &file[0..8] != MAGIC {
        return Err(BackupError::BadMagic);
    }
    let version = u32::from_le_bytes([file[8], file[9], file[10], file[11]]);
    if version != FORMAT_VERSION {
        return Err(BackupError::UnsupportedVersion(version));
    }
    let mut len_bytes = [0_u8; 8];
    len_bytes.copy_from_slice(&file[12..20]);
    // The length is disk-supplied: compare in u64 with checked arithmetic so
    // a crafted `declared` near u64::MAX is rejected with the typed error
    // instead of overflowing the usize length check (P2-B1-R F1; AGENTS rule
    // 5 — never panic on data from disk).
    let declared = u64::from_le_bytes(len_bytes);
    let total = match declared.checked_add((HEADER_LEN + CHECKSUM_LEN) as u64) {
        Some(t) => t,
        None => return Err(BackupError::Truncated),
    };
    if total != file.len() as u64 {
        return Err(BackupError::Truncated);
    }
    // `total == file.len()` proves `declared < total <= usize::MAX`, so this
    // cast cannot truncate.
    let declared = declared as usize;
    let payload = &file[HEADER_LEN..HEADER_LEN + declared];
    let mut checksum = [0_u8; CHECKSUM_LEN];
    checksum.copy_from_slice(&file[HEADER_LEN + declared..]);
    if checksum != sha256(payload) {
        return Err(BackupError::ChecksumMismatch);
    }
    Ok(payload)
}

/// Checksum a backup file (verify only; does not touch the target).
pub fn verify(backup_path: &Path) -> Result<(), StoreError> {
    let data = std::fs::read(backup_path)?;
    decode(&data)?;
    Ok(())
}

/// Write a portable backup of `db` to `out_path`: a consistent snapshot of
/// the database, wrapped in the envelope. Returns the payload (database
/// image) byte length.
///
/// P6-V23-F1: the snapshot comes from `VACUUM INTO`, which runs in one read
/// transaction. Checkpointing and then reading the main file could tear the
/// copy when another connection (the live scanner has its own) writes or
/// auto-checkpoints at the same moment, and failed while it held a read
/// transaction. The snapshot file sits next to the database (the wallets
/// folder is owner-only) and is removed on every path.
pub fn backup(db: &WalletDb, out_path: &Path) -> Result<usize, StoreError> {
    let snap = snapshot_path(db.path());
    let _ = std::fs::remove_file(&snap);
    let taken = db
        .snapshot_into(&snap)
        .and_then(|()| Ok(std::fs::read(&snap)?));
    let _ = std::fs::remove_file(&snap);
    let data = taken?;
    let encoded = encode(&data);
    std::fs::write(out_path, &encoded)?;
    Ok(data.len())
}

/// `<wallet file>.backup-snapshot`: never named `*.sqlite`, so the wallet
/// listing never sees it.
fn snapshot_path(db: &Path) -> std::path::PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".backup-snapshot");
    std::path::PathBuf::from(name)
}

/// Restore a backup into `target_path`. The envelope is verified (magic,
/// version, length, checksum) BEFORE any byte is written; a tampered file
/// leaves the target untouched. Before writing, the target's WAL sidecars
/// (`<target>-wal`, `<target>-shm`) are removed: SQLite replays a stale WAL
/// onto the restored image on the next open, so un-checkpointed rows from a
/// previous life would leak back into the restored wallet (Fable F5) — the
/// same sidecar handling `wallet_runtime.rs::discard_wallet_files` applies.
pub fn restore(backup_path: &Path, target_path: &Path) -> Result<(), StoreError> {
    let data = std::fs::read(backup_path)?;
    let payload = decode(&data)?;
    for p in [
        target_path.with_extension("sqlite-wal"),
        target_path.with_extension("sqlite-shm"),
    ] {
        let _ = std::fs::remove_file(p);
    }
    std::fs::write(target_path, payload)?;
    Ok(())
}

fn sha256(data: &[u8]) -> [u8; CHECKSUM_LEN] {
    let mut engine = Sha256::engine();
    engine.input(data);
    Sha256::from_engine(engine).to_byte_array()
}
