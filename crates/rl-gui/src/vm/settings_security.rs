//! Settings — security screen (P5-B3-2, PLAN §7.2): the two closed-lane
//! password actions — show the words (the backup) and change the wallet
//! password. (The third decision, the auto-lock minutes, persists through
//! [`crate::vm::settings::SettingsVm`] — the `gui.toml` owner — and feeds
//! [`crate::vm::lock`].)
//!
//! Closed lane (seed words, passwords, signing, confirm):
//! - the words arrive from `Core::export_words` as `Zeroizing<Vec<String>>`
//!   and move straight into `words` (a `Zeroizing<Vec<Zeroizing<String>>>`);
//!   nothing else in rl-gui ever sees them — the Slint model copy is the one
//!   display surface, and `clear_words` wipes them when you leave the screen
//!   (decision 1). There is no file export (Michael's sign-off 10: the backup
//!   is the words only).
//! - the passwords are USER INPUT: they live in the `Security` global's
//!   in-out fields (the kit's masked inputs, P5-A2-1's rules) and are read
//!   once at the click, moved into the `Core` call — never stored in this
//!   VM, never in an error, a log or a Debug dump (the manual `VmResult`
//!   Debug in `mod.rs` redacts the words outcome).
//!
//! Formatting and data live here (PLAN §7 rule 1: no business logic in
//! `ui/screens/settings-security.slint`).

use std::time::{Duration, Instant};

use zeroize::{Zeroize, Zeroizing};

use crate::vm::onboarding_create::Strength;
use crate::vm::router::Screen;
use rl_core::api::CoreError;

/// P6-V14 (finding 020): the shown words hide themselves this long after
/// they appear. Fixed from the reveal — activity never extends it (reading
/// the words IS the activity; a timer that a mouse move resets never fires).
pub const WORDS_SHOW_LIMIT: Duration = Duration::from_secs(5 * 60);

/// The countdown takes the warning look in its last 30 seconds.
pub const WORDS_WARN_WITHIN: Duration = Duration::from_secs(30);

/// What the Hide row shows (P6-V14): the per-second text, the last-30-s
/// warning look and the per-minute accessible label. All empty/false while
/// no words are shown. No secret in here — it is safe to Debug.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WordsCountdown {
    /// "Hides in 4:59".
    pub text: String,
    /// The last 30 seconds.
    pub warning: bool,
    /// "Words hide in 4 minutes" (changes once a minute).
    pub label: String,
}

impl WordsCountdown {
    /// The row for `remaining` time. Whole seconds round UP, so the row
    /// reads 5:00 at the reveal and never 0:00 while the words are shown.
    #[must_use]
    pub fn for_remaining(remaining: Duration) -> Self {
        let secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        let (m, s) = (secs / 60, secs % 60);
        let label = match m {
            0 => "Words hide in less than a minute".to_owned(),
            1 => "Words hide in 1 minute".to_owned(),
            n => format!("Words hide in {n} minutes"),
        };
        Self {
            text: format!("Hides in {m}:{s:02}"),
            warning: secs <= WORDS_WARN_WITHIN.as_secs(),
            label,
        }
    }
}

/// The user-facing message for a failed `Core::export_words` (closed lane:
/// the password is never echoed back — PLAN §8). An unexpected error's
/// payload is NOT interpolated either: a `Core` regression could carry the
/// password in it, and the screen line is a render surface.
#[must_use]
pub fn show_words_error_message(e: &CoreError) -> String {
    match e {
        CoreError::WrongPassword => "Wrong password".to_owned(),
        CoreError::NoWords => "This wallet holds no words — it was restored from a key".to_owned(),
        CoreError::NoWallet => "No wallet yet — create or restore one first".to_owned(),
        _ => "Showing the words failed — try again".to_owned(),
    }
}

/// The user-facing message for a failed `Core::change_password` (closed
/// lane: neither password is echoed back — PLAN §8; an unexpected error's
/// payload is not interpolated, same rule as [`show_words_error_message`]).
///
/// P6-G01 (finding 045): a busy WAL checkpoint can surface as an error
/// AFTER the vault commit — the password HAS changed and only the new one
/// works. The catch-all arm therefore never claims "failed": it tells the
/// user to unlock with their new password, and that the old one still
/// works if it is refused.
#[must_use]
pub fn change_password_error_message(e: &CoreError) -> String {
    match e {
        CoreError::WrongPassword => "Wrong password".to_owned(),
        CoreError::NoWallet => "No wallet yet — create or restore one first".to_owned(),
        _ => "The change could not be confirmed. Unlock with your new \
              password; if it is refused, your old password still works."
            .to_owned(),
    }
}

