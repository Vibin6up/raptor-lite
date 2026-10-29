//! Blob envelope and AEAD operations.
//!
//! Envelope (the `vault.blob` column):
//! ```text
//! [u8 envelope_version = 1][16-byte KDF salt][ciphertext]
//! ```
//! Ciphertext = XChaCha20-Poly1305 (the `XChaCha20Poly1305` type from
//! `chacha20poly1305` 0.11) over the serialized secrets, with the 24-byte
//! nonce kept in the `vault.nonce` column — a fresh random nonce on every
//! write (PLAN §6.2). Decryption with a wrong password fails the AEAD
//! tag check and maps to [`VaultError::Authentication`].
//!
//! Only `AeadInOut` from the (re-exported) aead crate is used: the `aead`
//! crate itself is not a direct dependency of this crate, and
//! `chacha20poly1305` re-exports `AeadInOut` but not the alloc-based `Aead`
//! convenience trait, so the in-place API is the one we can call.

use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::array::Array;
use chacha20poly1305::aead::consts::U24;
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use rand::RngExt;

use super::kdf::{KEY_LEN, SALT_LEN};
use crate::error::VaultError;

/// Current envelope version byte.
pub const ENVELOPE_VERSION: u8 = 1;
/// XChaCha20-Poly1305 nonce size (bytes).
pub const NONCE_LEN: usize = 24;
/// Poly1305 authentication tag length (bytes, RFC 8439).
pub const TAG_LEN: usize = 16;
/// Minimum envelope size: version + salt + empty-message tag (the ciphertext
/// always carries at least the tag).
pub const MIN_ENVELOPE_LEN: usize = 1 + SALT_LEN + TAG_LEN;

/// A fresh random 24-byte nonce (OS CSPRNG via `rand`).
pub fn random_nonce() -> [u8; NONCE_LEN] {
    rand::rng().random()
}

/// A fresh random 16-byte KDF salt.
pub fn random_salt() -> [u8; SALT_LEN] {
    rand::rng().random()
}

/// Borrow a byte slice as the fixed-size hybrid-array nonce. The length is
/// fixed by the array type, so a mismatch is impossible for well-typed
/// input — the `Result` exists only so no panic path can ever fire.
fn nonce_array(nonce: &[u8; NONCE_LEN]) -> Result<&Array<u8, U24>, VaultError> {
    let bytes: &[u8] = nonce;
    bytes
        .try_into()
        .map_err(|_| VaultError::Format("nonce length mismatch"))
}

/// Encrypt `plaintext` under `key` with a fresh nonce; returns the
/// envelope and the nonce to store beside it.
pub fn encrypt(
    key: &[u8; KEY_LEN],
    plaintext: &[u8],
    salt: &[u8; SALT_LEN],
) -> Result<(Vec<u8>, [u8; NONCE_LEN]), VaultError> {
    let nonce = random_nonce();
    let nonce_ref = nonce_array(&nonce)?;
    // In-place buffer = message || (zeroed space for the postfix tag);
    // after the call the last TAG_LEN bytes hold the tag.
    let mut buffer = vec![0_u8; plaintext.len() + TAG_LEN];
    buffer[..plaintext.len()].copy_from_slice(plaintext);
    cipher(key)?
        .encrypt_in_place(nonce_ref, b"", &mut buffer)
        .map_err(|_| VaultError::Encryption("in-place encrypt failed".to_string()))?;
    let mut envelope = Vec::with_capacity(1 + SALT_LEN + buffer.len());
    envelope.push(ENVELOPE_VERSION);
    envelope.extend_from_slice(salt);
    envelope.extend_from_slice(&buffer);
    Ok((envelope, nonce))
}

/// Decrypt an envelope under `key`. A wrong password fails the AEAD tag
/// check → [`VaultError::Authentication`] (typed, never a panic).
pub fn decrypt(
    envelope: &[u8],
    nonce: &[u8; NONCE_LEN],
    key: &[u8; KEY_LEN],
) -> Result<Vec<u8>, VaultError> {
    if envelope.len() < MIN_ENVELOPE_LEN {
        return Err(VaultError::Format("envelope too short"));
    }
    if envelope[0] != ENVELOPE_VERSION {
        return Err(VaultError::Format("unsupported envelope version"));
    }
    let ciphertext = &envelope[1 + SALT_LEN..];
    let nonce_ref = nonce_array(nonce)?;
    // In-place buffer = ciphertext (message || tag); on success the leading
    // `len - TAG_LEN` bytes are the plaintext.
    let mut buffer = ciphertext.to_vec();
    cipher(key)?
        .decrypt_in_place(nonce_ref, b"", &mut buffer)
        .map_err(|_| VaultError::Authentication)?;
    buffer.truncate(buffer.len().saturating_sub(TAG_LEN));
    Ok(buffer)
}

fn cipher(key: &[u8; KEY_LEN]) -> Result<XChaCha20Poly1305, VaultError> {
    XChaCha20Poly1305::new_from_slice(key).map_err(|e| VaultError::Encryption(e.to_string()))
}
