//! Blob envelope and AEAD operations.
//!
//! Envelope v3 / v2 (the `vault.blob` column; same layout):
//! ```text
//! [u8 envelope_version = 3 or 2][u32 LE m_kib][u32 LE t][u32 LE p][16-byte KDF salt][ciphertext]
//! ```
//! The 29-byte header (version + recorded KDF parameters + salt) is the
//! AEAD associated data, so any single flipped header byte fails the tag
//! check. Ciphertext = XChaCha20-Poly1305 (the `XChaCha20Poly1305` type
//! from `chacha20poly1305` 0.11) over the serialized secrets, with the
//! 24-byte nonce kept in the `vault.nonce` column — a fresh random nonce
//! on every write (PLAN §6.2). Decryption with a wrong password fails the
//! AEAD tag check and maps to [`VaultError::Authentication`]. Envelopes
//! whose version byte is not 2 or 3 (including the pre-P2-B1-F2 v1 layout)
//! are rejected with [`VaultError::Format`]; there is no migration — the v1
//! vault only ever existed in tests.
//!
//! P6-V09 (finding 064 card 2) — the password encoding: **v3** is the v2
//! layout byte for byte, and its version byte says the password was
//! Unicode NFC-normalised before the KDF ([`PasswordEncoding::Nfc`]).
//! Every write is v3. A **v2** envelope records no encoding: it derives
//! from the password bytes as typed ([`PasswordEncoding::Raw`]), so every
//! vault written before V09 still opens with its existing password. The
//! version byte is part of the associated data, so 3 → 2 fails the tag.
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

use super::kdf::{KEY_LEN, KdfParams, SALT_LEN};
use crate::error::VaultError;

/// Current envelope version byte (v3: KDF parameters in the header, the
/// password NFC-normalised before the KDF — P6-V09).
pub const ENVELOPE_VERSION: u8 = 3;
/// The pre-V09 envelope version: the same layout, the password bytes as
/// typed (still read, never written).
pub const ENVELOPE_VERSION_RAW_PASSWORD: u8 = 2;

/// How the password was turned into KDF input bytes, as recorded by the
/// envelope version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordEncoding {
    /// v2: the bytes as typed.
    Raw,
    /// v3: Unicode NFC of the password.
    Nfc,
}

/// The encoding an envelope version records; any other version is a
/// [`VaultError::Format`].
fn encoding_of(version: u8) -> Result<PasswordEncoding, VaultError> {
    match version {
        ENVELOPE_VERSION => Ok(PasswordEncoding::Nfc),
        ENVELOPE_VERSION_RAW_PASSWORD => Ok(PasswordEncoding::Raw),
        _ => Err(VaultError::Format("unsupported envelope version")),
    }
}
/// XChaCha20-Poly1305 nonce size (bytes).
pub const NONCE_LEN: usize = 24;
/// Poly1305 authentication tag length (bytes, RFC 8439).
pub const TAG_LEN: usize = 16;
/// Header size: version byte + three little-endian u32 KDF parameters +
/// the KDF salt (29 bytes).
pub const HEADER_LEN: usize = 1 + 3 * 4 + SALT_LEN;
/// Minimum envelope size: header + empty-message tag (the ciphertext
/// always carries at least the tag).
pub const MIN_ENVELOPE_LEN: usize = HEADER_LEN + TAG_LEN;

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

/// Serialize the v2 header: version + KDF parameters (little-endian) +
/// salt.
fn build_header(params: &KdfParams, salt: &[u8; SALT_LEN]) -> [u8; HEADER_LEN] {
    let mut header = [0_u8; HEADER_LEN];
    header[0] = ENVELOPE_VERSION;
    header[1..5].copy_from_slice(&params.m_kib.to_le_bytes());
    header[5..9].copy_from_slice(&params.t.to_le_bytes());
    header[9..13].copy_from_slice(&params.p.to_le_bytes());
    header[13..HEADER_LEN].copy_from_slice(salt);
    header
}

/// Parse the header of a stored envelope: the recorded KDF parameters, the
/// salt and the password encoding its version records. Cheap and
/// allocation-free — it runs before any KDF run. A caller must run
/// [`KdfParams::validate`] on the returned parameters before deriving; a
/// version byte other than 2 or 3 (including v1) is a
/// [`VaultError::Format`].
pub fn header(envelope: &[u8]) -> Result<(KdfParams, &[u8], PasswordEncoding), VaultError> {
    if envelope.len() < MIN_ENVELOPE_LEN {
        return Err(VaultError::Format("envelope too short"));
    }
    let encoding = encoding_of(envelope[0])?;
    let m_kib = u32::from_le_bytes([envelope[1], envelope[2], envelope[3], envelope[4]]);
    let t = u32::from_le_bytes([envelope[5], envelope[6], envelope[7], envelope[8]]);
    let p = u32::from_le_bytes([envelope[9], envelope[10], envelope[11], envelope[12]]);
    Ok((
        KdfParams { m_kib, t, p },
        &envelope[13..HEADER_LEN],
        encoding,
    ))
}

