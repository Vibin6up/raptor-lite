//! The lock screen view model (P5-A1-2 decision 3).
//!
//! The password DATA lives in the `Lock` Slint global (the field two-way
//! binds it); this VM owns the outcome state: the error line, the in-flight
//! flag (which disables the Unlock button — the double-send guard, cookbook
//! pattern 24) and whether the wallet is unlocked (which gates auto-lock).
//!
//! P6-V19a (findings 011 + 066, lock-2fa spec §5 V19): two-step unlock.
//! - The code box shows when Core says two-step unlock is on — its
//!   `lock_status().second_factor` hint, or its own answer to an unlock
//!   (`SecondFactorRequired`, a wrong or used code, the clock message). The
//!   VM keeps no flag of its own that could hide it from Core.
//! - A wait — Core's `SecondFactorWait { seconds }`, or the in-memory delay
//!   after five wrong passwords in a row (finding 011: 1 s, doubling to
//!   30 s) — disables Unlock; its seconds count down in the error line. The
//!   VM's clock is the tick's `now` ([`LockVm::tick`]), so tests drive it
//!   with chosen instants (no wall-clock asserts).
//! - Each answer has its line: password answers under the password box, code
//!   answers under the code box, "the wallet file changed" as the notice.
//!
//! Closed lane (seed words, passwords, signing, confirm): the password and
//! the code never appear in an error, a log, a Debug dump or a snapshot —
//! only the user-facing texts below leave this module.

use std::time::{Duration, Instant};

use rl_core::api::{CoreError, LockStatus};

/// Wrong passwords in a row before each further try waits (finding 011).
pub const WRONG_PASSWORDS_BEFORE_DELAY: u32 = 5;

/// The longest delay between two password tries, in seconds (finding 011).
pub const MAX_PASSWORD_DELAY_SECS: u64 = 30;

/// The delay (seconds) before the next try after `wrong` wrong passwords in
/// a row: none below five, then 1 s doubling to 30 s (1, 2, 4, 8, 16, 30).
/// Held in memory only: Core's KDF already costs about a second per try,
/// the delay stops a script at the keyboard (finding 011).
#[must_use]
pub fn password_delay_secs(wrong: u32) -> u64 {
    if wrong < WRONG_PASSWORDS_BEFORE_DELAY {
        return 0;
    }
    let doublings = (wrong - WRONG_PASSWORDS_BEFORE_DELAY).min(5);
    (1u64 << doublings).min(MAX_PASSWORD_DELAY_SECS)
}

/// "1 second" / "N seconds".
fn seconds_words(n: u64) -> String {
    if n == 1 {
        crate::i18n::tr("1 second").into_owned()
    } else {
        let count = n.to_string();
        crate::i18n::tr_args("{} seconds", &[&count])
    }
}

/// The user-facing message for a failed `Core::unlock`.
///
/// The password is never echoed back — PLAN §8 (closed lane). The
/// two-step answers and the changed wallet file use Core's own plain
/// sentences (P6-V19a).
///
/// P6-X127: a wallet database made by a newer Raptor Lite (`StoreError::NewerWallet`
/// arriving as `Other`) shows Core's sentence verbatim — no "Unlock failed:"
/// prefix.
#[must_use]
pub fn unlock_error_message(e: &CoreError) -> String {
    // The first words of `StoreError::NewerWallet` (a wallet made by a newer
    // app).
    const NEWER_WALLET_CORE_TEXT: &str = "This wallet was made by a newer version";
    match e {
        CoreError::WrongPassword => crate::i18n::tr("Wrong password").into_owned(),
        CoreError::NoWallet => {
            crate::i18n::tr("No wallet yet — create or restore one first").into_owned()
        }
        CoreError::WalletLocked => crate::i18n::tr("The wallet is still locked").into_owned(),
        CoreError::NotStarted => {
            crate::i18n::tr("The wallet runtime is not available").into_owned()
        }
        CoreError::SecondFactorRequired
        | CoreError::SecondFactorWrong
        | CoreError::SecondFactorWait { .. }
        | CoreError::ClockOff
        | CoreError::WalletFileChanged => crate::i18n::tr_dyn(&e.to_string()),
        // P6-X126: a file I/O failure (the wallet file could not be read)
        // gets the plain folder words, not the raw error.
        CoreError::Io(_) => crate::i18n::tr(crate::vm::messages::FILE_PROBLEM).into_owned(),
        CoreError::Other(m) if m.starts_with(NEWER_WALLET_CORE_TEXT) => crate::i18n::tr_dyn(m),
        other => {
            let message = crate::i18n::tr_dyn(&other.to_string());
            crate::i18n::tr_args("Unlock failed: {}", &[&message])
        }
    }
}

