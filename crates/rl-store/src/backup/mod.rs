//! Portable wallet backup: a copy of `wallet.sqlite` wrapped in a
//! self-describing envelope that is authenticated with the wallet password
//! and verified BEFORE anything in it is used (PLAN §6.2; format and design
//! note in ADR-0005; closing-review finding 201, P6-X02).
//!
//! Envelope **version 2** (all integers little-endian):
//! ```text
//! off  len
//!   0    8  magic            = "RTMVLT01"
//!   8    4  format version   = 2
//!  12    4  Argon2id memory cost (KiB)
//!  16    4  Argon2id iterations
//!  20    4  Argon2id parallelism
//!  24   16  salt (random, new for every backup)
//!  40   32  password check   = HMAC-SHA-256(check key, bytes 0..40)
//!  72    8  payload length N
//!  80    N  payload          = the wallet database file (a VACUUM INTO snapshot)
//! 80+N  32  file MAC         = HMAC-SHA-256(MAC key, bytes 0..80+N)
//! ```
//!
//! Keys: `root = Argon2id(NFC(password), salt, the recorded cost)` (the
//! vault's KDF, [`crate::vault`]), then two labelled HMAC-SHA-256 outputs
//! of `root`: the check key and the MAC key. The salt is the backup's own,
//! so `root` is never the vault's encryption key, and the labels keep the
//! two backup keys apart from each other and from any other use.
//!
//! [`decode`] trusts nothing before the MAC passes: it reads only the
//! fixed header fields it needs to run the KDF (each one bounded), and it
//! returns the payload only after both tags compared equal in constant
//! time. The **password check** exists for the error text alone: a wrong
//! password fails it ([`BackupError::Authentication`]), while a file that
//! was changed or damaged after the header fails the file MAC
//! ([`BackupError::Tampered`]). A change inside bytes 0..72 that still
//! parses reads as a wrong password. Neither tag can be made without the
//! password.
//!
//! Version 1 (magic, version, length, payload, an unkeyed SHA-256) could be
//! edited and re-summed by anyone. No release ever wrote it, and a reader
//! for it would let an attacker hand over a "version 1" file to skip the
//! MAC, so it is refused with [`BackupError::LegacyVersion`].
//!
//! The secrets inside stay AEAD-encrypted under the wallet password; the
//! envelope adds authenticity, not a second encryption layer. HMAC and
//! SHA-256 come from the `bitcoin::hashes` module (AGENTS rule 6).

use std::io::Read;
use std::path::Path;

use bitcoin::hashes::hmac::{Hmac, HmacEngine};
use bitcoin::hashes::{Hash, HashEngine, sha256::Hash as Sha256};
use zeroize::Zeroizing;

use crate::db::WalletDb;
use crate::error::{BackupError, StoreError};
use crate::vault::{self, KEY_LEN, KdfParams, SALT_LEN};

/// 8-byte envelope magic.
pub const MAGIC: &[u8; 8] = b"RTMVLT01";
/// Envelope format version (the only one written, the only one read).
pub const FORMAT_VERSION: u32 = 2;
/// The unauthenticated first format: refused ([`BackupError::LegacyVersion`]).
pub const LEGACY_FORMAT_VERSION: u32 = 1;
/// HMAC-SHA-256 tag size.
pub const MAC_LEN: usize = 32;
/// Header size: magic, version, KDF cost (3 x u32), salt, password check,
/// payload length.
pub const HEADER_LEN: usize = 8 + 4 + 12 + SALT_LEN + MAC_LEN + 8;
/// Largest database image a backup may hold (1 GiB). A wallet file is a few
/// megabytes; the cap bounds what a restore reads into memory from a file
/// the user picked, and the writer refuses to make a backup it could not
/// read back.
pub const MAX_PAYLOAD_LEN: u64 = 1 << 30;
/// Largest backup file ([`read_file`] refuses a larger one unread).
pub const MAX_FILE_LEN: u64 = HEADER_LEN as u64 + MAX_PAYLOAD_LEN + MAC_LEN as u64;