/// Encrypt `plaintext` under `key`; returns the v2 envelope (the header
/// carries `params` and `salt`) and the nonce to store beside it. The
/// 29-byte header is the AEAD associated data.
pub fn encrypt(
    key: &[u8; KEY_LEN],
    plaintext: &[u8],
    salt: &[u8; SALT_LEN],
    params: &KdfParams,
) -> Result<(Vec<u8>, [u8; NONCE_LEN]), VaultError> {
    let nonce = random_nonce();
    let nonce_ref = nonce_array(&nonce)?;
    let header = build_header(params, salt);
    // In-place buffer = message || (zeroed space for the postfix tag);
    // after the call the last TAG_LEN bytes hold the tag.
    let mut buffer = vec![0_u8; plaintext.len() + TAG_LEN];
    buffer[..plaintext.len()].copy_from_slice(plaintext);
    cipher(key)?
        .encrypt_in_place(nonce_ref, &header, &mut buffer)
        .map_err(|_| VaultError::Encryption("in-place encrypt failed".to_string()))?;
    let mut envelope = Vec::with_capacity(HEADER_LEN + buffer.len());
    envelope.extend_from_slice(&header);
    envelope.extend_from_slice(&buffer);
    Ok((envelope, nonce))
}

/// Decrypt an envelope under `key`. The 29-byte header is the AEAD
/// associated data, so a flipped header byte fails the tag check. A wrong
/// password (or a header flip) → [`VaultError::Authentication`] (typed,
/// never a panic).
pub fn decrypt(
    envelope: &[u8],
    nonce: &[u8; NONCE_LEN],
    key: &[u8; KEY_LEN],
) -> Result<Vec<u8>, VaultError> {
    if envelope.len() < MIN_ENVELOPE_LEN {
        return Err(VaultError::Format("envelope too short"));
    }
    encoding_of(envelope[0])?;
    let ciphertext = &envelope[HEADER_LEN..];
    let nonce_ref = nonce_array(nonce)?;
    // In-place buffer = ciphertext (message || tag); on success the leading
    // `len - TAG_LEN` bytes are the plaintext.
    let mut buffer = ciphertext.to_vec();
    cipher(key)?
        .decrypt_in_place(nonce_ref, &envelope[..HEADER_LEN], &mut buffer)
        .map_err(|_| VaultError::Authentication)?;
    buffer.truncate(buffer.len().saturating_sub(TAG_LEN));
    Ok(buffer)
}

fn cipher(key: &[u8; KEY_LEN]) -> Result<XChaCha20Poly1305, VaultError> {
    XChaCha20Poly1305::new_from_slice(key).map_err(|e| VaultError::Encryption(e.to_string()))
}

/// The header bytes of a stored envelope, exactly as stored (P6-V16b): the
/// AEAD associated data, and what [`encrypt_with_header`] copies when a
/// vault is re-sealed under the same key.
pub fn header_bytes(envelope: &[u8]) -> Result<&[u8], VaultError> {
    if envelope.len() < MIN_ENVELOPE_LEN {
        return Err(VaultError::Format("envelope too short"));
    }
    Ok(&envelope[..HEADER_LEN])
}

/// Re-seal `plaintext` under the SAME `key`, with the stored `header`
/// copied verbatim and a fresh random nonce (P6-V16b: an in-place vault
/// update such as turning two-step unlock on). Nothing is re-derived, so
/// the envelope keeps the exact KDF parameters, salt and anything else the
/// header records; only the payload and the nonce change. The header is
/// the AEAD associated data, as in [`encrypt`].
pub fn encrypt_with_header(
    key: &[u8; KEY_LEN],
    plaintext: &[u8],
    header: &[u8],
) -> Result<(Vec<u8>, [u8; NONCE_LEN]), VaultError> {
    let nonce = random_nonce();
    let nonce_ref = nonce_array(&nonce)?;
    let mut buffer = vec![0_u8; plaintext.len() + TAG_LEN];
    buffer[..plaintext.len()].copy_from_slice(plaintext);
    cipher(key)?
        .encrypt_in_place(nonce_ref, header, &mut buffer)
        .map_err(|_| VaultError::Encryption("in-place encrypt failed".to_string()))?;
    let mut envelope = Vec::with_capacity(header.len() + buffer.len());
    envelope.extend_from_slice(header);
    envelope.extend_from_slice(&buffer);
    Ok((envelope, nonce))
}
