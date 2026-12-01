//! Vault row operations on [`WalletDb`]: store, load, change password.
//!
//! All plaintext secret material is held in `Zeroizing` locals and is wiped
//! when each function returns. The wallet password itself never leaves the
//! process (never logged, never stored — a key is derived from it with
//! Argon2id and the per-write salt; only the salt, the parameters and the
//! ciphertext touch disk). Since P6-V09 the password is NFC-normalised
//! before the KDF for every new write (envelope v3); a v2 envelope keeps
//! the bytes as typed.

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use super::blob::{self, PasswordEncoding};
use super::kdf::{self, KdfParams};
use super::secrets::VaultSecrets;
use crate::db::WalletDb;
use crate::error::{StoreError, VaultError};

/// The single vault row id (table constraint: `CHECK (id = 1)`).
pub const ROW_ID: i64 = 1;

/// P6-V17-F1 (review A): how many times a vault change starts again from a
/// fresh read when the row changed between its read and its write, before
/// it gives up with [`VaultError::Changed`].
const WRITE_ROUNDS: usize = 3;

const SELECT_ROW: &str = "SELECT nonce, blob FROM vault WHERE id = ?1";
const UPSERT_ROW: &str = "
    INSERT INTO vault (id, nonce, blob) VALUES (1, ?1, ?2)
    ON CONFLICT(id) DO UPDATE SET
        nonce      = excluded.nonce,
        blob       = excluded.blob,
        updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')";

/// The sealed vault row at one moment (P6-X140, [`WalletDb::vault_snapshot`]).
pub struct VaultSnapshot((Vec<u8>, Vec<u8>));

impl WalletDb {
    /// Store (create or replace) the vault row with the current KDF
    /// parameters (PLAN §6.2 / ADR-0005): fresh KDF salt + fresh 24-byte
    /// nonce, XChaCha20-Poly1305 under a key derived from `password`, the
    /// parameters recorded in the v2 envelope header.
    pub fn store_vault(&self, password: &[u8], secrets: &VaultSecrets) -> Result<(), StoreError> {
        self.store_vault_with_params(password, secrets, &KdfParams::current())
    }

    /// Store the vault row with explicit KDF parameters (recorded in the
    /// v2 envelope header). The wallet API always uses the current
    /// constants; this exists so integration tests can exercise lighter
    /// parameters on the decode path.
    #[doc(hidden)]
    pub fn store_vault_with_params(
        &self,
        password: &[u8],
        secrets: &VaultSecrets,
        params: &KdfParams,
    ) -> Result<(), StoreError> {
        let salt = blob::random_salt();
        let input = kdf_input(password, PasswordEncoding::Nfc);
        let key = kdf::derive_key_with(params, &input, &salt)?;
        drop(input);
        let plaintext = Zeroizing::new(secrets.serialize());
        let (envelope, nonce) = blob::encrypt(&key, &plaintext, &salt, params)?;
        self.conn()
            .execute(UPSERT_ROW, rusqlite::params![nonce, envelope])?;
        Ok(())
    }