/// The show-words validation line for an empty password (the only
/// validation error the field can produce — edits clear it, core errors
/// do not).
const WORDS_VALIDATION_EMPTY: &str = "Enter your password first";

/// The change-password validation lines (an edit clears a stale one; a
/// core error — e.g. "Wrong password" — stays until the next attempt).
const CHANGE_VALIDATION_EMPTY_OLD: &str = "Enter your current password";
const CHANGE_VALIDATION_EMPTY_NEW: &str = "Choose a new password";
const CHANGE_VALIDATION_MISMATCH: &str = "Passwords do not match";

/// The security screen view model (P5-B3-2 decisions 1–2).
#[derive(Default)]
pub struct SettingsSecurityVm {
    /// The revealed words (decision 1): zeroized storage, cleared when the
    /// screen is left (the app VM checks the route on every sync).
    words: Zeroizing<Vec<Zeroizing<String>>>,
    /// A `Core::export_words` call is in flight (the button stays disabled).
    words_in_flight: bool,
    /// The show-words error line (empty = none).
    words_error: String,
    /// After a REFUSED show-words attempt, the password field clears once
    /// (the sync consumes the latch — the field is user input, so the VM
    /// never writes it back otherwise).
    clear_words_password: bool,
    /// A `Core::change_password` call is in flight (the button stays
    /// disabled).
    change_in_flight: bool,
    /// The change-password error line (empty = none).
    change_error: String,
    /// A successful change (or a refusal) clears ALL THREE fields once (the
    /// sync consumes the latch).
    clear_change_fields: bool,
    /// The live strength hint under the NEW password field (P5-A2-1's rule —
    /// the same `Strength` classification as onboarding create).
    new_strength_hint: String,
    /// P5-FX-014 (Fable 014): the revealed-words model in the UI global is
    /// rebuilt only when the words change (a dirty flag), not on every
    /// keystroke in a password field (`sync_security` runs on each). Set true
    /// when `words` changes (an export result, a clear); the sync consumes it.
    words_model_stale: bool,
    /// How many times the revealed-words model has been (re)built — a test
    /// hook so the dirty-flag can be asserted.
    words_model_writes: usize,
    /// P6-V14 (finding 020): when the shown words hide themselves
    /// ([`WORDS_SHOW_LIMIT`] after the reveal). `None` while none are shown.
    words_deadline: Option<Instant>,
    /// The Hide row last pushed to the UI (the sync writes only changes).
    countdown_pushed: Option<WordsCountdown>,
}