/// A running wait: Unlock stays disabled until `until`.
#[derive(Clone, Copy)]
struct Wait {
    until: Instant,
    /// Core's code wait (else the wrong-password delay).
    for_code: bool,
}

/// Lock/outcome state (see the module docs for the division of labour with
/// the `Lock` global).
#[derive(Default)]
pub struct LockVm {
    error: String,
    code_error: String,
    notice: String,
    unlock_in_flight: bool,
    unlocked: bool,
    /// Core's `lock_status().second_factor` hint (the last one read).
    hint_code: bool,
    /// Core answered this lock screen's unlock with a two-step answer.
    core_asked_code: bool,
    /// Wrong passwords in a row (memory only; a right one resets it).
    wrong_passwords: u32,
    wait: Option<Wait>,
    /// The wait's seconds as last counted by [`Self::tick`] (0 = none).
    wait_secs: u64,
}

impl LockVm {
    /// Fresh state: locked, no error, nothing in flight.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The current password error line (empty = none). During the
    /// wrong-password delay it counts the seconds down.
    #[must_use]
    pub fn error(&self) -> String {
        match self.wait {
            Some(w) if !w.for_code && self.wait_secs > 0 => {
                let left = seconds_words(self.wait_secs);
                crate::i18n::tr_args("Wrong password. Try again in {}.", &[&left])
            }
            _ => self.error.clone(),
        }
    }

    /// The code box's error line (empty = none). During Core's code wait it
    /// counts the seconds down, in Core's wording.
    #[must_use]
    pub fn code_error(&self) -> String {
        match self.wait {
            Some(w) if w.for_code && self.wait_secs > 0 => {
                let left = seconds_words(self.wait_secs);
                crate::i18n::tr_args("Wait {}, then enter a new code.", &[&left])
            }
            _ => self.code_error.clone(),
        }
    }

    /// The plain notice above the boxes (empty = none): the wallet file
    /// changed outside Raptor Lite.
    #[must_use]
    pub fn notice(&self) -> &str {
        &self.notice
    }

    /// The code box shows: Core's hint says two-step unlock is on, or Core
    /// answered this lock screen's unlock with a two-step answer.
    #[must_use]
    pub fn code_shown(&self) -> bool {
        self.hint_code || self.core_asked_code
    }

    /// Seconds left in the running wait (0 = Unlock works).
    #[must_use]
    pub fn wait_secs(&self) -> u64 {
        self.wait_secs
    }

    /// A wait is running: Unlock is disabled and a press does nothing.
    #[must_use]
    pub fn waiting(&self) -> bool {
        self.wait_secs > 0
    }

