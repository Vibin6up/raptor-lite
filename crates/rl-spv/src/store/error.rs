//! Typed errors for the header store (PLAN §4.6).
//!
//! Rule 5: library code never panics on data from network or disk — every
//! corruption, missing piece, or schema conflict surfaces as a [`StoreError`].
//! `HeaderChain`-side errors live in [`crate::chain::ChainError`].

use std::path::PathBuf;

use ruint::Uint;

/// One `headers.dat` record: an 80-byte `BlockHeader` (spec 01 layout).
pub const RECORD_SIZE: u64 = 80;

/// 256-bit chain work.
pub type U256 = Uint<256, 4>;

/// Typed error for every store operation (never `panic!` — rule 5).
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// An OS-level failure (file, mmap, sqlite handle).
    #[error("io error: {0}")]
    Io(#[source] std::io::Error),

    /// A SQLite failure.
    #[error("sqlite error: {0}")]
    Sql(#[source] rusqlite::Error),

    /// An encoding-layer failure.
    #[error("encoding error: {0}")]
    Encode(#[source] rl_primitives::EncodeError),

    /// An encoding-layer failure on input.
    #[error("decode error: {0}")]
    Decode(#[source] rl_primitives::DecodeError),

    /// `headers.dat` ends mid-record (torn write / truncation).
    #[error("headers.dat: truncated record ({file_len} bytes total; {rem} of {RECORD_SIZE} left)")]
    TruncatedRecord { file_len: u64, rem: u64 },

    /// A record's bytes do not decode, or its prev link does not match the
    /// record below it (a corrupted link byte is caught here on read).
    #[error("record at height {height} is corrupt: {reason}")]
    CorruptRecord { height: u64, reason: &'static str },

    /// `height` is outside `[base_height, base_height + len)`.
    #[error("height {height} is not in the store (base {base}, {len} records)")]
    UnknownHeight { height: u64, base: u64, len: u64 },

    /// The appended header's prev hash does not match the current last
    /// record (the link check of `headers.dat`).
    #[error("cannot append: broken prev link (expected {expected}, got {got})")]
    BrokenLink {
        expected: rl_primitives::Hash256,
        got: rl_primitives::Hash256,
    },

    /// `chain.sqlite` is missing in a directory opened for cold use.
    #[error("no chain store at {dir} (create it with Store::create)")]
    MissingStore { dir: PathBuf },

    /// A required meta row is absent or unparseable.
    #[error("meta row missing or invalid: {key}")]
    MissingMeta { key: &'static str },

    /// The database schema is newer than this build supports (forward-only
    /// migrations — we never downgrade).
    #[error("schema version {found} is newer than supported {supported} (forward-only migrations)")]
    UnsupportedSchemaVersion { found: i64, supported: i64 },

    /// A migration step failed.
    #[error("migration v{version} failed: {message}")]
    Migration { version: i64, message: String },

    /// The checkpoint table lacks one of Core's five checkpoints (spec 15).
    #[error("checkpoint table: missing Core checkpoint at height {height}")]
    MissingCheckpoint { height: u64 },

    /// A Core checkpoint height is present with a different hash.
    #[error("checkpoint table: height {height} does not match the Core checkpoint hash")]
    CheckpointHashMismatch { height: u64 },

    /// The checkpoint at the nMinimumChainWork height carries too little
    /// cumulative work.
    #[error("checkpoint at height {height}: chainwork {have} below nMinimumChainWork {minimum}")]
    BelowMinimumChainWork {
        height: u64,
        have: U256,
        minimum: U256,
    },

    /// Checkpoint heights are not strictly ascending in the input.
    #[error("checkpoint table: unsorted at height {height}")]
    UnsortedCheckpoints { height: u64 },

    /// The checkpoint table contains a duplicate height.
    #[error("checkpoint table: duplicate at height {height}")]
    DuplicateCheckpoint { height: u64 },

    /// An encoded `BlockHeader` does not fill exactly one record.
    #[error("encoded header is {got} bytes; a record is {expected}")]
    RecordSizeMismatch { got: usize, expected: u64 },
}
