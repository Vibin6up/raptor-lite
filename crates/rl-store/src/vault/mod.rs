//! The encrypted secret store — the one secret at rest (PLAN §6.2).
//!
//! Layout: one row in the `vault` table.
//!
//! - `nonce` column: 24-byte XChaCha20-Poly1305 nonce, fresh on every write;
//! - `blob` column: `[u8 envelope version][16-byte KDF salt][ciphertext]`,
//!   where the ciphertext is XChaCha20-Poly1305 over the serialized secrets
//!   (payload: `[u8 payload version][len+mnemonic][len+passphrase]
//!   [count][len+WIF...]`).
//!
//! The wallet password is stretched with Argon2id (m = 32 MiB, t = 1, p = 1
//! — ADR-0005) into the 32-byte key. A wrong password produces a key that
//! fails the AEAD tag check → [`crate::error::VaultError::Authentication`],
//! never a panic. Secrets are `Zeroizing` (zeroized on drop) and no type in
//! this module leaks material through `Debug`.

mod blob;
mod kdf;
mod secrets;
mod store;

pub use blob::NONCE_LEN;
pub use kdf::{
    ARGON2_MEMORY_KIB, ARGON2_PARALLELISM, ARGON2_TIME, KEY_LEN, SALT_LEN, measure_unlock,
};
pub use secrets::VaultSecrets;
