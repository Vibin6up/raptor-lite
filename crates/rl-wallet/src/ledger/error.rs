//! Errors surfaced by the ledger (P3-B1-1, PLAN §6.3).

use thiserror::Error;

/// Typed failures of [`crate::ledger::Ledger`] operations.
///
/// Every variant is a real failure state; nothing here panics on data from
/// disk (AGENTS.md rule 5).
#[derive(Debug, Error)]
pub enum LedgerError {
    /// The store layer failed (missing file, migration failure, …).
    #[error("store: {0}")]
    Store(#[from] rl_store::StoreError),

    /// A SQL operation failed.
    #[error("sql: {0}")]
    Sql(#[from] rusqlite::Error),

    /// A filesystem operation failed.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    /// A stored transaction could not be decoded.
    #[error("decoding stored tx: {0}")]
    Decode(String),

    /// A row in the ledger tables was structurally corrupt (wrong-length
    /// hash, unparseable status, …).
    #[error("corrupt ledger row: {0}")]
    Corrupt(String),
}
