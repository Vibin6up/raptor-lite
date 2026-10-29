//! Vault row operations on [`WalletDb`]: store, load, change password.
//!
//! All plaintext secret material is held in `Zeroizing` locals and is wiped
//! when each function returns. The wallet password itself never leaves the
//! process (never logged, never stored — only its Argon2id output, with a
//! per-write salt, touches disk).

use rusqlite::OptionalExtension;
use zeroize::Zeroizing;

use super::blob;
use super::kdf;
use super::secrets::VaultSecrets;
use crate::db::WalletDb;
use crate::error::{StoreError, VaultError};

/// The single vault row id (table constraint: `CHECK (id = 1)`).
pub const ROW_ID: i64 = 1;

const SELECT_ROW: &str = "SELECT nonce, blob FROM vault WHERE id = ?1";
const UPSERT_ROW: &str = "
    INSERT INTO vault (id, nonce, blob) VALUES (1, ?1, ?2)
    ON CONFLICT(id) DO UPDATE SET
        nonce      = excluded.nonce,
        blob       = excluded.blob,
        updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')";

impl WalletDb {
    /// Store (create or replace) the vault row: fresh KDF salt + fresh
    /// 24-byte nonce, XChaCha20-Poly1305 under a key derived from
    /// `password`.
    pub fn store_vault(&self, password: &[u8], secrets: &VaultSecrets) -> Result<(), StoreError> {
        let salt = blob::random_salt();
        let key = kdf::derive_key(password, &salt)?;
        let plaintext = Zeroizing::new(secrets.serialize());
        let (envelope, nonce) = blob::encrypt(&key, &plaintext, &salt)?;
        self.conn()
            .execute(UPSERT_ROW, rusqlite::params![nonce, envelope])?;
        Ok(())
    }

    /// Decrypt the vault row with `password`.
    ///
    /// Errors: [`VaultError::NotFound`] if no row is stored;
    /// [`VaultError::Authentication`] if the password is wrong (AEAD tag
    /// check) — the intended wrong-password failure path.
    pub fn load_vault(&self, password: &[u8]) -> Result<VaultSecrets, StoreError> {
        let (nonce_bytes, envelope) = read_row(self.conn(), ROW_ID)?;
        let nonce = parse_nonce(&nonce_bytes)?;
        let salt = envelope_salt(&envelope)?;
        let key = kdf::derive_key(password, salt)?;
        let plaintext = Zeroizing::new(blob::decrypt(&envelope, &nonce, &key)?);
        Ok(VaultSecrets::deserialize(&plaintext)?)
    }

    /// Whether a vault row has been stored yet.
    pub fn has_vault(&self) -> Result<bool, StoreError> {
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .conn()
            .query_row(SELECT_ROW, [ROW_ID], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row.is_some())
    }

    /// Re-encrypt the vault under `new_password`: derive the new key,
    /// re-encrypt the same secrets, and swap the row — the old blob is
    /// invalidated in the same transaction. Verifying `old_password` first
    /// means a wrong old password fails with [`VaultError::Authentication`]
    /// and the row is untouched (the transaction rolls back on drop).
    pub fn change_password(
        &self,
        old_password: &[u8],
        new_password: &[u8],
    ) -> Result<(), StoreError> {
        let tx = self.conn().unchecked_transaction()?;
        let (nonce_bytes, envelope) = read_row(&tx, ROW_ID)?;
        let nonce = parse_nonce(&nonce_bytes)?;
        let salt = envelope_salt(&envelope)?;

        // Verify the old password at the AEAD tag check, then wipe that
        // plaintext before deriving anything for the new password.
        let old_key = kdf::derive_key(old_password, salt)?;
        let plaintext = Zeroizing::new(blob::decrypt(&envelope, &nonce, &old_key)?);
        let secrets = VaultSecrets::deserialize(&plaintext)?;
        drop(plaintext);

        let new_salt = blob::random_salt();
        let new_key = kdf::derive_key(new_password, &new_salt)?;
        let repackaged = Zeroizing::new(secrets.serialize());
        let (new_envelope, new_nonce) = blob::encrypt(&new_key, &repackaged, &new_salt)?;

        tx.execute(UPSERT_ROW, rusqlite::params![new_nonce, new_envelope])?;
        tx.commit()?;
        Ok(())
    }
}

/// Read the vault row; `None`-like state is the typed [`VaultError::NotFound`].
fn read_row(conn: &rusqlite::Connection, id: i64) -> Result<(Vec<u8>, Vec<u8>), StoreError> {
    let row: Option<(Vec<u8>, Vec<u8>)> = conn
        .query_row(SELECT_ROW, [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    row.ok_or(StoreError::Vault(VaultError::NotFound))
}

fn parse_nonce(nonce_bytes: &[u8]) -> Result<[u8; blob::NONCE_LEN], VaultError> {
    if nonce_bytes.len() != blob::NONCE_LEN {
        return Err(VaultError::Format("stored nonce has wrong length"));
    }
    let mut nonce = [0_u8; blob::NONCE_LEN];
    nonce.copy_from_slice(nonce_bytes);
    Ok(nonce)
}

/// Extract the KDF salt from the envelope (bytes 1..1+SALT_LEN).
fn envelope_salt(envelope: &[u8]) -> Result<&[u8], VaultError> {
    if envelope.len() < blob::MIN_ENVELOPE_LEN {
        return Err(VaultError::Format("envelope too short"));
    }
    Ok(&envelope[1..1 + kdf::SALT_LEN])
}
