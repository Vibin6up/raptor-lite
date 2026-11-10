//! The lock screen view model (P5-A1-2 decision 3).
//!
//! The password DATA lives in the `Lock` Slint global (the field two-way
//! binds it); this VM owns the outcome state: the error line, the in-flight
//! flag (which disables the Unlock button — the double-send guard, cookbook
//! pattern 24) and whether the wallet is unlocked (which gates auto-lock).
//!
//! Closed lane (seed words, passwords, signing, confirm): the password itself
//! never appears in an error, a log, a Debug dump or a snapshot — only
//! `unlock_error_message`'s user-facing text leaves this module.

use rl_core::api::CoreError;

/// The user-facing message for a failed `Core::unlock`.
///
/// The password is never echoed back — PLAN §8 (closed lane).
#[must_use]
pub fn unlock_error_message(e: &CoreError) -> String {
    match e {
        CoreError::WrongPassword => "Wrong password".to_owned(),
        CoreError::NoWallet => "No wallet yet — create or restore one first".to_owned(),
        CoreError::WalletLocked => "The wallet is still locked".to_owned(),
        CoreError::NotStarted => "The wallet runtime is not available".to_owned(),
        other => format!("Unlock failed: {other}"),
    }
}

/// Lock/outcome state (see the module docs for the division of labour with
/// the `Lock` global).
#[derive(Default)]
pub struct LockVm {
    error: String,
    unlock_in_flight: bool,
    unlocked: bool,
}

impl LockVm {
    /// Fresh state: locked, no error, nothing in flight.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The current error line (empty = none).
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }

    /// A `Core::unlock` attempt is running (the Unlock button stays disabled).
    #[must_use]
    pub fn unlock_in_flight(&self) -> bool {
        self.unlock_in_flight
    }

    /// The wallet is unlocked (auto-lock only watches unlocked wallets).
    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.unlocked
    }

    /// The lock screen is shown (auto-lock fired, or the app started with a
    /// locked wallet): clears any previous error/in-flight state. Focus goes
    /// to the password field — the caller asks the app (`focus-lock-field`).
    pub fn begin_lock_screen(&mut self) {
        self.error.clear();
        self.unlock_in_flight = false;
    }

    /// The unlock attempt was fired: the error line clears and the button
    /// disables until the result lands.
    pub fn begin_unlock(&mut self) {
        self.error.clear();
        self.unlock_in_flight = true;
    }

    /// The `Core::unlock` result landed.
    ///
    /// On success the wallet unlocks (and the caller pops the lock screen).
    /// On failure the error line is set and the caller clears the password
    /// field and keeps focus in it (decision 3: wrong password shows the
    /// error, clears the field and keeps focus).
    ///
    /// Returns whether the unlock succeeded.
    #[must_use]
    pub fn apply_unlock(&mut self, res: Result<(), CoreError>) -> bool {
        self.unlock_in_flight = false;
        match res {
            Ok(()) => {
                self.unlocked = true;
                self.error.clear();
                true
            }
            Err(e) => {
                self.error = unlock_error_message(&e);
                false
            }
        }
    }

    /// `Core::lock` finished (auto-lock or a manual lock): the wallet locks
    /// and the lock screen takes over with a clean state.
    pub fn apply_lock(&mut self) {
        self.unlocked = false;
        self.begin_lock_screen();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_never_echo_the_password() {
        for e in [
            CoreError::WrongPassword,
            CoreError::NoWallet,
            CoreError::WalletLocked,
            CoreError::NotStarted,
            CoreError::Other("boom".to_owned()),
        ] {
            let m = unlock_error_message(&e);
            assert!(!m.is_empty(), "{e:?}");
            assert!(!m.contains("password-here"));
        }
        assert_eq!(
            unlock_error_message(&CoreError::WrongPassword),
            "Wrong password"
        );
        assert_eq!(
            unlock_error_message(&CoreError::NoWallet),
            "No wallet yet — create or restore one first"
        );
    }

    #[test]
    fn unlock_flow_success_and_failure() {
        let mut l = LockVm::new();
        assert!(!l.is_unlocked());

        l.begin_unlock();
        assert!(l.unlock_in_flight());
        assert_eq!(l.error(), "");

        let _ = l.apply_unlock(Err(CoreError::WrongPassword));
        assert!(!l.unlock_in_flight());
        assert!(!l.is_unlocked());
        assert_eq!(l.error(), "Wrong password");

        l.begin_unlock();
        assert_eq!(l.error(), "", "begin_unlock clears the previous error");
        let _ = l.apply_unlock(Ok(()));
        assert!(l.is_unlocked());
        assert_eq!(l.error(), "");
    }

    #[test]
    fn lock_resets_state_for_the_next_lock_screen() {
        let mut l = LockVm::new();
        l.begin_unlock();
        let _ = l.apply_unlock(Ok(()));
        l.apply_lock();
        assert!(!l.is_unlocked());
        assert!(!l.unlock_in_flight());
        assert_eq!(l.error(), "");
    }
}