/// End of the bytes the password check covers (magic .. salt).
const CHECKED_PREFIX: usize = 8 + 4 + 12 + SALT_LEN;
/// Bytes that hold the magic and the version.
const VERSION_END: usize = 12;

/// Labels that derive the two backup keys from the KDF output.
const CHECK_LABEL: &[u8] = b"Raptor Lite backup v2: password check key";
const MAC_LABEL: &[u8] = b"Raptor Lite backup v2: file MAC key";

/// The two keys of one backup, wiped on drop.
struct Keys {
    check: Zeroizing<[u8; MAC_LEN]>,
    mac: Zeroizing<[u8; MAC_LEN]>,
}

impl Keys {
    /// One Argon2id run over the NFC form of `password` (the vault's rule
    /// for a new write), then one labelled HMAC per key. `params` is
    /// validated by the KDF before it runs: hostile values are a typed
    /// error, never a large allocation.
    fn derive(params: &KdfParams, password: &[u8], salt: &[u8]) -> Result<Self, BackupError> {
        let root: Zeroizing<[u8; KEY_LEN]> =
            vault::derive_nfc_key(params, password, salt).map_err(|_| BackupError::KdfParams)?;
        Ok(Self {
            check: Zeroizing::new(hmac(&root[..], &[CHECK_LABEL])),
            mac: Zeroizing::new(hmac(&root[..], &[MAC_LABEL])),
        })
    }
}

/// Wrap a database file image into the version 2 envelope under `password`,
/// with the current KDF cost and a fresh random salt.
pub fn encode(payload: &[u8], password: &[u8]) -> Result<Vec<u8>, BackupError> {
    encode_with_params(payload, password, &KdfParams::current())
}

/// [`encode`] with an explicit KDF cost (recorded in the header, so
/// [`decode`] derives with the same values). Tests use a cheap cost.
pub fn encode_with_params(
    payload: &[u8],
    password: &[u8],
    params: &KdfParams,
) -> Result<Vec<u8>, BackupError> {
    if payload.len() as u64 > MAX_PAYLOAD_LEN {
        return Err(BackupError::TooLarge);
    }
    let salt = vault::random_salt();
    let keys = Keys::derive(params, password, &salt)?;
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + MAC_LEN);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&params.m_kib.to_le_bytes());
    out.extend_from_slice(&params.t.to_le_bytes());
    out.extend_from_slice(&params.p.to_le_bytes());
    out.extend_from_slice(&salt);
    let check = hmac(&keys.check[..], &[&out]);
    out.extend_from_slice(&check);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(payload);
    let mac = hmac(&keys.mac[..], &[&out]);
    out.extend_from_slice(&mac);
    Ok(out)
}

