//! Typed errors for `rl-store`. Library code never panics on bad data
//! (AGENTS rule 5): rusqlite / io / KDF / AEAD / backup failures all surface
//! here as typed variants. None of these variants ever carry secret material
//! (passwords, keys, mnemonics) — at most lengths, versions and counts.

use thiserror::Error;

/// Top-level error returned by the public API of this crate.
#[derive(Debug, Error)]
pub enum StoreError {
    /// SQLite failure (constraint violation, schema mismatch, IO inside the db).
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),

    /// Filesystem failure (backup read/write, missing wallet file).
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    /// Wallet database opened in a journal mode other than WAL.
    #[error("wallet database journal mode is `{0}`, expected `wal`")]
    JournalMode(String),

    /// The WAL checkpoint could not run (another connection holds the WAL).
    #[error("WAL checkpoint busy (another connection is writing)")]
    WalBusy,

    /// Vault (KDF / AEAD / blob) failure.
    #[error("vault: {0}")]
    Vault(#[from] VaultError),

    /// Backup envelope failure (magic / version / checksum).
    #[error("backup: {0}")]
    Backup(#[from] BackupError),
}

/// Vault failures. No variant carries secret material.
#[derive(Debug, Error)]
pub enum VaultError {
    /// AEAD authentication (tag) failure: wrong password or a corrupted blob.
    /// This is the intended failure path for a wrong password — it is an
    /// integrity check, never a panic.
    #[error("vault authentication failed (AEAD tag mismatch)")]
    Authentication,

    /// No vault row has been stored yet.
    #[error("no vault row stored yet")]
    NotFound,

    /// Blob/payload layout problem: unsupported version, short fields, bad
    /// bounds. The message names the problem, never the secret.
    #[error("vault blob format: {0}")]
    Format(&'static str),

    /// The configured KDF parameters cannot be built.
    #[error("invalid KDF parameters")]
    KdfParams,

    /// Argon2 KDF failure (e.g. password longer than the algorithm limit).
    #[error("KDF failure: {0}")]
    Kdf(#[from] argon2::Error),

    /// AEAD encryption-side failure (should not occur with valid inputs).
    #[error("encryption failure: {0}")]
    Encryption(String),

    /// The caller's check refused a gated password change after the old
    /// password had opened the vault (P6-V16b). Nothing was written.
    #[error("vault change refused by the caller's check")]
    Refused,

    /// Another write changed the vault row between this change's read and
    /// its write, on every try (P6-V17-F1). Nothing was written; the
    /// caller can say "try again".
    #[error("the vault changed during the write; try again")]
    Changed,
}

/// Backup envelope failures (header magic / version / length / checksum).
#[derive(Debug, Error)]
pub enum BackupError {
    /// The 8-byte magic does not match: not a Raptor Lite wallet backup.
    #[error("bad magic (not a Raptor Lite wallet backup)")]
    BadMagic,

    /// Header is present but names an unknown format version.
    #[error("unsupported format version {0}")]
    UnsupportedVersion(u32),

    /// File is shorter (or longer) than the header declares.
    #[error("truncated or malformed file")]
    Truncated,

    /// SHA-256 checksum over the payload does not match: tampered or
    /// corrupted backup.
    #[error("checksum mismatch (tampered or corrupted backup)")]
    ChecksumMismatch,
}