    /// Overwrite the stored vault row's blob with raw bytes (crafted
    /// envelopes in integration tests). Not part of the wallet API.
    #[doc(hidden)]
    pub fn replace_vault_blob(&self, blob_bytes: &[u8]) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE vault SET blob = ?1 WHERE id = 1",
            rusqlite::params![blob_bytes],
        )?;
        Ok(())
    }

    /// Decrypt the vault row with `password`.
    ///
    /// The v2 envelope header carries the KDF parameters that encrypted
    /// the row; they are validated before any KDF run, so hostile values
    /// fail with typed [`VaultError::KdfParams`] — no panic, no large
    /// allocation (AGENTS rule 5).
    ///
    /// Errors: [`VaultError::NotFound`] if no row is stored;
    /// [`VaultError::Authentication`] if the password is wrong (AEAD tag
    /// check) — the intended wrong-password failure path.
    pub fn load_vault(&self, password: &[u8]) -> Result<VaultSecrets, StoreError> {
        let (nonce_bytes, envelope) = read_row(self.conn(), ROW_ID)?;
        let nonce = parse_nonce(&nonce_bytes)?;
        let (params, salt, encoding) = blob::header(&envelope)?;
        params.validate()?;
        let input = kdf_input(password, encoding);
        let key = kdf::derive_key_with(&params, &input, salt)?;
        drop(input);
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
    /// and the row is untouched (nothing is written before that check).
    ///
    /// P6-G01 (finding 045): the commit IS the password change — after it,
    /// only `new_password` works. The WAL checkpoint that purges the
    /// pre-change envelope is best-effort cleanup: it retries briefly, and
    /// if the WAL stays busy (a reader during a sync) the function still
    /// returns `Ok(())`, remembering the checkpoint as pending so
    /// [`WalletDb::run_pending_checkpoint`] finishes it at the next quiet
    /// moment (lock, drop, open). A wrong old password still fails with
    /// `Authentication` before any commit.
    pub fn change_password(
        &self,
        old_password: &[u8],
        new_password: &[u8],
    ) -> Result<(), StoreError> {
        self.change_password_gated(old_password, new_password, &mut |_| true)
    }

    /// [`Self::change_password`] with a check of the caller's own between
    /// the two halves (P6-V16b): `gate` runs after `old_password` has opened
    /// the vault and before anything is derived or written for the new one.
    /// It sees the decrypted secrets (rl-core checks the two-step unlock
    /// code against the secret stored in them). `false` refuses the change:
    /// [`VaultError::Refused`], the row untouched (nothing has been
    /// written). A wrong old password fails first, with
    /// `Authentication`, and the gate never runs.
    ///
    /// P6-V17-F1 (review A): the read and both KDF runs happen outside any
    /// transaction, so a commit from another connection (the sync side
    /// writes the same file) cannot fail the write; the write itself is a
    /// short `BEGIN IMMEDIATE` that first checks the row is still the one
    /// read. If it changed, the change starts again from a fresh read (the
    /// gate runs again), at most `WRITE_ROUNDS` (3) times, then
    /// [`VaultError::Changed`] with nothing written.
    pub fn change_password_gated(
        &self,
        old_password: &[u8],
        new_password: &[u8],
        gate: &mut dyn FnMut(&VaultSecrets) -> bool,
    ) -> Result<(), StoreError> {
        for _ in 0..WRITE_ROUNDS {
            let (nonce_bytes, envelope) = read_row(self.conn(), ROW_ID)?;
            let nonce = parse_nonce(&nonce_bytes)?;
            let (params, salt, encoding) = blob::header(&envelope)?;
            params.validate()?;

            // Verify the old password at the AEAD tag check (in the encoding
            // the stored envelope records — a v2 vault takes the bytes as
            // typed), then wipe that plaintext before deriving anything for
            // the new password.
            let old_input = kdf_input(old_password, encoding);
            let old_key = kdf::derive_key_with(&params, &old_input, salt)?;
            drop(old_input);
            let plaintext = Zeroizing::new(blob::decrypt(&envelope, &nonce, &old_key)?);
            let secrets = VaultSecrets::deserialize(&plaintext)?;
            drop(plaintext);
            if !gate(&secrets) {
                return Err(StoreError::Vault(VaultError::Refused));
            }

            // P6-V09: the new envelope is always v3 (NFC).
            let new_salt = blob::random_salt();
            let new_input = kdf_input(new_password, PasswordEncoding::Nfc);
            let new_key = kdf::derive_key(&new_input, &new_salt)?;
            drop(new_input);
            let repackaged = Zeroizing::new(secrets.serialize());
            let (new_envelope, new_nonce) =
                blob::encrypt(&new_key, &repackaged, &new_salt, &KdfParams::current())?;

            if !self.write_if_unchanged((&nonce_bytes, &envelope), &new_nonce, &new_envelope)? {
                continue;
            }
            self.purge_after_commit("change password");
            return Ok(());
        }
        Err(StoreError::Vault(VaultError::Changed))
    }

    /// P6-X140: the vault row as it is now, sealed, for
    /// [`Self::replace_vault`]. No vault row is [`VaultError::NotFound`].
    pub fn vault_snapshot(&self) -> Result<VaultSnapshot, StoreError> {
        read_row(self.conn(), ROW_ID).map(VaultSnapshot)
    }

    /// P6-X140: seal `secrets` under `new_password` in place of whatever
    /// the vault row holds, without opening it: the password reset with the
    /// recovery words. The old contents are gone for good, so the caller
    /// has to have proved first that `secrets` is everything the vault held
    /// (rl-core: the words give the stored account key and the wallet has
    /// no imported keys). In the same transaction the plain second-factor
    /// row is cleared: its secret was in the old vault.
    ///
    /// `before` is the row as it was BEFORE the caller's checks
    /// ([`WalletDb::vault_snapshot`]): a row changed since then (the KDF runs
    /// outside any transaction) is [`VaultError::Changed`] and nothing is
    /// written, so nothing but the vault that was checked is ever replaced. After the commit only `new_password` opens the
    /// vault, and the old envelope is purged from the WAL like a password
    /// change's.
    pub fn replace_vault(
        &self,
        before: &VaultSnapshot,
        new_password: &[u8],
        secrets: &VaultSecrets,
    ) -> Result<(), StoreError> {
        let salt = blob::random_salt();
        let input = kdf_input(new_password, PasswordEncoding::Nfc);
        let key = kdf::derive_key(&input, &salt)?;
        drop(input);
        let plaintext = Zeroizing::new(secrets.serialize());
        let (envelope, nonce) = blob::encrypt(&key, &plaintext, &salt, &KdfParams::current())?;

        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        if read_row(&tx, ROW_ID)? != before.0 {
            return Err(StoreError::Vault(VaultError::Changed));
        }
        tx.execute(UPSERT_ROW, rusqlite::params![nonce, envelope])?;
        crate::second_factor::clear_state(&tx)?;
        tx.commit()?;
        self.purge_after_commit("a password reset");
        Ok(())
    }

    /// P6-V17-F1 (review A): the write half of a vault change. A short
    /// `BEGIN IMMEDIATE` transaction (the write lock is taken at the start,
    /// waiting out another writer with the busy timeout, so a commit from
    /// another connection since the read cannot make it fail); the row is
    /// read again and compared byte for byte with the one the new envelope
    /// was made from. Unchanged: write and commit, `true`. Changed: nothing
    /// written (the transaction rolls back on drop), `false`, and the
    /// caller starts again from a fresh read.
    fn write_if_unchanged(
        &self,
        read: (&[u8], &[u8]),
        new_nonce: &[u8],
        new_envelope: &[u8],
    ) -> Result<bool, StoreError> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let (nonce_now, envelope_now) = read_row(&tx, ROW_ID)?;
        if nonce_now != read.0 || envelope_now != read.1 {
            return Ok(false);
        }
        tx.execute(UPSERT_ROW, rusqlite::params![new_nonce, new_envelope])?;
        tx.commit()?;
        Ok(true)
    }

    /// After a committed password change or vault update: purge the old
    /// envelope from the WAL.
    fn purge_after_commit(&self, what: &str) {
        // P6-F006 item 2: `secure_delete` zeroes freed pages in the main
        // file, but the OLD ciphertext (encrypted under `old_password`)
        // also lives in the WAL until a checkpoint. Truncate the WAL so the
        // file on disk (main + WAL) holds no copy of the old-password
        // envelope — a file copied after a password change must not let the
        // old password keep working.
        //
        // P6-G01 (finding 045): a busy WAL must not be reported as a
        // FAILED change — the commit already succeeded and the new
        // password is the only one that works (lock-out risk). Retry the
        // checkpoint briefly; if it stays busy, remember it as pending
        // (lock / drop / open retry it) and log one line.
        if !self.settle_checkpoint_after_commit() {
            eprintln!(
                "raptor-lite: WAL checkpoint after {what} is still busy ({path}); \
                 retrying on lock/drop",
                path = self.path().display()
            );
        }
    }

    /// Change the vault's contents in place, under the password it already
    /// has (P6-V16b: turning two-step unlock on or off, the "ask again"
    /// switch, binding the account xpub).
    ///
    /// `password` opens the vault (one KDF run; a wrong password is
    /// [`VaultError::Authentication`] and `f` never runs). `f` may check and
    /// change the secrets. When it returns `Ok`, the payload is re-sealed
    /// **under the same key**: the stored header bytes (KDF parameters,
    /// salt) are copied verbatim, only the nonce is fresh. Nothing is
    /// re-derived, so the password that opened the vault keeps opening it.
    /// P6-V17c: a v2 envelope (the password bytes as typed, written before
    /// P6-V09) is the one exception: its first update writes it as v3
    /// (NFC) — the same key and salt with only the version byte changed
    /// when NFC leaves the password as it is, otherwise one more KDF run
    /// from the NFC bytes with a fresh salt. When `f` returns
    /// `Err`, nothing is written and the error comes back as the inner
    /// result.
    ///
    /// The outer `Err` is a store failure; the inner one is the caller's
    /// own refusal. After the commit the pre-update envelope is purged from
    /// the WAL like a password change's (P6-G01): best-effort, retried at
    /// the next quiet moment when busy.
    ///
    /// P6-V17-F1 (review A): read, KDF and `f` run outside any
    /// transaction; the write is a short `BEGIN IMMEDIATE` that first checks
    /// the row is still the one read (see [`Self::change_password_gated`]).
    /// If another write changed it, the update starts again from a fresh
    /// read, so **`f` can run more than once** (each time on the secrets
    /// just read; only the last run's result is written), at most
    /// `WRITE_ROUNDS` (3) times, then [`VaultError::Changed`] with nothing
    /// written.
    pub fn update_vault<E>(
        &self,
        password: &[u8],
        mut f: impl FnMut(&mut VaultSecrets) -> Result<(), E>,
    ) -> Result<Result<(), E>, StoreError> {
        for _ in 0..WRITE_ROUNDS {
            let (nonce_bytes, envelope) = read_row(self.conn(), ROW_ID)?;
            let nonce = parse_nonce(&nonce_bytes)?;
            let (params, salt, encoding) = blob::header(&envelope)?;
            params.validate()?;
            let input = kdf_input(password, encoding);
            let key = kdf::derive_key_with(&params, &input, salt)?;
            drop(input);
            let plaintext = Zeroizing::new(blob::decrypt(&envelope, &nonce, &key)?);
            let mut secrets = VaultSecrets::deserialize(&plaintext)?;
            drop(plaintext);

            if let Err(refused) = f(&mut secrets) {
                // Nothing has been written: the row is untouched.
                return Ok(Err(refused));
            }

            let repackaged = Zeroizing::new(secrets.serialize());
            let (new_envelope, new_nonce) = match encoding {
                PasswordEncoding::Nfc => {
                    let header = blob::header_bytes(&envelope)?;
                    blob::encrypt_with_header(&key, &repackaged, header)?
                }
                // P6-V17c: a v2 envelope (the password bytes as typed)
                // becomes v3 on its first write, so nothing is re-sealed
                // under a key from non-NFC bytes. When NFC leaves the
                // password as it is (every ASCII password), the key under
                // the stored salt and parameters is the same: only the
                // version byte changes, with no extra KDF run. Otherwise the
                // key is derived again from the NFC bytes, with a fresh salt
                // and the stored parameters.
                PasswordEncoding::Raw => {
                    let nfc = kdf_input(password, PasswordEncoding::Nfc);
                    if nfc.as_slice() == password {
                        let mut header = blob::header_bytes(&envelope)?.to_vec();
                        header[0] = blob::ENVELOPE_VERSION;
                        blob::encrypt_with_header(&key, &repackaged, &header)?
                    } else {
                        let new_salt = blob::random_salt();
                        let new_key = kdf::derive_key_with(&params, &nfc, &new_salt)?;
                        drop(nfc);
                        blob::encrypt(&new_key, &repackaged, &new_salt, &params)?
                    }
                }
            };
            if !self.write_if_unchanged((&nonce_bytes, &envelope), &new_nonce, &new_envelope)? {
                continue;
            }
            self.purge_after_commit("a vault update");
            return Ok(Ok(()));
        }
        Err(StoreError::Vault(VaultError::Changed))
    }
}

