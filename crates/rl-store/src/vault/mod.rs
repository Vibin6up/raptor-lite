//! The encrypted secret store — the one secret at rest (PLAN §6.2).
//!
//! Layout: one row in the `vault` table.
//!
//! - `nonce` column: 24-byte XChaCha20-Poly1305 nonce, fresh on every write;
//! - `blob` column: envelope v3 (P6-V09; v2 = the same layout with the
//!   password bytes as typed, still read) —
//!   `[u8 version = 3][u32 LE m_kib][u32 LE t][u32 LE p][16-byte KDF salt]
//!   [ciphertext]`, where the ciphertext is XChaCha20-Poly1305 over the
//!   serialized secrets (payload: `[u8 payload version][len+mnemonic]
//!   [len+passphrase][count][len+WIF...]`, then payload version 2's tagged
//!   extensions: the bound account xpub, the "ask again" flag, the
//!   two-step unlock secret, reset-code hash and reset record) and the
//!   29-byte header is the AEAD associated data.
//!
//! The wallet password is stretched with Argon2id (m = 64 MiB, t = 3,
//! p = 1 — PLAN §6.2, ADR-0005) into the 32-byte key, using the
//! parameters recorded in the blob header. A wrong password produces a
//! key that fails the AEAD tag check → [`crate::error::VaultError::Authentication`],
//! never a panic. Secrets are `Zeroizing` (zeroized on drop) and no type in
//! this module leaks material through `Debug`.

mod blob;
mod kdf;
mod secrets;
mod store;

pub use blob::{HEADER_LEN, NONCE_LEN};
pub use kdf::{
    ARGON2_MEMORY_KIB, ARGON2_PARALLELISM, ARGON2_TIME, KEY_LEN, KdfParams, SALT_LEN,
    measure_unlock,
};
pub use secrets::{PAYLOAD_VERSION, RESET_HASH_LEN, TOTP_SECRET_LEN, VaultSecrets};
