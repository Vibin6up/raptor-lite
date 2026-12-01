//! A forgotten password (P6-X140): the recovery words set a new one.
//!
//! The password is the vault file's key, so nobody can recover it. The
//! words are everything the vault protects: whoever has them has the wallet
//! on any computer. So the words alone are the proof, and the vault is
//! sealed again from them under the new password. Labels, contacts, history
//! and settings lie outside the vault and stay as they are.
//!
//! **The proof.** The words (and the passphrase) must give the account key
//! this wallet already shows its balances with (the plain account-xpub row).
//! Two different seeds do not give the same one, so the new vault holds
//! exactly the old one's seed. Row and words are then checked against each
//! other again at every unlock (`CoreRuntime::check_xpub_binding`).
//!
//! **What it must never do:** destroy a key the words cannot bring back.
//! Imported private keys lived only in the old vault, so a wallet that holds
//! any is refused before anything is read (`CoreRuntime::words_reset_password`).
//!
//! A watch-only wallet (made from an account key) takes its own words too
//! and is their full wallet from then on: they prove more than its file holds.
//!
//! **Two-step unlock** goes off: its secret was in the old vault. That is
//! the same rule as everywhere else: it never stood against the words. The
//! Security page says so, as after "Lost your authenticator?".
//!
//! Only a locked wallet is reset (an unlocked one has Change password), and
//! it stays locked: unlock with the new password next. There is no strike
//! count: a guess at recovery words is not a guess at a password.
//!
//! Nothing here logs, and no error carries a word, a key or a password.

use rl_wallet::keys::{Keychain, Mnemonic};

use crate::api::{CoreError, WordError};
use crate::core::{map_key, map_store};
use crate::lock_state::{ResetKind, now};
use crate::wallet_runtime::{CoreRuntime, DEFAULT_ACCOUNT, check_words};

/// Why the recovery words did not set a new password. Nothing was changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasswordResetError {
    /// What was typed is not a set of recovery words.
    Words(WordError),
    /// Real recovery words (or passphrase), but of another wallet.
    NotThisWallet,
    /// The words cannot bring back everything this wallet holds: it was made
    /// from a private key, or imported private keys are in it.
    NotPossible,
    /// The new password breaks the rule, no wallet, an unlocked wallet, a
    /// changed wallet file, a store failure.
    Core(CoreError),
}

impl std::fmt::Display for PasswordResetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Words(e) => write!(f, "{e}"),
            Self::NotThisWallet => write!(f, "These words do not belong to this wallet."),
            Self::NotPossible => write!(
                f,
                "This wallet holds private keys that recovery words cannot bring back."
            ),
            Self::Core(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PasswordResetError {}

impl From<CoreError> for PasswordResetError {
    fn from(e: CoreError) -> Self {
        Self::Core(e)
    }
}

impl CoreRuntime {
    /// The recovery words can set a new password: the wallet has its own
    /// key chain and holds no imported key. Public rows only, so it answers
    /// while locked.
    pub(crate) fn words_reset_password(&self) -> Result<bool, CoreError> {
        self.address_source()
            .map(|a| a.hd_chain && !a.imported_keys)
    }

    /// Set a new password with the recovery words (module docs).
    pub(crate) fn reset_password_with_words(
        &mut self,
        words: &str,
        passphrase: &str,
        new_password: &str,
    ) -> Result<(), PasswordResetError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        if self.is_unlocked() {
            return Err(CoreError::Other("Lock the wallet first.".into()).into());
        }
        // Read before the checks: only the vault they were about is replaced.
        let before = db.vault_snapshot().map_err(map_store)?;
        if !self.words_reset_password()? {
            return Err(PasswordResetError::NotPossible);
        }
        crate::password_rule::enforce(new_password, self.wallet_name().unwrap_or_default())?;
        check_words(words).map_err(PasswordResetError::Words)?;

        let mnemonic = Mnemonic::from_words(words).map_err(map_key)?;
        let keychain =
            Keychain::from_mnemonic(&mnemonic, passphrase, &self.params).map_err(map_key)?;
        let derived = keychain
            .xpub_for_account(DEFAULT_ACCOUNT)
            .map_err(map_key)?
            .to_string();
        if Self::read_xpub_row(db)?.as_deref() != Some(derived.as_str()) {
            return Err(PasswordResetError::NotThisWallet);
        }

        let mut secrets = rl_store::VaultSecrets::new(
            mnemonic.words().as_str().as_bytes().to_vec(),
            passphrase.as_bytes().to_vec(),
            Vec::new(),
        );
        secrets.set_account_xpub(Some(derived));
        if db.second_factor_state().map_err(map_store)?.enabled {
            let at = i64::try_from(now().wall).unwrap_or(i64::MAX);
            secrets.set_second_factor_reset(Some((at, ResetKind::Words)));
        }
        db.replace_vault(&before, new_password.as_bytes(), &secrets)
            .map_err(map_store)?;
        self.pending_setup = None;
        self.clear_code_memory();
        Ok(())
    }
}