/// The KDF input for `password` under `encoding` (P6-V09, finding 064
/// card 2): `Raw` (a v2 envelope) is the bytes as typed; `Nfc` (v3, every
/// new write) is the Unicode NFC form, so composed and decomposed accents
/// give the same key. Bytes that are not UTF-8 (no API caller passes them:
/// the password arrives as a `String`) stay as they are under either
/// encoding. `Zeroizing`, with the buffer reserved up front (NFC grows a
/// string at most 3x) so no unwiped copy is left by a reallocation.
pub(super) fn kdf_input(password: &[u8], encoding: PasswordEncoding) -> Zeroizing<Vec<u8>> {
    match (encoding, std::str::from_utf8(password)) {
        (PasswordEncoding::Nfc, Ok(s)) => {
            let mut out = Zeroizing::new(String::with_capacity(
                s.len().saturating_mul(3).saturating_add(4),
            ));
            for c in s.nfc() {
                out.push(c);
            }
            Zeroizing::new(out.as_bytes().to_vec())
        }
        _ => Zeroizing::new(password.to_vec()),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Test data only: short stand-ins, not real words or keys.
    const PASSWORD: &[u8] = b"store-unit-test-password";
    const MN: &[u8] = b"alpha beta gamma";
    const WIF: &[u8] = b"wif-a";

    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }

    /// P6-V16b, backward compatibility: a vault row whose payload is
    /// version 1 (the bytes every wallet wrote before this card, sealed
    /// here by hand in today's envelope) loads with the defaults, and its
    /// first `update_vault` writes version 2 without losing a field.
    #[test]
    fn a_stored_version_1_payload_loads_and_upgrades_on_update() {
        let dir = crate::testing::temp_dir("store-v1-payload");
        let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();

        // The frozen version 1 layout: version, mnemonic, passphrase, WIFs.
        let mut v1 = vec![1u8];
        field(&mut v1, MN);
        field(&mut v1, b"");
        v1.extend_from_slice(&1u32.to_le_bytes());
        field(&mut v1, WIF);

        let light = KdfParams {
            m_kib: 8_192,
            t: 1,
            p: 1,
        };
        let salt = blob::random_salt();
        let key = kdf::derive_key_with(&light, PASSWORD, &salt).unwrap();
        let (envelope, nonce) = blob::encrypt(&key, &v1, &salt, &light).unwrap();
        db.conn()
            .execute(UPSERT_ROW, rusqlite::params![nonce, envelope])
            .unwrap();

        let loaded = db.load_vault(PASSWORD).unwrap();
        assert!(db.load_vault(b"store-unit-test-wrong").is_err());
        assert_eq!(loaded.mnemonic(), MN);
        assert_eq!(loaded.imported_wifs().len(), 1);
        assert!(loaded.ask_again(), "a version 1 vault asks again");
        assert!(loaded.totp_secret().is_none(), "and has no second factor");
        assert_eq!(loaded.account_xpub(), None);

        let out: Result<(), ()> = db
            .update_vault(PASSWORD, |s| {
                s.set_account_xpub(Some("xpub-test".to_owned()));
                Ok(())
            })
            .unwrap();
        assert_eq!(out, Ok(()));

        // The stored payload is now version 2 and nothing was lost.
        let (nonce_bytes, envelope) = read_row(db.conn(), ROW_ID).unwrap();
        let nonce = parse_nonce(&nonce_bytes).unwrap();
        let plain = Zeroizing::new(blob::decrypt(&envelope, &nonce, &key).unwrap());
        assert_eq!(plain[0], 2, "rewritten as payload version 2");
        let again = db.load_vault(PASSWORD).unwrap();
        assert_eq!(again.mnemonic(), MN);
        assert_eq!(again.imported_wifs()[0].as_slice(), WIF);
        assert_eq!(again.account_xpub(), Some("xpub-test"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V17c: the vault P6-V16b wrote before P6-V09 merged — payload
    /// version 2 in a v2 envelope (key from the password bytes as typed),
    /// sealed here by hand. It opens with its password and refuses a wrong
    /// one; its first `update_vault` makes it v3 under the same salt (an
    /// ASCII password is its own NFC), and a second update copies that
    /// header verbatim: the move runs once.
    #[test]
    fn a_v2_envelope_with_payload_2_opens_and_its_first_update_makes_it_v3() {
        let dir = crate::testing::temp_dir("store-v2-env-p2");
        let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
        let light = KdfParams {
            m_kib: 8_192,
            t: 1,
            p: 1,
        };
        let mut secrets = VaultSecrets::new(MN.to_vec(), Vec::new(), vec![WIF.to_vec()]);
        secrets.set_account_xpub(Some("xpub-v16b".to_owned()));
        let payload = Zeroizing::new(secrets.serialize());
        assert_eq!(payload[0], 2, "payload version 2");
        let salt = blob::random_salt();
        let key = kdf::derive_key_with(&light, PASSWORD, &salt).unwrap();
        let (v3, _) = blob::encrypt(&key, &payload, &salt, &light).unwrap();
        let mut header = blob::header_bytes(&v3).unwrap().to_vec();
        header[0] = blob::ENVELOPE_VERSION_RAW_PASSWORD;
        let (v2, nonce) = blob::encrypt_with_header(&key, &payload, &header).unwrap();
        db.conn()
            .execute(UPSERT_ROW, rusqlite::params![nonce, v2])
            .unwrap();

        assert_eq!(
            db.load_vault(PASSWORD).unwrap().account_xpub(),
            Some("xpub-v16b")
        );
        assert!(db.load_vault(b"store-unit-test-wrong").is_err());

        let out: Result<(), ()> = db.update_vault(PASSWORD, |_| Ok(())).unwrap();
        assert_eq!(out, Ok(()));
        let (_, first) = read_row(db.conn(), ROW_ID).unwrap();
        assert_eq!(first[0], blob::ENVELOPE_VERSION, "moved to v3");
        assert_eq!(&first[1..29], &header[1..29], "same parameters and salt");
        let again = db.load_vault(PASSWORD).unwrap();
        assert_eq!(again.account_xpub(), Some("xpub-v16b"));
        assert_eq!(again.imported_wifs()[0].as_slice(), WIF);
        assert!(db.load_vault(b"store-unit-test-wrong").is_err());

        let out: Result<(), ()> = db.update_vault(PASSWORD, |_| Ok(())).unwrap();
        assert_eq!(out, Ok(()));
        let (_, second) = read_row(db.conn(), ROW_ID).unwrap();
        assert_eq!(
            &second[..29],
            &first[..29],
            "a v3 header is copied verbatim"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Light KDF parameters, so the tests below run in milliseconds.
    const LIGHT: KdfParams = KdfParams {
        m_kib: 8_192,
        t: 1,
        p: 1,
    };

    /// A store with a light vault row holding test secrets.
    fn light_db(tag: &str) -> (std::path::PathBuf, WalletDb) {
        let dir = crate::testing::temp_dir(tag);
        let db = WalletDb::create(dir.join("wallet.sqlite")).unwrap();
        let secrets = VaultSecrets::new(MN.to_vec(), Vec::new(), vec![WIF.to_vec()]);
        db.store_vault_with_params(PASSWORD, &secrets, &LIGHT)
            .unwrap();
        (dir, db)
    }

    /// P6-V17-F1 (review A): the sync side writes the wallet file on its
    /// own connections. A commit from one of them while `update_vault` is
    /// deriving (inside its closure) must not fail the write: the call
    /// succeeds and the vault opens with the new contents.
    #[test]
    fn a_commit_from_another_connection_does_not_fail_update_vault() {
        let (dir, db) = light_db("store-other-commit-update");
        let other = rusqlite::Connection::open(db.path()).unwrap();
        other
            .execute_batch("CREATE TABLE probe (x INTEGER)")
            .unwrap();

        let out: Result<(), ()> = db
            .update_vault(PASSWORD, |s| {
                other.execute("INSERT INTO probe VALUES (1)", []).unwrap();
                s.set_ask_again(false);
                Ok(())
            })
            .unwrap_or_else(|e| panic!("update_vault with a commit from another connection: {e}"));
        assert_eq!(out, Ok(()));
        let opened = db.load_vault(PASSWORD).unwrap();
        assert!(!opened.ask_again(), "the update is written");
        assert_eq!(opened.mnemonic(), MN);
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V17-F1 (review A): the same for a password change, the commit
    /// landing inside the gate (between the old-password check and the
    /// write). The new password opens the vault; the old one does not.
    #[test]
    fn a_commit_from_another_connection_does_not_fail_change_password_gated() {
        let (dir, db) = light_db("store-other-commit-change");
        let other = rusqlite::Connection::open(db.path()).unwrap();
        other
            .execute_batch("CREATE TABLE probe (x INTEGER)")
            .unwrap();
        let new_pw: &[u8] = b"store-unit-test-new-password";

        db.change_password_gated(PASSWORD, new_pw, &mut |_| {
            other.execute("INSERT INTO probe VALUES (1)", []).unwrap();
            true
        })
        .unwrap_or_else(|e| {
            panic!("change_password_gated with a commit from another connection: {e}")
        });
        assert_eq!(db.load_vault(new_pw).unwrap().mnemonic(), MN);
        assert!(matches!(
            db.load_vault(PASSWORD),
            Err(StoreError::Vault(VaultError::Authentication))
        ));
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V17-F1 (review A): when the vault row itself changes between the
    /// read and the write (another handle updated it), the update starts
    /// again from a fresh read: the closure runs a second time, and both
    /// changes are in the vault that opens.
    #[test]
    fn a_vault_row_changed_between_read_and_write_starts_again() {
        let (dir, db) = light_db("store-row-changed");
        let other = WalletDb::open(db.path()).unwrap();
        let mut runs = 0;
        let out: Result<(), ()> = db
            .update_vault(PASSWORD, |s| {
                runs += 1;
                if runs == 1 {
                    let inner: Result<(), ()> = other
                        .update_vault(PASSWORD, |o| {
                            o.set_ask_again(false);
                            Ok(())
                        })
                        .unwrap();
                    assert_eq!(inner, Ok(()));
                }
                s.set_account_xpub(Some("xpub-test".to_owned()));
                Ok(())
            })
            .unwrap_or_else(|e| panic!("update_vault after the row changed: {e}"));
        assert_eq!(out, Ok(()));
        assert_eq!(runs, 2, "started again from a fresh read");
        let opened = db.load_vault(PASSWORD).unwrap();
        assert!(!opened.ask_again(), "the other handle's change is kept");
        assert_eq!(opened.account_xpub(), Some("xpub-test"));
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V17-F1 (review A): a row that changes under every try gives up
    /// after `WRITE_ROUNDS` reads with the typed `Changed` ("try again"),
    /// and this change is not written.
    #[test]
    fn a_vault_row_that_keeps_changing_gives_up_typed() {
        let (dir, db) = light_db("store-row-keeps-changing");
        let other = WalletDb::open(db.path()).unwrap();
        let mut runs = 0;
        let res: Result<Result<(), ()>, StoreError> = db.update_vault(PASSWORD, |s| {
            runs += 1;
            let inner: Result<(), ()> = other
                .update_vault(PASSWORD, |o| {
                    o.set_ask_again(!o.ask_again());
                    Ok(())
                })
                .unwrap();
            assert_eq!(inner, Ok(()));
            s.set_account_xpub(Some("xpub-test".to_owned()));
            Ok(())
        });
        assert!(
            matches!(res, Err(StoreError::Vault(VaultError::Changed))),
            "got {res:?}"
        );
        assert_eq!(runs, WRITE_ROUNDS);
        let opened = db.load_vault(PASSWORD).unwrap();
        assert_eq!(opened.account_xpub(), None, "nothing of this change");
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V17-F1 (review D2): the envelope version byte is part of the
    /// associated data. Flipping it, 3 → 2 or 2 → 3, fails the tag check
    /// even where the key would be the same (an ASCII password is its own
    /// NFC form, so both encodings derive the same key).
    #[test]
    fn a_flipped_envelope_version_byte_fails_authentication() {
        let (dir, db) = light_db("store-flip-version");
        let flip_to = |version: u8| {
            let (_, mut envelope) = read_row(db.conn(), ROW_ID).unwrap();
            envelope[0] = version;
            db.replace_vault_blob(&envelope).unwrap();
        };
        // 3 → 2.
        assert_eq!(read_row(db.conn(), ROW_ID).unwrap().1[0], 3);
        flip_to(blob::ENVELOPE_VERSION_RAW_PASSWORD);
        assert!(
            matches!(
                db.load_vault(PASSWORD),
                Err(StoreError::Vault(VaultError::Authentication))
            ),
            "3 -> 2"
        );

        // 2 → 3: a true v2 envelope (sealed with version 2 in its header).
        let secrets = VaultSecrets::new(MN.to_vec(), Vec::new(), vec![WIF.to_vec()]);
        let payload = Zeroizing::new(secrets.serialize());
        let salt = blob::random_salt();
        let key = kdf::derive_key_with(&LIGHT, PASSWORD, &salt).unwrap();
        let (v3, _) = blob::encrypt(&key, &payload, &salt, &LIGHT).unwrap();
        let mut header = blob::header_bytes(&v3).unwrap().to_vec();
        header[0] = blob::ENVELOPE_VERSION_RAW_PASSWORD;
        let (v2, nonce) = blob::encrypt_with_header(&key, &payload, &header).unwrap();
        db.conn()
            .execute(UPSERT_ROW, rusqlite::params![nonce, v2])
            .unwrap();
        assert_eq!(db.load_vault(PASSWORD).unwrap().mnemonic(), MN, "v2 opens");
        flip_to(blob::ENVELOPE_VERSION);
        assert!(
            matches!(
                db.load_vault(PASSWORD),
                Err(StoreError::Vault(VaultError::Authentication))
            ),
            "2 -> 3"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
