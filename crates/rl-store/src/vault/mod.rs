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
#[cfg(feature = "test-support")]
pub use kdf::kdf_runs_with;
pub use kdf::{
    ARGON2_MEMORY_KIB, ARGON2_PARALLELISM, ARGON2_TIME, KEY_LEN, KdfParams, SALT_LEN,
    measure_unlock,
};
pub use secrets::{PAYLOAD_VERSION, RESET_HASH_LEN, TOTP_SECRET_LEN, VaultSecrets};
pub use store::VaultSnapshot;

pub(crate) use blob::random_salt;

/// One KDF run over the NFC form of `password` (the encoding every new
/// vault write uses) with explicit, validated parameters. For the backup
/// envelope's keys (`crate::backup`, P6-X02): its salt is its own, so the
/// result is never a vault key.
pub(crate) fn derive_nfc_key(
    params: &KdfParams,
    password: &[u8],
    salt: &[u8],
) -> Result<zeroize::Zeroizing<[u8; KEY_LEN]>, crate::error::VaultError> {
    let input = store::kdf_input(password, blob::PasswordEncoding::Nfc);
    kdf::derive_key_with(params, &input, salt)
}