/// Parse and authenticate a backup envelope; returns the database file
/// image. Fails closed, in this order, each with its own typed error:
///
/// 1. shorter than magic + version: `Truncated`; a wrong magic: `BadMagic`;
/// 2. version 1: `LegacyVersion`; any other version but 2:
///    `UnsupportedVersion`;
/// 3. shorter than a version 2 header + MAC, or the declared payload length
///    does not match the file: `Truncated` (compared in `u64` with checked
///    arithmetic, so a crafted length can never overflow or panic; AGENTS
///    rule 5);
/// 4. KDF cost outside the vault's bounds: `KdfParams`, before any KDF run;
/// 5. the password check differs: `Authentication` (a wrong password);
/// 6. the file MAC differs: `Tampered`.
///
/// Both tags are compared in constant time, and the payload is not read,
/// parsed or handed out before step 6 passes.
pub fn decode<'a>(file: &'a [u8], password: &[u8]) -> Result<&'a [u8], BackupError> {
    if file.len() < VERSION_END {
        return Err(BackupError::Truncated);
    }
    if &file[0..8] != MAGIC {
        return Err(BackupError::BadMagic);
    }
    let version = le_u32(&file[8..12]);
    if version == LEGACY_FORMAT_VERSION {
        return Err(BackupError::LegacyVersion);
    }
    if version != FORMAT_VERSION {
        return Err(BackupError::UnsupportedVersion(version));
    }
    if file.len() < HEADER_LEN + MAC_LEN {
        return Err(BackupError::Truncated);
    }
    let mut len_bytes = [0_u8; 8];
    len_bytes.copy_from_slice(&file[HEADER_LEN - 8..HEADER_LEN]);
    let declared = u64::from_le_bytes(len_bytes);
    let total = match declared.checked_add((HEADER_LEN + MAC_LEN) as u64) {
        Some(t) => t,
        None => return Err(BackupError::Truncated),
    };
    if total != file.len() as u64 {
        return Err(BackupError::Truncated);
    }
    // `total == file.len()` proves `declared < total <= usize::MAX`, so this
    // cast cannot truncate.
    let mac_at = HEADER_LEN + declared as usize;

    let params = KdfParams {
        m_kib: le_u32(&file[12..16]),
        t: le_u32(&file[16..20]),
        p: le_u32(&file[20..24]),
    };
    let salt = &file[24..CHECKED_PREFIX];
    let keys = Keys::derive(&params, password, salt)?;

    let check = Zeroizing::new(hmac(&keys.check[..], &[&file[..CHECKED_PREFIX]]));
    if !ct_eq(&check[..], &file[CHECKED_PREFIX..CHECKED_PREFIX + MAC_LEN]) {
        return Err(BackupError::Authentication);
    }
    let mac = Zeroizing::new(hmac(&keys.mac[..], &[&file[..mac_at]]));
    if !ct_eq(&mac[..], &file[mac_at..]) {
        return Err(BackupError::Tampered);
    }
    Ok(&file[HEADER_LEN..mac_at])
}

/// `O_NONBLOCK` for [`open_no_wait`], as the `libc` crate defines it per
/// target (no `libc` dependency: the allowlist is closed). Linux: 0o4000,
/// except MIPS (0o200) and SPARC (0x4000); macOS, iOS and the BSDs: 0x4.
#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NONBLOCK: i32 = if cfg!(any(
    target_arch = "mips",
    target_arch = "mips32r6",
    target_arch = "mips64",
    target_arch = "mips64r6"
)) {
    0o200
} else if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
    0x4000
} else {
    0o4000
};
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const O_NONBLOCK: i32 = 0x4;
/// Any other Unix: no flag (the path check before the open still refuses
/// a pipe that is there from the start).
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))
))]
const O_NONBLOCK: i32 = 0;

/// Open `path` for reading without ever waiting in the open (P6-X29,
/// delta review a3 GPT F8). On Unix `O_NONBLOCK`: a FIFO swapped in after
/// the path check opens at once instead of blocking until a writer comes,
/// and the handle check that follows refuses it. On a regular file the
/// flag changes nothing. Windows has no FIFO at a file path.
fn open_no_wait(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(O_NONBLOCK);
    }
    o.open(path)
}

/// Open a file for reading and check, on the open handle, that it is a
/// regular file (a folder, pipe or device is an `InvalidInput` I/O
/// error). The open never waits ([`open_no_wait`]).
fn open_regular(path: &Path) -> Result<(std::fs::File, std::fs::Metadata), StoreError> {
    let file = open_no_wait(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_a_file().into());
    }
    Ok((file, meta))
}

fn not_a_file() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file")
}

/// Read a backup file the user picked, bounded: a regular file of at most
/// [`MAX_FILE_LEN`] bytes. The size is checked on the open handle before
/// anything is read, and the read itself stops at the cap, so a huge or
/// growing file is `BackupError::TooLarge` and never fills memory. A
/// folder, pipe or device is an `InvalidInput` I/O error: checked on the
/// path first, then on the open handle, and the open itself never waits
/// (non-blocking on Unix), so a pipe swapped in between the two checks
/// cannot hang the restore (P6-X29). No path goes into an error.
pub fn read_file(path: &Path) -> Result<Vec<u8>, StoreError> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(not_a_file().into());
    }
    #[cfg(all(test, target_os = "linux"))]
    test_seam::after_path_check(path);
    let (file, meta) = open_regular(path)?;
    if meta.len() > MAX_FILE_LEN {
        return Err(BackupError::TooLarge.into());
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_FILE_LEN + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_FILE_LEN {
        return Err(BackupError::TooLarge.into());
    }
    Ok(data)
}