    /// Wrong passwords in a row so far (memory only).
    #[must_use]
    pub fn wrong_passwords(&self) -> u32 {
        self.wrong_passwords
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
    /// A running wait keeps running (the delay is not undone by a lock), and
    /// the code box follows Core's next answer ([`Self::apply_status`]).
    pub fn begin_lock_screen(&mut self) {
        self.error.clear();
        self.code_error.clear();
        self.notice.clear();
        self.core_asked_code = false;
        self.unlock_in_flight = false;
    }

    /// Core's lock state landed (`Core::lock_status`, read when the lock
    /// screen shows): the code box follows its hint, and a code wait that
    /// is still running (the wrong-code counter is saved on disk) starts
    /// its countdown. Ignored once unlocked.
    pub fn apply_status(&mut self, st: &LockStatus, now: Instant) {
        if self.unlocked || st.unlocked || !st.exists {
            return;
        }
        self.hint_code = st.second_factor;
        if st.code_wait_secs > 0 {
            self.start_wait(now, st.code_wait_secs, true);
        }
    }

    /// P6-X140: a new password was set: the wrong tries before it count for
    /// nothing and no wait is left.
    pub fn password_replaced(&mut self) {
        self.wrong_passwords = 0;
        self.wait = None;
        self.wait_secs = 0;
        self.hint_code = false;
        self.begin_lock_screen();
    }

    /// The unlock attempt was fired: the error lines clear and the button
    /// disables until the result lands.
    pub fn begin_unlock(&mut self) {
        self.error.clear();
        self.code_error.clear();
        self.notice.clear();
        self.unlock_in_flight = true;
    }

    /// The `Core::unlock` result landed (see [`Self::apply_unlock_at`]); the
    /// clock is read here.
    #[must_use]
    pub fn apply_unlock(&mut self, res: Result<(), CoreError>) -> bool {
        self.apply_unlock_at(res, Instant::now())
    }

    /// The `Core::unlock` result landed at `now`.
    ///
    /// On success the wallet unlocks (and the caller pops the lock screen).
    /// On failure the answer goes to its line and the caller clears the
    /// boxes and keeps focus in the password box (decision 3: wrong password
    /// shows the error, clears the field and keeps focus). The fifth wrong
    /// password in a row, and every one after it, starts the delay; Core's
    /// `SecondFactorWait` starts the code wait.
    ///
    /// Returns whether the unlock succeeded.
    #[must_use]
    pub fn apply_unlock_at(&mut self, res: Result<(), CoreError>, now: Instant) -> bool {
        self.unlock_in_flight = false;
        let e = match res {
            Ok(()) => {
                self.unlocked = true;
                self.error.clear();
                self.code_error.clear();
                self.notice.clear();
                self.wrong_passwords = 0;
                self.wait = None;
                self.wait_secs = 0;
                return true;
            }
            Err(e) => e,
        };
        match e {
            CoreError::WrongPassword => {
                self.wrong_passwords = self.wrong_passwords.saturating_add(1);
                self.error = unlock_error_message(&e);
                let delay = password_delay_secs(self.wrong_passwords);
                if delay > 0 {
                    self.start_wait(now, delay, false);
                }
            }
            // The password passed (Core judges it first): the row of wrong
            // passwords ends, and the answer is about the code.
            CoreError::SecondFactorRequired
            | CoreError::SecondFactorWrong
            | CoreError::ClockOff => {
                self.wrong_passwords = 0;
                self.core_asked_code = true;
                self.code_error = unlock_error_message(&e);
            }
            // The countdown is the line while it runs ([`Self::code_error`]);
            // when it ends the line clears for the next code (Core's own
            // "Wait 30 seconds" sentence would be stale by then).
            CoreError::SecondFactorWait { seconds } => {
                self.wrong_passwords = 0;
                self.core_asked_code = true;
                self.code_error.clear();
                self.start_wait(now, seconds, true);
            }
            CoreError::WalletFileChanged => {
                self.wrong_passwords = 0;
                self.notice = unlock_error_message(&e);
            }
            other => self.error = unlock_error_message(&other),
        }
        false
    }

    /// Start (or restart) a wait of `secs` seconds from `now`.
    fn start_wait(&mut self, now: Instant, secs: u64, for_code: bool) {
        if secs == 0 {
            return;
        }
        self.wait = Some(Wait {
            until: now + Duration::from_secs(secs),
            for_code,
        });
        self.wait_secs = secs;
    }

    /// One clock tick at `now` (the app's auto-lock tick, every 200 ms):
    /// recount the wait's seconds (rounded up); at zero the wait ends and
    /// Unlock works again. Returns whether the shown seconds changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let Some(w) = self.wait else {
            return false;
        };
        let left = w.until.saturating_duration_since(now);
        let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        if secs == 0 {
            self.wait = None;
        }
        let changed = secs != self.wait_secs;
        self.wait_secs = secs;
        changed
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
        // P6-X126: a file I/O failure gets the plain folder words, not
        // the raw error.
        assert_eq!(
            unlock_error_message(&CoreError::Io("wallet.sqlite: no space left".into())),
            crate::vm::messages::FILE_PROBLEM
        );
    }

    /// P6-X127: a wallet database made by a newer Raptor Lite shows Core's
    /// sentence verbatim on the lock screen — no "Unlock failed:" prefix.
    #[test]
    fn unlock_shows_the_newer_wallet_sentence_verbatim() {
        const SENTENCE: &str =
            "This wallet was made by a newer version of Raptor Lite. Update the app to open it.";
        let m = unlock_error_message(&CoreError::Other(SENTENCE.to_owned()));
        assert_eq!(m, SENTENCE);
        // A different `Other` text keeps the "Unlock failed:" prefix.
        assert_eq!(
            unlock_error_message(&CoreError::Other("some other failure".to_owned())),
            "Unlock failed: some other failure"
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

    /// P6-V19a (finding 011): none below five wrong passwords, then 1 s
    /// doubling to 30 s.
    #[test]
    fn password_delay_table() {
        let got: Vec<u64> = (0..=12).map(password_delay_secs).collect();
        assert_eq!(got, vec![0, 0, 0, 0, 0, 1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(password_delay_secs(u32::MAX), 30);
    }

    /// P6-V19a: the fifth wrong password in a row disables Unlock for 1 s
    /// with a countdown; the sixth for 2 s; a right password resets the row.
    #[test]
    fn five_wrong_passwords_start_the_delay_and_a_right_one_resets_it() {
        let mut l = LockVm::new();
        let t0 = Instant::now();
        for i in 1..=4 {
            l.begin_unlock();
            let _ = l.apply_unlock_at(Err(CoreError::WrongPassword), t0);
            assert!(!l.waiting(), "no delay after {i} wrong passwords");
            assert_eq!(l.error(), "Wrong password");
        }
        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::WrongPassword), t0);
        assert!(l.waiting());
        assert_eq!(l.wait_secs(), 1);
        assert_eq!(l.error(), "Wrong password. Try again in 1 second.");
        assert_eq!(l.code_error(), "", "the delay is not about a code");
        assert!(!l.tick(t0 + Duration::from_millis(400)), "still 1 s");
        assert!(l.waiting());
        assert!(l.tick(t0 + Duration::from_secs(1)));
        assert!(!l.waiting());
        assert_eq!(l.error(), "Wrong password", "back to the plain line");

        let t1 = t0 + Duration::from_secs(5);
        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::WrongPassword), t1);
        assert_eq!(l.wait_secs(), 2);
        assert_eq!(l.error(), "Wrong password. Try again in 2 seconds.");
        assert!(l.tick(t1 + Duration::from_millis(1500)));
        assert_eq!(l.wait_secs(), 1);
        assert!(l.tick(t1 + Duration::from_secs(2)));
        assert!(!l.waiting());

        l.begin_unlock();
        let _ = l.apply_unlock_at(Ok(()), t1 + Duration::from_secs(3));
        assert_eq!(l.wrong_passwords(), 0, "a right password resets the row");
        l.apply_lock();
        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::WrongPassword), t1);
        assert!(!l.waiting(), "one wrong password after a reset: no delay");
    }

    /// P6-V19a: each two-step answer shows the code box and its line; a
    /// code wait counts down in Core's wording; the changed wallet file is
    /// the notice; the clock message is plain.
    #[test]
    fn two_step_answers_go_to_their_lines() {
        let t0 = Instant::now();
        let mut l = LockVm::new();
        assert!(!l.code_shown());

        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::SecondFactorRequired), t0);
        assert!(l.code_shown(), "Core asked for the code");
        assert_eq!(
            l.code_error(),
            "Enter the code from your authenticator app."
        );
        assert_eq!(l.error(), "");

        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::SecondFactorWrong), t0);
        assert_eq!(l.code_error(), "That code is not right. Try again.");

        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::ClockOff), t0);
        assert_eq!(l.code_error(), "Check this computer's date and time.");
        assert!(!l.waiting());

        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::SecondFactorWait { seconds: 30 }), t0);
        assert!(l.waiting());
        assert_eq!(l.code_error(), "Wait 30 seconds, then enter a new code.");
        assert!(l.tick(t0 + Duration::from_millis(29_500)));
        assert_eq!(l.code_error(), "Wait 1 second, then enter a new code.");
        assert!(l.tick(t0 + Duration::from_secs(30)));
        assert!(!l.waiting());
        assert_eq!(
            l.code_error(),
            "",
            "the line clears for the next code once the wait ends"
        );

        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::WalletFileChanged), t0);
        assert_eq!(
            l.notice(),
            "The wallet file was changed outside Raptor Lite and no longer matches. Restore the wallet from its words or a backup."
        );
        assert_eq!(l.error(), "");
        l.begin_unlock();
        assert_eq!(l.notice(), "", "the next try clears the notice");
    }

    /// P6-V19a: the code box follows Core's hint; a running code wait from
    /// disk shows at once; a stale "off" hint landing after Core asked for
    /// the code does not hide the box.
    #[test]
    fn status_hint_and_saved_wait() {
        let t0 = Instant::now();
        let locked = |second_factor: bool, wait: u64| LockStatus {
            exists: true,
            unlocked: false,
            second_factor,
            code_wait_secs: wait,
            ..LockStatus::default()
        };
        let mut l = LockVm::new();
        l.apply_status(&locked(true, 0), t0);
        assert!(l.code_shown());
        assert!(!l.waiting());

        let mut l = LockVm::new();
        l.apply_status(&locked(true, 240), t0);
        assert_eq!(l.wait_secs(), 240);
        assert_eq!(l.code_error(), "Wait 240 seconds, then enter a new code.");

        let mut l = LockVm::new();
        l.begin_unlock();
        let _ = l.apply_unlock_at(Err(CoreError::SecondFactorRequired), t0);
        l.apply_status(&locked(false, 0), t0);
        assert!(l.code_shown(), "Core's answer outranks the stale hint");
        l.apply_lock();
        l.apply_status(&locked(false, 0), t0);
        assert!(!l.code_shown(), "the next lock screen follows the hint");
    }
}
