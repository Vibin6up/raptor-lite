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

    /// The wallet database was made by a newer Raptor Lite: its schema
    /// version is past the newest migration this build knows. Open is
    /// refused before anything is written to it (forward-only migrations
    /// cannot downgrade).
    #[error("This wallet was made by a newer version of Raptor Lite. Update the app to open it.")]
    NewerWallet,

    /// Vault (KDF / AEAD / blob) failure.
    #[error("vault: {0}")]
    Vault(#[from] VaultError),

    /// Backup envelope failure (magic / version / length / password / MAC).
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

/// Backup envelope failures (`crate::backup::decode` lists the order).
#[derive(Debug, Error)]
pub enum BackupError {
    /// The 8-byte magic does not match: not a Raptor Lite wallet backup.
    #[error("bad magic (not a Raptor Lite wallet backup)")]
    BadMagic,

    /// Header is present but names an unknown format version.
    #[error("unsupported format version {0}")]
    UnsupportedVersion(u32),

    /// Format version 1: its only check was an unkeyed SHA-256, so the file
    /// cannot be told from an edited one. Never read (P6-X02, finding 201).
    #[error("format version 1 is not authenticated and is no longer read; make a new backup")]
    LegacyVersion,

    /// File is shorter (or longer) than the header declares.
    #[error("truncated or malformed file")]
    Truncated,

    /// The file, or the database image for a new backup, is larger than a
    /// backup may be (`crate::backup::MAX_PAYLOAD_LEN`). Nothing was read.
    #[error("too large for a wallet backup")]
    TooLarge,

    /// The header's KDF cost is outside the vault's bounds (or the KDF
    /// refused to run). Checked before any KDF run.
    #[error("invalid KDF parameters in the backup header")]
    KdfParams,

    /// The password check tag does not match: a wrong password (or a
    /// change inside the header fields the tag covers).
    #[error("wrong password for this backup")]
    Authentication,

    /// The password is right but the file MAC does not match: the file was
    /// changed or damaged after it was written.
    #[error("the backup file was changed or is damaged (MAC mismatch)")]
    Tampered,
}