/// Authenticate a backup file with `password` (verify only; does not touch
/// any target).
pub fn verify(backup_path: &Path, password: &[u8]) -> Result<(), StoreError> {
    let data = read_file(backup_path)?;
    decode(&data, password)?;
    Ok(())
}

/// Write a portable backup of `db` to `out_path`: a consistent snapshot of
/// the database, wrapped in the version 2 envelope under `password` (the
/// wallet password; the caller has checked it). Returns the payload
/// (database image) byte length.
///
/// P6-V23-F1: the snapshot comes from `VACUUM INTO`, which runs in one read
/// transaction. Checkpointing and then reading the main file could tear the
/// copy when another connection (the live scanner has its own) writes or
/// auto-checkpoints at the same moment, and failed while it held a read
/// transaction. The snapshot file sits next to the database (the wallets
/// folder is owner-only) and is removed on every path.
pub fn backup(db: &WalletDb, out_path: &Path, password: &[u8]) -> Result<usize, StoreError> {
    let snap = snapshot_path(db.path());
    let _ = std::fs::remove_file(&snap);
    let taken = db.snapshot_into(&snap).and_then(|()| read_snapshot(&snap));
    let _ = std::fs::remove_file(&snap);
    let data = taken?;
    let encoded = encode(&data, password)?;
    std::fs::write(out_path, &encoded)?;
    Ok(data.len())
}

/// The snapshot's bytes, refused unread when larger than a backup may hold.
fn read_snapshot(snap: &Path) -> Result<Vec<u8>, StoreError> {
    if std::fs::metadata(snap)?.len() > MAX_PAYLOAD_LEN {
        return Err(BackupError::TooLarge.into());
    }
    Ok(std::fs::read(snap)?)
}

/// `<wallet file>.backup-snapshot`: never named `*.sqlite`, so the wallet
/// listing never sees it.
fn snapshot_path(db: &Path) -> std::path::PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".backup-snapshot");
    std::path::PathBuf::from(name)
}

/// Restore a backup into `target_path`. The envelope is authenticated with
/// `password` ([`decode`]) BEFORE any byte is written: a file that was
/// changed, a wrong password and a version 1 file all leave the target
/// untouched. Before writing, the target's WAL sidecars
/// (`<target>-wal`, `<target>-shm`) are removed: SQLite replays a stale WAL
/// onto the restored image on the next open, so un-checkpointed rows from a
/// previous life would leak back into the restored wallet (Fable F5) — the
/// same sidecar handling `wallet_runtime.rs::discard_wallet_files` applies.
pub fn restore(backup_path: &Path, target_path: &Path, password: &[u8]) -> Result<(), StoreError> {
    let data = read_file(backup_path)?;
    let payload = decode(&data, password)?;
    for p in [
        target_path.with_extension("sqlite-wal"),
        target_path.with_extension("sqlite-shm"),
    ] {
        let _ = std::fs::remove_file(p);
    }
    std::fs::write(target_path, payload)?;
    Ok(())
}

fn le_u32(b: &[u8]) -> u32 {
    let mut a = [0_u8; 4];
    a.copy_from_slice(b);
    u32::from_le_bytes(a)
}

/// HMAC-SHA-256 of the concatenated `parts` under `key`.
fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; MAC_LEN] {
    let mut engine = HmacEngine::<Sha256>::new(key);
    for part in parts {
        engine.input(part);
    }
    Hmac::<Sha256>::from_engine(engine).to_byte_array()
}

/// Compare two tags without an early exit: the time does not depend on
/// where they differ. The lengths are public.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Test seam (P6-X43, fix-check a3 GPT F3): swap a pipe in at the path
/// between [`read_file`]'s path check and its open. Per thread, so tests
/// that run beside it are not touched.
#[cfg(all(test, target_os = "linux"))]
mod test_seam {
    use std::cell::Cell;
    use std::path::Path;

