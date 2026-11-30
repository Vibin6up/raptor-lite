#![forbid(unsafe_code)]
//! Wallet persistence for Raptor Lite (PLAN §4.6 layout, §6.2 secrets at rest).
//!
//! This crate owns `wallet.sqlite` — the per-wallet database holding keys
//! (xpubs only), addresses, the address book, transactions, UTXOs and
//! settings, plus the single encrypted vault row that is the *only* secret
//! at rest (PLAN §6.2): the wallet password is stretched with Argon2id into
//! a 32-byte key that encrypts the serialized secrets (mnemonic, BIP39
//! passphrase, imported WIFs) with XChaCha20-Poly1305. See ADR-0005 for the
//! final vault parameters, measured unlock time and the backup format.
//!
//! Rules enforced here:
//! - no `Debug`/`Display` leak of secret material (masked views only);
//! - seed material is zeroized on drop (`zeroize`);
//! - wrong passwords fail at the AEAD tag check as a typed error, never a
//!   panic;
//! - schema changes are forward migrations only (mirrors the A2
//!   chain-storage framework: a `schema_version` ledger + ordered `up`
//!   steps).

pub mod backup;
pub mod db;
pub mod error;
pub mod migrations;
pub mod second_factor;
pub mod vault;

#[doc(hidden)]
/// Test helpers shared by this crate's integration tests and by later
/// wallet-lane crates (P2-B2/B3) that exercise a real `WalletDb`.
pub mod testing {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A unique temp directory for one test (best-effort cleanup by the
    /// test itself). No `tempfile` dependency (deps-allowlist is closed).
    pub fn temp_dir(tag: &str) -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p =
            std::env::temp_dir().join(format!("rl-store-{tag}-{}-{nanos}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&p);
        p
    }
}

pub use db::WalletDb;
pub use error::{BackupError, StoreError, VaultError};
pub use second_factor::{ResetKind, SecondFactorState};
pub use vault::{NONCE_LEN, SALT_LEN, VaultSecrets, VaultSnapshot};
