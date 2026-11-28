//! Key layer (P2-B2): BIP39/32/44 keychain + watch-only + imported keys.
//!
//! Re-exports the public surface so callers can write
//! `rl_wallet::keys::Mnemonic` / `Keychain` / `GapPolicy` / `WatchOnly` /
//! `ImportedAccount`.

pub mod derivation;
pub mod errors;
pub mod gap;
pub mod imported;
pub mod mnemonic;
pub mod watch_only;

pub use derivation::{AccountCounters, Keychain, network_kind};
pub use errors::KeyError;
pub use gap::{DEFAULT_GAP, GapError, GapPolicy, MAX_DERIVATION_INDEX};
pub use imported::{ImportedAccount, ImportedKey};
pub use mnemonic::Mnemonic;
pub use watch_only::WatchOnly;