impl SettingsSecurityVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::SettingsSecurity;

    /// The title the screen header shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh VM (the app VM constructs it).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    // ── Show words (decision 1) ──────────────────────────────────────────

    /// The revealed words (copied for the Slint model — the one display
    /// surface; the storage stays zeroized).
    #[must_use]
    pub fn words(&self) -> Vec<String> {
        self.words.iter().map(|w| w.to_string()).collect()
    }

    /// The words are revealed (the grid card is visible).
    #[must_use]
    pub fn has_words(&self) -> bool {
        !self.words.is_empty()
    }

    /// The zeroized word storage, borrowed (P5-FX-014 / Fable 014): the sync
    /// builds the UI model straight from this, with no intermediate
    /// `Vec<String>` of the seeds. [`Self::words`] keeps returning an owned
    /// copy for the display.
    #[must_use]
    pub fn words_ref(&self) -> &[Zeroizing<String>] {
        self.words.as_slice()
    }

    /// Rebuild gate for the revealed-words model (P5-FX-014 / Fable 014):
    /// `true` exactly once per change, `false` for every unchanged sync (so a
    /// keystroke in a password field doesn't re-clone the seeds).
    #[must_use]
    pub fn refresh_words_model(&mut self) -> bool {
        if !self.words_model_stale {
            return false;
        }
        self.words_model_stale = false;
        self.words_model_writes += 1;
        true
    }

    /// How many times the revealed-words model has been (re)built — a test
    /// hook for the dirty-flag.
    #[must_use]
    pub fn words_model_writes(&self) -> usize {
        self.words_model_writes
    }

    /// The show-words error line (empty = none).
    #[must_use]
    pub fn words_error(&self) -> &str {
        &self.words_error
    }

    /// A `Core::export_words` call is running (the button stays disabled).
    #[must_use]
    pub fn words_in_flight(&self) -> bool {
        self.words_in_flight
    }

    /// The password field was edited: a STALE validation error goes (a core
    /// error — e.g. "Wrong password" — stays until the next attempt: the
    /// refusal's field clear must not wipe it).
    pub fn words_password_edited(&mut self) {
        if !self.words_in_flight {
            self.clear_stale_words_error();
        }
    }

    /// Clear the show-words error when it is a validation line (a core
    /// error survives edits — see [`Self::words_password_edited`]).
    fn clear_stale_words_error(&mut self) {
        if self.words_error == WORDS_VALIDATION_EMPTY {
            self.words_error.clear();
        }
    }

    /// The "Show words" button fired with `password`. Validates the
    /// precondition (decision 1: the password FIRST) and marks the call in
    /// flight. Returns whether `Core::export_words` should be fired.
    #[must_use]
    pub fn begin_show_words(&mut self, password: &str) -> bool {
        if self.words_in_flight {
            return false;
        }
        if password.is_empty() {
            self.words_error = WORDS_VALIDATION_EMPTY.to_owned();
            return false;
        }
        self.words_error.clear();
        self.clear_words_password = false;
        self.words_in_flight = true;
        true
    }

    /// The `Core::export_words` result landed.
    ///
    /// On success the words move straight into the zeroized storage. On
    /// failure (a wrong password above all) the error line shows and the
    /// password field is cleared (the sync consumes
    /// [`Self::take_clear_words_password`]).
    pub fn apply_show_words(&mut self, res: Result<Zeroizing<Vec<String>>, CoreError>) {
        self.words_in_flight = false;
        match res {
            Ok(mut words) => {
                let plain: Vec<String> = std::mem::take(words.as_mut());
                self.words = Zeroizing::new(plain.into_iter().map(Zeroizing::new).collect());
                // The seeds changed → the UI model rebuilds once (P5-FX-014
                // dirty flag).
                self.words_model_stale = true;
                self.words_error.clear();
                self.clear_words_password = false;
                // P6-V14: the 5:00 clock starts as the words appear.
                self.words_deadline = Some(Instant::now() + WORDS_SHOW_LIMIT);
            }
            Err(e) => {
                self.clear_words();
                self.words_error = show_words_error_message(&e);
                self.clear_words_password = true;
            }
        }
    }

    /// Wipe the revealed words (leaving the screen — the app VM calls it when
    /// the route is no longer the security screen; also after a refusal).
    pub fn clear_words(&mut self) {
        let mut old: Vec<Zeroizing<String>> = std::mem::take(self.words.as_mut());
        // The model must drop the seeds too — but only when it still holds
        // them (P5-FX-014 dirty flag; wiping an already-empty model is a
        // no-op the sync must not pay for).
        let was_nonempty = !old.is_empty();
        old.zeroize();
        if was_nonempty {
            self.words_model_stale = true;
        }
        self.words_deadline = None;
    }

    /// When the shown words hide themselves (P6-V14); `None` while none
    /// are shown.
    #[must_use]
    pub fn words_deadline(&self) -> Option<Instant> {
        self.words_deadline.filter(|_| self.has_words())
    }

    /// The shown words are due to hide at `now` (the 5:00 limit reached).
    #[must_use]
    pub fn words_hide_due(&self, now: Instant) -> bool {
        self.words_deadline().is_some_and(|d| now >= d)
    }

    /// The Hide row for `now`, when it differs from the one last pushed
    /// (the sync writes the UI only then: once a second for the text, once
    /// a minute for the label). An empty row once the words are gone.
    #[must_use]
    pub fn take_countdown_change(&mut self, now: Instant) -> Option<WordsCountdown> {
        let row = self
            .words_deadline()
            .map(|d| WordsCountdown::for_remaining(d.saturating_duration_since(now)))
            .unwrap_or_default();
        if self.countdown_pushed.as_ref() == Some(&row) {
            return None;
        }
        self.countdown_pushed = Some(row.clone());
        Some(row)
    }

    /// The refused-attempt clear latch (the sync consumes it once).
    #[must_use]
    pub fn take_clear_words_password(&mut self) -> bool {
        let c = self.clear_words_password;
        self.clear_words_password = false;
        c
    }

    // ── Change password (decision 2) ─────────────────────────────────────

    /// The change-password error line (empty = none).
    #[must_use]
    pub fn change_error(&self) -> &str {
        &self.change_error
    }

    /// A `Core::change_password` call is running (the button stays disabled).
    #[must_use]
    pub fn change_in_flight(&self) -> bool {
        self.change_in_flight
    }

    /// The live strength hint under the NEW password field (P5-A2-1: the
    /// same classification as onboarding create; empty = no line).
    #[must_use]
    pub fn new_strength_hint(&self) -> &str {
        &self.new_strength_hint
    }

    /// The current-password field was edited: a STALE validation error goes
    /// (a core error stays until the next attempt — the refusal's field
    /// clear must not wipe it).
    pub fn old_password_edited(&mut self) {
        if !self.change_in_flight {
            self.clear_stale_change_error();
        }
    }

    /// The new-password field was edited: the strength hint recomputes
    /// (live, P5-A2-1) and a stale validation error goes.
    pub fn new_password_edited(&mut self, new: &str) {
        self.new_strength_hint = Strength::of(new)
            .map(Strength::hint)
            .unwrap_or_default()
            .to_owned();
        if !self.change_in_flight {
            self.clear_stale_change_error();
        }
    }

    /// The confirm field was edited: a stale mismatch is invalid.
    pub fn confirm_password_edited(&mut self) {
        if !self.change_in_flight {
            self.clear_stale_change_error();
        }
    }

    /// Clear the change-password error when it is a validation line (a
    /// core error survives edits — see [`Self::old_password_edited`]).
    fn clear_stale_change_error(&mut self) {
        if matches!(
            self.change_error.as_str(),
            CHANGE_VALIDATION_EMPTY_OLD | CHANGE_VALIDATION_EMPTY_NEW | CHANGE_VALIDATION_MISMATCH
        ) {
            self.change_error.clear();
        }
    }

    /// The "Change password" button fired with the three fields' values
    /// (decision 2: old, then new TWICE). Validates and marks the call in
    /// flight. Returns whether `Core::change_password` should be fired.
    #[must_use]
    pub fn begin_change_password(&mut self, old: &str, new: &str, confirm: &str) -> bool {
        if self.change_in_flight {
            return false;
        }
        self.change_error = if old.is_empty() {
            CHANGE_VALIDATION_EMPTY_OLD.to_owned()
        } else if new.is_empty() {
            CHANGE_VALIDATION_EMPTY_NEW.to_owned()
        } else if confirm != new {
            CHANGE_VALIDATION_MISMATCH.to_owned()
        } else {
            String::new()
        };
        if self.change_error.is_empty() {
            self.change_in_flight = true;
            self.clear_change_fields = false;
            true
        } else {
            false
        }
    }

    /// The `Core::change_password` result landed.
    ///
    /// On success the fields clear (done — the next `unlock` needs `new`).
    /// On a wrong OLD password the error shows and the fields clear too
    /// (decision 2). Either way the sync consumes
    /// [`Self::take_clear_change_fields`].
    ///
    /// Returns whether the change succeeded.
    #[must_use]
    pub fn apply_change_password(&mut self, res: Result<(), CoreError>) -> bool {
        let ok = res.is_ok();
        self.change_in_flight = false;
        match res {
            Ok(()) => self.change_error.clear(),
            Err(e) => self.change_error = change_password_error_message(&e),
        }
        self.new_strength_hint.clear();
        self.clear_change_fields = true;
        ok
    }

    /// The post-change/refusal clear latch (the sync consumes it once).
    #[must_use]
    pub fn take_clear_change_fields(&mut self) -> bool {
        let c = self.clear_change_fields;
        self.clear_change_fields = false;
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_words_requires_the_password_first() {
        let mut v = SettingsSecurityVm::new();

        // Empty password: refused, nothing in flight.
        assert!(!v.begin_show_words(""));
        assert_eq!(v.words_error(), "Enter your password first");
        assert!(!v.words_in_flight());
        assert!(!v.has_words());

        // A wrong password lands the refusal + the one-shot clear latch.
        assert!(v.begin_show_words("nope"));
        assert!(v.words_in_flight());
        v.apply_show_words(Err(CoreError::WrongPassword));
        assert!(!v.words_in_flight());
        assert_eq!(v.words_error(), "Wrong password");
        assert!(!v.has_words());
        assert!(v.take_clear_words_password());
        assert!(!v.take_clear_words_password(), "the latch is one-shot");
    }

    #[test]
    fn show_words_success_holds_zeroized_and_cleared_on_leave() {
        let mut v = SettingsSecurityVm::new();
        assert!(v.begin_show_words("right"));
        let plain = vec!["alpha".to_owned(), "bravo".to_owned(), "charlie".to_owned()];
        v.apply_show_words(Ok(Zeroizing::new(plain)));
        assert!(v.has_words());
        assert_eq!(v.words(), vec!["alpha", "bravo", "charlie"]);
        assert_eq!(v.words_error(), "");
        assert!(!v.take_clear_words_password());

        // Leaving the screen wipes the storage.
        v.clear_words();
        assert!(!v.has_words());
        assert!(v.words().is_empty());
    }

    // ── P6-V14 (finding 020): the 5:00 auto-hide and its countdown ───────

    #[test]
    fn words_countdown_text_warning_and_minute_label() {
        let row = |s: u64, ms: u64| {
            WordsCountdown::for_remaining(Duration::from_secs(s) + Duration::from_millis(ms))
        };
        // Whole seconds round up: 5:00 at the reveal, never 0:00.
        assert_eq!(row(300, 0).text, "Hides in 5:00");
        assert_eq!(row(299, 800).text, "Hides in 5:00");
        assert_eq!(row(299, 0).text, "Hides in 4:59");
        assert_eq!(row(65, 0).text, "Hides in 1:05");
        assert_eq!(row(0, 1).text, "Hides in 0:01");
        // The warning look: the last 30 seconds only.
        assert!(!row(31, 0).warning);
        assert!(row(30, 0).warning);
        assert!(row(1, 0).warning);
        // The accessible label moves once a minute.
        assert_eq!(row(300, 0).label, "Words hide in 5 minutes");
        assert_eq!(row(299, 0).label, "Words hide in 4 minutes");
        assert_eq!(row(240, 0).label, "Words hide in 4 minutes");
        assert_eq!(row(119, 0).label, "Words hide in 1 minute");
        assert_eq!(row(59, 0).label, "Words hide in less than a minute");
    }

    #[test]
    fn words_hide_due_at_five_minutes_and_the_row_pushes_only_changes() {
        let mut v = SettingsSecurityVm::new();
        assert_eq!(v.words_deadline(), None, "no words, no clock");
        assert!(!v.words_hide_due(Instant::now()));

        let before = Instant::now();
        assert!(v.begin_show_words("right"));
        v.apply_show_words(Ok(Zeroizing::new(vec![
            "alpha".to_owned(),
            "bravo".to_owned(),
        ])));
        let after = Instant::now();
        let d = v.words_deadline().expect("the clock starts at the reveal");
        assert!(d >= before + WORDS_SHOW_LIMIT && d <= after + WORDS_SHOW_LIMIT);

        // 4:59 after the reveal: still shown; 5:00: due.
        assert!(!v.words_hide_due(d - Duration::from_secs(1)));
        assert!(v.words_hide_due(d));
        assert!(v.words_hide_due(d + Duration::from_secs(1)));

        // The row: pushed once per change, not per tick.
        let t0 = d - WORDS_SHOW_LIMIT;
        let first = v.take_countdown_change(t0).expect("the first row pushes");
        assert_eq!(first.text, "Hides in 5:00");
        assert_eq!(
            v.take_countdown_change(t0 + Duration::from_millis(200)),
            None
        );
        let next = v
            .take_countdown_change(t0 + Duration::from_millis(1000))
            .expect("a new second pushes");
        assert_eq!(next.text, "Hides in 4:59");

        // Hidden: the clock stops and the row empties (once).
        v.clear_words();
        assert_eq!(v.words_deadline(), None);
        assert!(!v.words_hide_due(d));
        assert_eq!(v.take_countdown_change(d), Some(WordsCountdown::default()));
        assert_eq!(v.take_countdown_change(d), None);
    }

    #[test]
    fn change_password_validates_old_then_new_twice() {
        let mut v = SettingsSecurityVm::new();

        // Empty old.
        assert!(!v.begin_change_password("", "new", "new"));
        assert_eq!(v.change_error(), "Enter your current password");

        // Empty new.
        assert!(!v.begin_change_password("old", "", ""));
        assert_eq!(v.change_error(), "Choose a new password");

        // A mismatch (new twice is the rule).
        assert!(!v.begin_change_password("old", "new", "diff"));
        assert_eq!(v.change_error(), "Passwords do not match");

        // Clean: in flight.
        assert!(v.begin_change_password("old", "new", "new"));
        assert!(v.change_in_flight());
        assert_eq!(v.change_error(), "");

        // While in flight a second click is refused.
        assert!(!v.begin_change_password("old", "x", "x"));

        // Success clears the fields (the latch) and reports success.
        assert!(v.apply_change_password(Ok(())));
        assert!(!v.change_in_flight());
        assert_eq!(v.change_error(), "");
        assert!(v.take_clear_change_fields());
    }

    #[test]
    fn change_password_wrong_old_refuses_and_clears() {
        let mut v = SettingsSecurityVm::new();
        assert!(v.begin_change_password("wrong", "new", "new"));
        assert!(!v.apply_change_password(Err(CoreError::WrongPassword)));
        assert_eq!(v.change_error(), "Wrong password");
        assert!(v.take_clear_change_fields(), "decision 2: the fields clear");
        assert_eq!(v.new_strength_hint(), "");
    }

    /// P6-G01 (finding 045): a busy WAL checkpoint surfaces as `Other`
    /// AFTER the vault commit — the password HAS changed. The screen must
    /// never say "failed"; it names the new password to try and that the
    /// old one still works if it is refused.
    #[test]
    fn change_password_unexpected_error_never_claims_failure() {
        let mut v = SettingsSecurityVm::new();
        assert!(v.begin_change_password("old", "new", "new"));

        assert!(!v.apply_change_password(Err(CoreError::Other(
            "WAL checkpoint busy (another connection is writing)".to_owned(),
        ))));
        let msg = v.change_error().to_owned();
        assert!(!msg.contains("failed"), "must not claim failure: {msg}");
        assert!(
            msg.contains("new password"),
            "must name the new password: {msg}"
        );
        assert!(
            msg.contains("old password"),
            "must say the old password still works if refused: {msg}"
        );
        assert!(v.take_clear_change_fields(), "the fields still clear");
    }

    #[test]
    fn strength_hint_follows_the_new_field_like_onboarding() {
        let mut v = SettingsSecurityVm::new();
        assert_eq!(v.new_strength_hint(), "");
        v.new_password_edited("abc");
        assert_eq!(v.new_strength_hint(), "Short — use at least 8 characters");
        v.new_password_edited("a1234567");
        assert_eq!(
            v.new_strength_hint(),
            "OK — 16 or more characters is stronger"
        );
        v.new_password_edited("a123456789012345");
        assert_eq!(v.new_strength_hint(), "Strong");
        v.new_password_edited("");
        assert_eq!(v.new_strength_hint(), "");
    }

    #[test]
    fn a_refusal_error_survives_the_field_clear_but_a_validation_error_does_not() {
        let mut v = SettingsSecurityVm::new();

        // Empty click: a validation error — an edit clears it.
        assert!(!v.begin_show_words(""));
        v.words_password_edited();
        assert_eq!(v.words_error(), "");

        // Wrong password: a CORE error — the refusal clears the field
        // (the sync), which fires the edited callback, but the error STAYS
        // until the next attempt.
        assert!(v.begin_show_words("nope"));
        v.apply_show_words(Err(CoreError::WrongPassword));
        v.words_password_edited();
        assert_eq!(
            v.words_error(),
            "Wrong password",
            "a core error survives the clear"
        );

        // The change side: a stale mismatch goes with an edit, a core
        // error does not.
        assert!(!v.begin_change_password("old", "new", "diff"));
        v.confirm_password_edited();
        assert_eq!(v.change_error(), "", "the stale mismatch goes");
        assert!(v.begin_change_password("wrong", "new", "new"));
        let _ = v.apply_change_password(Err(CoreError::WrongPassword));
        v.old_password_edited();
        assert_eq!(v.change_error(), "Wrong password");
    }

    #[test]
    fn errors_never_echo_the_password() {
        assert_eq!(
            show_words_error_message(&CoreError::WrongPassword),
            "Wrong password"
        );
        assert_eq!(
            change_password_error_message(&CoreError::WrongPassword),
            "Wrong password"
        );
        for e in [
            CoreError::WrongPassword,
            CoreError::NoWords,
            CoreError::NoWallet,
            CoreError::NotStarted,
            CoreError::Other("secret-pw-xyz".to_owned()),
        ] {
            assert!(!show_words_error_message(&e).contains("secret-pw-xyz"));
            assert!(!change_password_error_message(&e).contains("secret-pw-xyz"));
        }
    }
}