    thread_local! {
        static SWAP: Cell<bool> = const { Cell::new(false) };
    }

    /// The next `read_file` on this thread finds a pipe (no writer) where
    /// the regular file was when the path was checked.
    pub(super) fn swap_in_a_pipe() {
        SWAP.with(|s| s.set(true));
    }

    pub(super) fn after_path_check(path: &Path) {
        if SWAP.with(Cell::take) {
            std::fs::remove_file(path).expect("the checked file goes");
            let made = std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .expect("mkfifo runs");
            assert!(made.success(), "mkfifo");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_compares_whole_tags() {
        let a = [7_u8; MAC_LEN];
        assert!(ct_eq(&a, &a));
        for i in 0..MAC_LEN {
            let mut b = a;
            b[i] ^= 0x80;
            assert!(!ct_eq(&a, &b), "a difference at byte {i}");
        }
        assert!(!ct_eq(&a, &a[..MAC_LEN - 1]));
    }

    /// The two backup keys differ from each other and from the KDF output
    /// they come from (which is what a vault key would be for that salt).
    #[test]
    fn the_backup_keys_are_separate_from_each_other_and_from_the_kdf_output() {
        let params = KdfParams {
            m_kib: 8,
            t: 1,
            p: 1,
        };
        let salt = [3_u8; SALT_LEN];
        let keys = Keys::derive(&params, b"a test password", &salt).unwrap();
        let root = vault::derive_nfc_key(&params, b"a test password", &salt).unwrap();
        assert_ne!(keys.check[..], keys.mac[..]);
        assert_ne!(keys.check[..], root[..]);
        assert_ne!(keys.mac[..], root[..]);
        let other = Keys::derive(&params, b"a test password", &[4_u8; SALT_LEN]).unwrap();
        assert_ne!(keys.mac[..], other.mac[..], "the salt enters the keys");
    }

    /// P6-X29 (delta review a3 GPT F8): a FIFO with no writer, swapped in
    /// at a path after it passed the path check, is refused at once on
    /// the open handle (`InvalidInput`, no path in the text), never waited
    /// on. A regular file still reads. P6-X43 (fix-check a3 GPT F3): the
    /// swap happens inside `read_file` itself (the test seam), so a
    /// `read_file` that stops using the non-blocking open is caught too;
    /// and the timeout path can't wait: on Linux a read+write open of a
    /// pipe returns at once and frees a reader stuck in its open. Red: a
    /// blocking open (no `O_NONBLOCK`), which waits for a writer that
    /// never comes: the test fails after its 5 s.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pipe_swapped_in_after_the_path_check_is_refused_without_waiting() {
        use std::os::unix::fs::FileTypeExt;

        let dir = std::env::temp_dir().join(format!("rl-store-x29-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A regular file reads through the same non-blocking open.
        let path = dir.join("swapped.rlbackup");
        std::fs::write(&path, b"twelve bytes").unwrap();
        assert_eq!(read_file(&path).unwrap(), b"twelve bytes");

        let (tx, rx) = std::sync::mpsc::channel();
        let p = path.clone();
        std::thread::spawn(move || {
            test_seam::swap_in_a_pipe();
            let _ = tx.send(read_file(&p).map(|_| ()));
        });
        let Ok(answer) = rx.recv_timeout(std::time::Duration::from_secs(5)) else {
            // The read is stuck. Free it (this open never waits, whether
            // or not the reader still holds the pipe), then fail.
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path);
            panic!("the read waited on a pipe");
        };
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the swap did not happen"
        );
        match answer {
            Err(StoreError::Io(e)) => {
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
                assert!(!e.to_string().contains("swapped"), "no path: {e}");
            }
            other => panic!("a pipe must be refused: {other:?}"),
        }
        // A pipe that is there from the start: the path check refuses it.
        assert!(matches!(read_file(&path), Err(StoreError::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RFC 4231 test case 2 (HMAC-SHA-256, key "Jefe").
    #[test]
    fn hmac_matches_rfc_4231() {
        let tag = hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        assert_eq!(
            tag[..8],
            [0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e],
            "{tag:02x?}"
        );
    }
}
