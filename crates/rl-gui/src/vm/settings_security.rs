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
//!   (decision 1). The words are never written to a file (the encrypted
//!   wallet-file backup is Tools': `vm/backup.rs`, P6-V26b, P6-V48).
//! - the passwords are USER INPUT: they live in the `Security` global's
//!   in-out fields (the kit's masked inputs, P5-A2-1's rules) and are read
//!   once at the click, moved into the `Core` call — never stored in this
//!   VM, never in an error, a log or a Debug dump (the manual `VmResult`
//!   Debug in `mod.rs` redacts the words outcome).
//!
//! Formatting and data live here (PLAN §7 rule 1: no business logic in
//! `ui/screens/settings-security.slint`).
//!
//! P6-V19c (findings 011 cards 4-6 and 066 card 5, lock-2fa spec §5 V19):
//! - the "Ask again before sending" switch shows Core's value
//!   (`lock_status().ask_again`); flipping it either way opens a small
//!   prompt — the password, plus the code when turning it OFF with
//!   two-step unlock on (spec D2) — and only Core's answer moves it;
//! - Show words and Change password gain a code box when Core says
//!   two-step unlock is on (its `lock_status().second_factor`) or answers
//!   with a two-step error; the VM keeps no flag of its own that could
//!   hide a box Core asks for;
//! - Core's `SecondFactorWait` counts down on the box that got it, in V19a's
//!   wording, and that box's button is disabled until it ends. The clock is
//!   the tick's `now` ([`SettingsSecurityVm::tick`]), so tests drive it.
//!
//! Codes, like passwords, are user input in the `Security` global, read once
//! at the press and never stored here.
//!
//! P6-V21 (finding 066 cards 6-7, lock-2fa spec §5 V21): the section
//! "Two-step unlock (2FA)" — Turn on opens the setup page
//! ([`crate::vm::second_factor`]); Turn off opens a prompt for the password
//! and a code (`Core::disable_second_factor`; only Core's answer turns it
//! off). While Core keeps a reset record (`second_factor_reset`) the
//! section says when and how two-step unlock was turned off.

use std::time::{Duration, Instant};

use zeroize::{Zeroize, Zeroizing};

use crate::vm::format::TimeZone;
use crate::vm::password_checklist::{self, PasswordChecklist};
use crate::vm::router::Screen;
use rl_core::api::{CoreError, LockStatus, PasswordProblem, ResetKind};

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
            0 => crate::i18n::tr("Words hide in less than a minute").into_owned(),
            1 => crate::i18n::tr("Words hide in 1 minute").into_owned(),
            n => {
                let count = n.to_string();
                crate::i18n::tr_args("Words hide in {} minutes", &[&count])
            }
        };
        let secs_padded = format!("{s:02}");
        let minutes = m.to_string();
        Self {
            text: crate::i18n::tr_args("Hides in {}:{}", &[&minutes, &secs_padded]),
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
        CoreError::WrongPassword => crate::i18n::tr("Wrong password").into_owned(),
        CoreError::NoWords => {
            crate::i18n::tr("This wallet holds no words — it was restored from a key").into_owned()
        }
        CoreError::NoWallet => {
            crate::i18n::tr("No wallet yet — create or restore one first").into_owned()
        }
        _ => crate::i18n::tr("Showing the words failed — try again").into_owned(),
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
        CoreError::WrongPassword => crate::i18n::tr("Wrong password").into_owned(),
        CoreError::NoWallet => {
            crate::i18n::tr("No wallet yet — create or restore one first").into_owned()
        }
        // P6-V20: Core's rule refused the new password (e.g. the name check
        // the GUI cannot run: it does not know the wallet's name).
        CoreError::WeakPassword(PasswordProblem::Common | PasswordProblem::ContainsWalletName) => {
            crate::i18n::tr(password_checklist::TOO_COMMON).into_owned()
        }
        CoreError::WeakPassword(p) => crate::i18n::tr_dyn(&p.to_string()),
        _ => crate::i18n::tr(
            "The change could not be confirmed. Unlock with your new \
              password; if it is refused, your old password still works.",
        )
        .into_owned(),
    }
}

/// P6-V19c: the code box's line for a two-step answer — V19a's texts (Core's
/// own sentences, as the lock screen shows them). `None` for any other
/// error: that one belongs on the password line.
#[must_use]
pub fn code_error_message(e: &CoreError) -> Option<String> {
    match e {
        CoreError::SecondFactorRequired
        | CoreError::SecondFactorWrong
        | CoreError::SecondFactorWait { .. }
        | CoreError::ClockOff => Some(super::lock::unlock_error_message(e)),
        _ => None,
    }
}

/// P6-V19c: the switch prompt's password line for a refused
/// `Core::set_ask_again` that is not a two-step answer (closed lane: no
/// payload is interpolated, same rule as [`show_words_error_message`]).
#[must_use]
pub fn ask_again_error_message(e: &CoreError) -> String {
    match e {
        CoreError::WrongPassword => crate::i18n::tr("Wrong password").into_owned(),
        CoreError::WalletLocked => crate::i18n::tr("The wallet is locked").into_owned(),
        CoreError::NoWallet => {
            crate::i18n::tr("No wallet yet — create or restore one first").into_owned()
        }
        _ => crate::i18n::tr("Changing the switch failed — try again").into_owned(),
    }
}

/// P6-V19c: the prompt's note after any refusal — the switch stayed where
/// it was (finding 011: a wrong password or code says so in plain words).
pub const ASK_NOT_CHANGED: &str = "The switch was not changed.";

/// P6-V21: the Turn off prompt's sentence.
pub const TWO_STEP_OFF_PROMPT: &str =
    "To turn off 2FA, enter your password and the code from your authenticator app.";

/// P6-V21: the Turn off prompt's note after any refusal.
pub const TWO_STEP_STILL_ON: &str = "2FA is still on.";

/// P6-V21: the Turn off prompt's password line for a refusal that is not a
/// two-step answer (no payload is interpolated — same rule as
/// [`show_words_error_message`]).
#[must_use]
pub fn turn_off_error_message(e: &CoreError) -> String {
    match e {
        CoreError::WrongPassword => crate::i18n::tr("Wrong password").into_owned(),
        CoreError::WalletLocked => crate::i18n::tr("The wallet is locked").into_owned(),
        _ => crate::i18n::tr("Turning it off failed — try again").into_owned(),
    }
}

/// P6-V21: the section's line while Core keeps a reset record — "Two-step
/// unlock was turned off with the recovery words on Dec 15, 2026" (the send
/// screen's date format; P6-V30d: the local day, as every past date the
/// GUI shows — [`reset_note_in`] with the effective display zone,
/// `format::display_zone`, P6-V44).
#[must_use]
pub fn reset_note(at: i64, kind: ResetKind) -> String {
    reset_note_in(at, kind, &crate::vm::format::display_zone())
}

/// [`reset_note`] in the zone `zone` (the test seam; a zone the user picks):
/// the date is `at`'s day on `zone`'s wall clock at that instant.
#[must_use]
pub fn reset_note_in(at: i64, kind: ResetKind, zone: &TimeZone) -> String {
    let how = match kind {
        ResetKind::Words => crate::i18n::tr("the recovery words").into_owned(),
        ResetKind::Code => crate::i18n::tr("the reset code").into_owned(),
    };
    let when = crate::vm::send::about_date(at, 0, zone);
    crate::i18n::tr_args("2FA was turned off with {} on {}", &[&how, &when])
}

/// "1 second" / "N seconds" (the code wait's countdown, V19a's wording).
fn seconds_words(n: u64) -> String {
    if n == 1 {
        crate::i18n::tr("1 second").into_owned()
    } else {
        let count = n.to_string();
        crate::i18n::tr_args("{} seconds", &[&count])
    }
}

/// P6-V19c: one code box on the page — Show words, Change password and the
/// switch's prompt each have one. It holds no code: the code is user input
/// in the `Security` global, read once at the press.
#[derive(Default)]
struct CodeBox {
    /// Core answered this action with a two-step answer: the box shows even
    /// when the hint said two-step unlock is off.
    core_asked: bool,
    /// The box's line (empty = none).
    error: String,
    /// The page's code wait counts down on this box.
    waiting: bool,
}

/// Which code box an answer belongs to (P6-V19c).
#[derive(Clone, Copy)]
enum Which {
    Words,
    Change,
    Ask,
    /// P6-V21: the Turn off prompt.
    Off,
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
    /// The live checklist under the NEW password field (P6-V20: rl-core's
    /// rule, the same as onboarding).
    new_checklist: PasswordChecklist,
    /// The change error is Core's-rule validation (an edit clears it).
    change_error_is_rule: bool,
    /// P6-V20 (finding 064 item 7): the wallet was unlocked with a password
    /// that fails today's rule — the page shows a line. Memory only.
    weak_password: bool,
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

    // ── P6-V19c ──────────────────────────────────────────────────────────
    /// Core's "Ask again before sending" (`None` until an unlocked
    /// `lock_status` lands; the switch stays disabled until then).
    ask_again: Option<bool>,
    /// Core says two-step unlock is on (its unlocked `lock_status`).
    second_factor: bool,
    /// The switch's prompt is open, to move the switch to this value.
    ask_target: Option<bool>,
    /// A `Core::set_ask_again` call is in flight.
    ask_in_flight: bool,
    /// The prompt's password line (empty = none).
    ask_error: String,
    /// The last try was refused: the "not changed" note shows.
    ask_refused: bool,
    /// The prompt's password and code boxes clear once (the sync consumes
    /// the latch).
    clear_ask_fields: bool,
    ask_code: CodeBox,
    words_code: CodeBox,
    change_code: CodeBox,
    /// Core's code wait (`SecondFactorWait`): when it ends, and its seconds
    /// as last counted by [`Self::tick`] (0 = none).
    code_wait_until: Option<Instant>,
    code_wait_secs: u64,
    /// P6-X22: two-step turned off — the three forms' code boxes clear once
    /// (the sync consumes the latch).
    clear_code_fields: bool,

    // ── P6-V21: two-step unlock ──────────────────────────────────────────
    /// Core's reset record (unlocked `lock_status`): when and how two-step
    /// unlock was last turned off through a reset.
    second_factor_reset: Option<(i64, ResetKind)>,
    /// The Turn off prompt is open.
    off_open: bool,
    /// A `Core::disable_second_factor` call is in flight.
    off_in_flight: bool,
    /// The prompt's password line (empty = none).
    off_error: String,
    /// The last try was refused: "still on" shows.
    off_refused: bool,
    /// The prompt's boxes clear once (the sync consumes the latch).
    clear_off_fields: bool,
    off_code: CodeBox,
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
        if self.words_error == crate::i18n::tr(WORDS_VALIDATION_EMPTY).into_owned() {
            self.words_error.clear();
        }
    }

    /// The "Show words" button fired with `password`. Validates the
    /// precondition (decision 1: the password FIRST) and marks the call in
    /// flight. Returns whether `Core::export_words` should be fired.
    #[must_use]
    pub fn begin_show_words(&mut self, password: &str) -> bool {
        if self.words_in_flight || self.words_waiting() {
            return false;
        }
        self.words_code.error.clear();
        if password.is_empty() {
            self.words_error = crate::i18n::tr(WORDS_VALIDATION_EMPTY).into_owned();
            return false;
        }
        self.words_error.clear();
        self.clear_words_password = false;
        self.words_in_flight = true;
        true
    }

    /// The `Core::export_words_with_code` result landed (see
    /// [`Self::apply_show_words_at`]); the clock is read here.
    pub fn apply_show_words(&mut self, res: Result<Zeroizing<Vec<String>>, CoreError>) {
        self.apply_show_words_at(res, Instant::now());
    }

    /// The `Core::export_words_with_code` result landed at `now`.
    ///
    /// On success the words move straight into the zeroized storage. On
    /// failure (a wrong password above all) the error line shows and the
    /// password and code fields are cleared (the sync consumes
    /// [`Self::take_clear_words_password`]). A two-step answer goes to the
    /// code box (P6-V19c), which shows from then on.
    pub fn apply_show_words_at(
        &mut self,
        res: Result<Zeroizing<Vec<String>>, CoreError>,
        now: Instant,
    ) {
        self.words_in_flight = false;
        match res {
            Ok(mut words) => {
                let plain: Vec<String> = std::mem::take(words.as_mut());
                self.words = Zeroizing::new(plain.into_iter().map(Zeroizing::new).collect());
                // The seeds changed → the UI model rebuilds once (P5-FX-014
                // dirty flag).
                self.words_model_stale = true;
                self.words_error.clear();
                self.words_code.error.clear();
                self.clear_words_password = false;
                // P6-V14: the 5:00 clock starts as the words appear.
                self.words_deadline = Some(Instant::now() + WORDS_SHOW_LIMIT);
                // P6-V19c: the switch's section folds away beside the shown
                // words — an open prompt closes and its boxes empty.
                if self.ask_target.is_some() && !self.ask_in_flight {
                    self.close_ask_prompt();
                    self.clear_ask_fields = true;
                }
                // P6-X22 (a2 GPT F3 = a2 Gemini F2): the two-step section
                // folds away too — its Turn off prompt closes and its
                // password and code empty (a running call keeps it until
                // Core answers).
                if self.off_open && !self.off_in_flight {
                    self.close_off_prompt();
                    self.clear_off_fields = true;
                }
            }
            Err(e) => {
                self.clear_words();
                if !self.take_code_answer(Which::Words, &e, now) {
                    self.words_error = show_words_error_message(&e);
                }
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

    /// P6-X04 (finding 121): drop a Show-words request and any shown words
    /// (the wallet locked, or the result landed away from this page). The
    /// button comes back; the caller throws the late result away.
    pub fn cancel_show_words(&mut self) {
        self.words_in_flight = false;
        self.clear_words();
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

    /// The live checklist under the NEW password field (P6-V20).
    #[must_use]
    pub const fn new_checklist(&self) -> &PasswordChecklist {
        &self.new_checklist
    }

    /// P6-V20: the unlock judged the typed password against today's rule
    /// (memory only — never written anywhere).
    pub fn set_weak_password(&mut self, weak: bool) {
        self.weak_password = weak;
    }

    /// The Security page's line for a password that fails today's rule
    /// ("" = none).
    #[must_use]
    pub const fn weak_password_line(&self) -> &'static str {
        if self.weak_password {
            password_checklist::WEAK_SECURITY_LINE
        } else {
            ""
        }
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
        // The wallet's name is not known to the GUI here: the name check
        // is Core's (its refusal shows as the change error).
        self.new_checklist.edited(new, "");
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
        if self.change_error_is_rule {
            self.change_error.clear();
            self.change_error_is_rule = false;
        }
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
        if self.change_in_flight || self.change_waiting() {
            return false;
        }
        self.change_code.error.clear();
        self.change_error_is_rule = false;
        self.change_error = if old.is_empty() {
            CHANGE_VALIDATION_EMPTY_OLD.to_owned()
        } else if new.is_empty() {
            CHANGE_VALIDATION_EMPTY_NEW.to_owned()
        } else if let Some(m) = password_checklist::problem_message(new, "") {
            // P6-V20: Core's rule (the button is disabled until it passes).
            self.change_error_is_rule = true;
            m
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
        self.apply_change_password_at(res, Instant::now())
    }

    /// [`Self::apply_change_password`] at `now` (P6-V19c: a two-step answer
    /// goes to the code box — never to the "could not be confirmed" line,
    /// which is for a change that may have committed).
    #[must_use]
    pub fn apply_change_password_at(&mut self, res: Result<(), CoreError>, now: Instant) -> bool {
        let ok = res.is_ok();
        self.change_in_flight = false;
        self.change_error_is_rule = false;
        match res {
            Ok(()) => {
                self.change_error.clear();
                self.change_code.error.clear();
                // The new password passed Core's rule: the line goes.
                self.weak_password = false;
            }
            Err(e) => {
                if !self.take_code_answer(Which::Change, &e, now) {
                    self.change_error = change_password_error_message(&e);
                }
            }
        }
        self.new_checklist.clear();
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

    // ── P6-V19c: Core's lock status, the code boxes and their wait ──────

    /// Core's lock status landed (read when the screen is entered, and
    /// returned by `set_ask_again`): the switch and the code boxes follow
    /// it. A locked or wallet-less status says nothing about the vault and
    /// is ignored.
    pub fn apply_status(&mut self, st: &LockStatus) {
        if !st.exists || !st.unlocked {
            return;
        }
        self.ask_again = Some(st.ask_again);
        if self.second_factor && !st.second_factor {
            // P6-X22 (a2 GPT F5 = a2 Gemini F3): two-step just turned off.
            // No form takes a code now: every box Core opened goes with its
            // line and wait, and what was typed in them empties.
            self.words_code = CodeBox::default();
            self.change_code = CodeBox::default();
            self.ask_code = CodeBox::default();
            self.clear_code_fields = true;
        }
        self.second_factor = st.second_factor;
        // P6-V21: the reset record (kept by Core until two-step is on again).
        self.second_factor_reset = st.second_factor_reset;
    }

    /// Core says two-step unlock is on.
    #[must_use]
    pub fn second_factor(&self) -> bool {
        self.second_factor
    }

    /// A two-step answer for `which`: the box shows from now on with its
    /// line, or — `SecondFactorWait` — the countdown starts on it. Returns
    /// `false` for any other error (a password line).
    fn take_code_answer(&mut self, which: Which, e: &CoreError, now: Instant) -> bool {
        let Some(line) = code_error_message(e) else {
            return false;
        };
        let wait = match e {
            CoreError::SecondFactorWait { seconds } if *seconds > 0 => Some(*seconds),
            _ => None,
        };
        let b = self.code_box_mut(which);
        b.core_asked = true;
        if wait.is_some() {
            // The countdown is the line while it runs; when it ends the line
            // clears for the next code (V19a's rule).
            b.error.clear();
            b.waiting = true;
        } else {
            b.error = line;
        }
        if let Some(secs) = wait {
            self.code_wait_until = Some(now + Duration::from_secs(secs));
            self.code_wait_secs = secs;
        }
        true
    }

    fn code_box_mut(&mut self, which: Which) -> &mut CodeBox {
        match which {
            Which::Words => &mut self.words_code,
            Which::Change => &mut self.change_code,
            Which::Ask => &mut self.ask_code,
            Which::Off => &mut self.off_code,
        }
    }

    /// A box's line: the countdown while the wait runs on it, else its own.
    fn code_line(&self, b: &CodeBox) -> String {
        if b.waiting && self.code_wait_secs > 0 {
            let left = seconds_words(self.code_wait_secs);
            crate::i18n::tr_args("Wait {}, then enter a new code.", &[&left])
        } else {
            b.error.clone()
        }
    }

    /// One clock tick at `now` (the app's 200 ms tick): the code wait's
    /// seconds recount (rounded up); at zero it ends and the buttons work
    /// again. Returns whether anything shown changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let Some(until) = self.code_wait_until else {
            return false;
        };
        let left = until.saturating_duration_since(now);
        let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        if secs == 0 {
            self.code_wait_until = None;
            for b in [
                &mut self.words_code,
                &mut self.change_code,
                &mut self.ask_code,
                &mut self.off_code,
            ] {
                b.waiting = false;
            }
        }
        let changed = secs != self.code_wait_secs;
        self.code_wait_secs = secs;
        changed
    }

    /// Show words has its code box (Core's hint or Core's answer).
    #[must_use]
    pub fn words_code_shown(&self) -> bool {
        self.second_factor || self.words_code.core_asked
    }

    /// Show words' code line (the countdown while a wait runs on it).
    #[must_use]
    pub fn words_code_error(&self) -> String {
        self.code_line(&self.words_code)
    }

    /// Core's code wait runs on Show words: its button is disabled.
    #[must_use]
    pub fn words_waiting(&self) -> bool {
        self.words_code.waiting && self.code_wait_secs > 0
    }

    /// Change password has its code box (Core's hint or Core's answer).
    #[must_use]
    pub fn change_code_shown(&self) -> bool {
        self.second_factor || self.change_code.core_asked
    }

    /// Change password's code line.
    #[must_use]
    pub fn change_code_error(&self) -> String {
        self.code_line(&self.change_code)
    }

    /// Core's code wait runs on Change password: its button is disabled.
    #[must_use]
    pub fn change_waiting(&self) -> bool {
        self.change_code.waiting && self.code_wait_secs > 0
    }

    // ── P6-V19c: "Ask again before sending" ──────────────────────────────

    /// The switch's position: Core's value (on until it is known — Core's
    /// default).
    #[must_use]
    pub fn ask_again(&self) -> bool {
        self.ask_again.unwrap_or(true)
    }

    /// Core's value is known (the switch is enabled only then).
    #[must_use]
    pub fn ask_known(&self) -> bool {
        self.ask_again.is_some()
    }

    /// The switch's prompt is open.
    #[must_use]
    pub fn ask_prompt_open(&self) -> bool {
        self.ask_target.is_some()
    }

    /// A `Core::set_ask_again` call is in flight.
    #[must_use]
    pub fn ask_in_flight(&self) -> bool {
        self.ask_in_flight
    }

    /// The prompt has a code box: turning the switch OFF with two-step
    /// unlock on (turning it back on takes the password alone — spec D2),
    /// or Core answered this prompt with a two-step answer.
    #[must_use]
    pub fn ask_code_shown(&self) -> bool {
        match self.ask_target {
            None => false,
            Some(target) => (!target && self.second_factor) || self.ask_code.core_asked,
        }
    }

    /// The prompt's sentence.
    #[must_use]
    pub fn ask_prompt_text(&self) -> String {
        match self.ask_target {
            Some(false) if self.ask_code_shown() => crate::i18n::tr(
                "To turn this off, enter your password and the code from your authenticator app.",
            )
            .into_owned(),
            Some(false) => crate::i18n::tr("To turn this off, enter your password.").into_owned(),
            Some(true) => {
                crate::i18n::tr("To turn this back on, enter your password.").into_owned()
            }
            None => String::new(),
        }
    }

    /// The prompt's confirm button.
    #[must_use]
    pub fn ask_confirm_text(&self) -> String {
        if self.ask_target == Some(true) {
            crate::i18n::tr("Turn on").into_owned()
        } else {
            crate::i18n::tr("Turn off").into_owned()
        }
    }

    /// The prompt's password line (empty = none).
    #[must_use]
    pub fn ask_error(&self) -> &str {
        &self.ask_error
    }

    /// The prompt's code line (the countdown while a wait runs on it).
    #[must_use]
    pub fn ask_code_error(&self) -> String {
        self.code_line(&self.ask_code)
    }

    /// The prompt's note: the switch stayed where it was ("" = none).
    #[must_use]
    pub fn ask_note(&self) -> String {
        if self.ask_refused {
            crate::i18n::tr(ASK_NOT_CHANGED).into_owned()
        } else {
            String::new()
        }
    }

    /// Core's code wait runs on the prompt: its confirm button is disabled.
    #[must_use]
    pub fn ask_waiting(&self) -> bool {
        self.ask_code.waiting && self.code_wait_secs > 0
    }

    /// The switch was flipped: open the prompt for the other position. The
    /// switch itself stays at Core's value (the sync writes it back). Does
    /// nothing until Core's value is known, while a prompt is open or a
    /// call runs. Returns whether the prompt opened.
    pub fn ask_again_toggled(&mut self) -> bool {
        let Some(on) = self.ask_again else {
            return false;
        };
        if self.ask_in_flight || self.ask_target.is_some() {
            return false;
        }
        self.close_ask_prompt();
        self.ask_target = Some(!on);
        true
    }

    /// The prompt's confirm fired with `password` (the code is read by the
    /// caller). Returns the switch position to ask Core for, or `None` when
    /// nothing should be fired (no prompt, a call in flight, a running wait,
    /// an empty password — that one shows its line).
    #[must_use]
    pub fn begin_set_ask_again(&mut self, password: &str) -> Option<bool> {
        let target = self.ask_target?;
        if self.ask_in_flight || self.ask_waiting() {
            return None;
        }
        self.ask_refused = false;
        self.ask_code.error.clear();
        if password.is_empty() {
            self.ask_error = crate::i18n::tr(WORDS_VALIDATION_EMPTY).into_owned();
            return None;
        }
        self.ask_error.clear();
        self.ask_in_flight = true;
        Some(target)
    }

    /// The `Core::set_ask_again` result landed (see
    /// [`Self::apply_set_ask_again_at`]); the clock is read here.
    pub fn apply_set_ask_again(&mut self, res: Result<LockStatus, CoreError>) {
        self.apply_set_ask_again_at(res, Instant::now());
    }

    /// The `Core::set_ask_again` result landed at `now`. Success: the
    /// switch takes Core's new value and the prompt closes. A refusal keeps
    /// the switch where it was, the prompt open with its line and the note.
    /// Either way the prompt's boxes empty (the sync consumes the latch).
    /// A refusal that lands after the prompt closed (a lock, leaving the
    /// screen) shows nothing.
    pub fn apply_set_ask_again_at(&mut self, res: Result<LockStatus, CoreError>, now: Instant) {
        self.ask_in_flight = false;
        self.clear_ask_fields = true;
        match res {
            Ok(st) => {
                self.apply_status(&st);
                self.close_ask_prompt();
            }
            Err(e) => {
                if self.ask_target.is_none() {
                    return;
                }
                self.ask_refused = true;
                if !self.take_code_answer(Which::Ask, &e, now) {
                    self.ask_error = ask_again_error_message(&e);
                }
            }
        }
    }

    /// "Cancel" on the prompt: it closes and its boxes empty (ignored while
    /// a call runs — the button is disabled then).
    pub fn cancel_ask_prompt(&mut self) {
        if self.ask_in_flight {
            return;
        }
        self.close_ask_prompt();
        self.clear_ask_fields = true;
    }

    /// The wallet locks with the page open (008/009): the prompt closes and
    /// its boxes empty, also with a call in flight (its answer still moves
    /// the switch; a refusal shows nothing).
    pub fn on_lock(&mut self) {
        self.close_ask_prompt();
        self.clear_ask_fields = true;
        // P6-V21: the Turn off prompt closes too.
        self.close_off_prompt();
        self.clear_off_fields = true;
    }

    fn close_ask_prompt(&mut self) {
        self.ask_target = None;
        self.ask_error.clear();
        self.ask_refused = false;
        self.ask_code = CodeBox::default();
    }

    /// The prompt's clear latch (the sync consumes it once).
    #[must_use]
    pub fn take_clear_ask_fields(&mut self) -> bool {
        let c = self.clear_ask_fields;
        self.clear_ask_fields = false;
        c
    }

    // ── P6-V21: "Two-step unlock (2FA)" ──────────────────────────────────

    /// Core's unlocked status has reached the page (the section's buttons
    /// are enabled only then).
    #[must_use]
    pub fn two_step_known(&self) -> bool {
        self.ask_again.is_some()
    }

    /// The section's state line.
    #[must_use]
    pub fn two_step_state_text(&self) -> String {
        if !self.two_step_known() {
            String::new()
        } else if self.second_factor {
            crate::i18n::tr("2FA is on.").into_owned()
        } else {
            crate::i18n::tr("2FA is off.").into_owned()
        }
    }

    /// The reset line ("" = none): shown while Core keeps the record and
    /// two-step unlock is off.
    #[must_use]
    pub fn two_step_reset_note(&self) -> String {
        match self.second_factor_reset {
            Some((at, kind)) if !self.second_factor => reset_note(at, kind),
            _ => String::new(),
        }
    }

    /// "Turn off two-step unlock" was pressed: the prompt opens (only with
    /// two-step on, Core's status known and no call running). Returns
    /// whether it opened.
    pub fn open_turn_off(&mut self) -> bool {
        if !self.two_step_known() || !self.second_factor || self.off_in_flight || self.off_open {
            return false;
        }
        self.close_off_prompt();
        self.off_open = true;
        true
    }

    /// The Turn off prompt is open.
    #[must_use]
    pub fn off_prompt_open(&self) -> bool {
        self.off_open
    }

    /// A `Core::disable_second_factor` call is in flight.
    #[must_use]
    pub fn off_in_flight(&self) -> bool {
        self.off_in_flight
    }

    /// The prompt's password line.
    #[must_use]
    pub fn off_error(&self) -> &str {
        &self.off_error
    }

    /// The prompt's code line (the countdown while a wait runs on it).
    #[must_use]
    pub fn off_code_error(&self) -> String {
        self.code_line(&self.off_code)
    }

    /// Core's code wait runs on the prompt: its confirm is disabled.
    #[must_use]
    pub fn off_waiting(&self) -> bool {
        self.off_code.waiting && self.code_wait_secs > 0
    }

    /// The prompt's note after a refusal ("" = none).
    #[must_use]
    pub fn off_note(&self) -> String {
        if self.off_refused {
            crate::i18n::tr(TWO_STEP_STILL_ON).into_owned()
        } else {
            String::new()
        }
    }

    /// The prompt's confirm fired with `password` and whether a code was
    /// typed (the code itself is read by the caller). Returns whether
    /// `Core::disable_second_factor` should be fired: not without the
    /// prompt, during a call or a wait, or with an empty box (that box shows
    /// its line instead).
    #[must_use]
    pub fn begin_turn_off(&mut self, password: &str, code_typed: bool) -> bool {
        if !self.off_open || self.off_in_flight || self.off_waiting() {
            return false;
        }
        self.off_refused = false;
        self.off_error.clear();
        self.off_code.error.clear();
        if password.is_empty() {
            self.off_error = crate::i18n::tr(WORDS_VALIDATION_EMPTY).into_owned();
            return false;
        }
        if !code_typed {
            self.off_code.error = CoreError::SecondFactorRequired.to_string();
            return false;
        }
        self.off_in_flight = true;
        true
    }

    /// The `Core::disable_second_factor` result landed at `now`. Success:
    /// the section follows Core's new status and the prompt closes. A
    /// refusal keeps two-step on, the prompt open with its line and the
    /// note. Either way the boxes empty (the latch). A refusal that lands
    /// after the prompt closed shows nothing.
    pub fn apply_turn_off_at(&mut self, res: Result<LockStatus, CoreError>, now: Instant) {
        self.off_in_flight = false;
        self.clear_off_fields = true;
        match res {
            Ok(st) => {
                self.apply_status(&st);
                self.close_off_prompt();
            }
            Err(e) => {
                if !self.off_open {
                    return;
                }
                self.off_refused = true;
                if !self.take_code_answer(Which::Off, &e, now) {
                    self.off_error = turn_off_error_message(&e);
                }
            }
        }
    }

    /// "Keep it on" on the prompt: it closes and its boxes empty (ignored
    /// while a call runs).
    pub fn cancel_turn_off(&mut self) {
        if self.off_in_flight {
            return;
        }
        self.close_off_prompt();
        self.clear_off_fields = true;
    }

    fn close_off_prompt(&mut self) {
        self.off_open = false;
        self.off_error.clear();
        self.off_refused = false;
        self.off_code = CodeBox::default();
    }

    /// The Turn off prompt's clear latch (the sync consumes it once).
    #[must_use]
    pub fn take_clear_off_fields(&mut self) -> bool {
        let c = self.clear_off_fields;
        self.clear_off_fields = false;
        c
    }

    /// P6-X22: the three code boxes' clear latch after two-step turned off
    /// (the sync consumes it once).
    #[must_use]
    pub fn take_clear_code_fields(&mut self) -> bool {
        std::mem::take(&mut self.clear_code_fields)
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
        assert!(!v.begin_change_password("", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert_eq!(v.change_error(), "Enter your current password");

        // Empty new.
        assert!(!v.begin_change_password("old", "", ""));
        assert_eq!(v.change_error(), "Choose a new password");

        // A mismatch (new twice is the rule).
        assert!(!v.begin_change_password("old", "Cp2!xNv7#qLm", "diff"));
        assert_eq!(v.change_error(), "Passwords do not match");

        // Clean: in flight.
        assert!(v.begin_change_password("old", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert!(v.change_in_flight());
        assert_eq!(v.change_error(), "");

        // While in flight a second click is refused.
        assert!(!v.begin_change_password("old", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));

        // Success clears the fields (the latch) and reports success.
        assert!(v.apply_change_password(Ok(())));
        assert!(!v.change_in_flight());
        assert_eq!(v.change_error(), "");
        assert!(v.take_clear_change_fields());
    }

    #[test]
    fn change_password_wrong_old_refuses_and_clears() {
        let mut v = SettingsSecurityVm::new();
        assert!(v.begin_change_password("wrong", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert!(!v.apply_change_password(Err(CoreError::WrongPassword)));
        assert_eq!(v.change_error(), "Wrong password");
        assert!(v.take_clear_change_fields(), "decision 2: the fields clear");
        assert_eq!(v.new_checklist(), &PasswordChecklist::default());
    }

    /// P6-G01 (finding 045): a busy WAL checkpoint surfaces as `Other`
    /// AFTER the vault commit — the password HAS changed. The screen must
    /// never say "failed"; it names the new password to try and that the
    /// old one still works if it is refused.
    #[test]
    fn change_password_unexpected_error_never_claims_failure() {
        let mut v = SettingsSecurityVm::new();
        assert!(v.begin_change_password("old", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));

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
    fn checklist_follows_the_new_field_like_onboarding() {
        let mut v = SettingsSecurityVm::new();
        assert!(!v.new_checklist().ok());
        v.new_password_edited("abc");
        assert!(!v.new_checklist().to_ui().long);
        v.new_password_edited("Password123!");
        assert!(v.new_checklist().report().checklist_met());
        assert_eq!(v.new_checklist().note(), password_checklist::TOO_COMMON);
        v.new_password_edited("Cp2!xNv7#qLm");
        assert!(v.new_checklist().ok());
        v.new_password_edited("");
        assert_eq!(v.new_checklist(), &PasswordChecklist::default());
    }

    #[test]
    fn weak_new_password_refuses_before_core_and_an_edit_clears_it() {
        let mut v = SettingsSecurityVm::new();
        assert!(!v.begin_change_password("old", "aaaaaaaaaaaaaaaa", "aaaaaaaaaaaaaaaa"));
        assert!(!v.change_in_flight());
        assert!(!v.change_error().is_empty());
        v.new_password_edited("aaaaaaaaaaaaaaaaB");
        assert_eq!(v.change_error(), "", "an edit clears the rule line");
        // Core's own refusal (the name check) maps to the too-common line.
        assert!(v.begin_change_password("old", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert!(!v.apply_change_password(Err(CoreError::WeakPassword(
            PasswordProblem::ContainsWalletName
        ))));
        assert_eq!(v.change_error(), password_checklist::TOO_COMMON);
    }

    #[test]
    fn weak_line_shows_until_a_successful_change() {
        let mut v = SettingsSecurityVm::new();
        assert_eq!(v.weak_password_line(), "");
        v.set_weak_password(true);
        assert_eq!(
            v.weak_password_line(),
            password_checklist::WEAK_SECURITY_LINE
        );
        assert!(v.begin_change_password("old", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert!(v.apply_change_password(Ok(())));
        assert_eq!(v.weak_password_line(), "");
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
        assert!(!v.begin_change_password("old", "Cp2!xNv7#qLm", "diff"));
        v.confirm_password_edited();
        assert_eq!(v.change_error(), "", "the stale mismatch goes");
        assert!(v.begin_change_password("wrong", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        let _ = v.apply_change_password(Err(CoreError::WrongPassword));
        v.old_password_edited();
        assert_eq!(v.change_error(), "Wrong password");
    }

    // ── P6-V19c: the switch, the code boxes and their wait ───────────────

    fn unlocked(ask_again: bool, second_factor: bool) -> LockStatus {
        LockStatus {
            exists: true,
            unlocked: true,
            second_factor,
            ask_again,
            ..LockStatus::default()
        }
    }

    /// Core's answer shows a code box even with no hint (a status that has
    /// not landed): the box is never decided by the VM's own flag alone.
    #[test]
    fn core_asking_for_a_code_shows_the_box_without_a_hint() {
        let t0 = Instant::now();
        let mut v = SettingsSecurityVm::new();
        assert!(!v.words_code_shown() && !v.change_code_shown());

        assert!(v.begin_show_words("pw-typed-here"));
        v.apply_show_words_at(Err(CoreError::SecondFactorRequired), t0);
        assert!(v.words_code_shown(), "Core asked: the box shows");
        assert_eq!(
            v.words_code_error(),
            "Enter the code from your authenticator app."
        );
        assert_eq!(v.words_error(), "", "the password line stays empty");
        assert!(v.take_clear_words_password(), "both boxes empty");
        assert!(!v.change_code_shown(), "only the box Core answered");

        assert!(v.begin_change_password("old-pw", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert!(!v.apply_change_password_at(Err(CoreError::SecondFactorWrong), t0));
        assert!(v.change_code_shown());
        assert_eq!(v.change_code_error(), "That code is not right. Try again.");
        assert_eq!(
            v.change_error(),
            "",
            "a refused code is not the 'could not be confirmed' line"
        );
        assert!(v.take_clear_change_fields());

        // The hint alone shows both boxes; a locked status is ignored.
        let mut v = SettingsSecurityVm::new();
        v.apply_status(&LockStatus {
            exists: true,
            unlocked: false,
            second_factor: true,
            ..LockStatus::default()
        });
        assert!(!v.words_code_shown() && !v.ask_known());
        v.apply_status(&unlocked(true, true));
        assert!(v.words_code_shown() && v.change_code_shown());
    }

    /// `SecondFactorWait` counts down on the box that got it, in V19a's
    /// wording; its button is disabled until the wait ends.
    #[test]
    fn a_code_wait_counts_down_and_disables_its_button() {
        let t0 = Instant::now();
        let mut v = SettingsSecurityVm::new();
        v.apply_status(&unlocked(true, true));
        assert!(v.begin_show_words("pw-typed-here"));
        v.apply_show_words_at(Err(CoreError::SecondFactorWait { seconds: 30 }), t0);
        assert!(v.words_waiting());
        assert_eq!(
            v.words_code_error(),
            "Wait 30 seconds, then enter a new code."
        );
        assert!(
            !v.begin_show_words("pw-typed-here"),
            "refused while waiting"
        );
        assert!(!v.change_waiting(), "the other boxes keep their buttons");
        assert!(v.tick(t0 + Duration::from_millis(29_500)));
        assert_eq!(
            v.words_code_error(),
            "Wait 1 second, then enter a new code."
        );
        assert!(v.tick(t0 + Duration::from_secs(30)));
        assert!(!v.words_waiting());
        assert_eq!(
            v.words_code_error(),
            "",
            "the line clears for the next code"
        );
        assert!(v.begin_show_words("pw-typed-here"));
    }

    /// The switch: unknown ⇒ inert; flipping opens the prompt for the
    /// other position; the code box only for turning it off with two-step
    /// unlock on (D2); a refusal keeps the switch and says so; success
    /// takes Core's value and closes the prompt; Cancel and a lock close it.
    #[test]
    fn the_switch_prompt_follows_core() {
        let t0 = Instant::now();
        let mut v = SettingsSecurityVm::new();
        assert!(!v.ask_again_toggled(), "inert until Core's value is known");
        v.apply_status(&unlocked(true, true));
        assert!(v.ask_known() && v.ask_again());

        assert!(v.ask_again_toggled());
        assert!(v.ask_prompt_open() && v.ask_code_shown());
        assert_eq!(v.ask_confirm_text(), "Turn off");
        assert!(!v.ask_again_toggled(), "one prompt at a time");

        assert_eq!(v.begin_set_ask_again(""), None);
        assert_eq!(v.ask_error(), "Enter your password first");
        assert_eq!(v.begin_set_ask_again("pw-typed-here"), Some(false));
        assert!(v.ask_in_flight());
        v.apply_set_ask_again_at(Err(CoreError::WrongPassword), t0);
        assert!(v.ask_again(), "a refusal keeps the switch");
        assert_eq!(v.ask_error(), "Wrong password");
        assert_eq!(v.ask_note(), ASK_NOT_CHANGED);
        assert!(v.take_clear_ask_fields());

        assert_eq!(v.begin_set_ask_again("pw-typed-here"), Some(false));
        assert_eq!(v.ask_note(), "", "a new try clears the note");
        v.apply_set_ask_again_at(Err(CoreError::ClockOff), t0);
        assert_eq!(v.ask_code_error(), "Check this computer's date and time.");
        assert_eq!(v.ask_error(), "");

        assert_eq!(v.begin_set_ask_again("pw-typed-here"), Some(false));
        v.apply_set_ask_again_at(Ok(unlocked(false, true)), t0);
        assert!(!v.ask_again() && !v.ask_prompt_open());
        assert!(v.take_clear_ask_fields());

        // Back on: the password alone (D2).
        assert!(v.ask_again_toggled());
        assert_eq!(v.ask_confirm_text(), "Turn on");
        assert!(!v.ask_code_shown());
        v.cancel_ask_prompt();
        assert!(!v.ask_prompt_open());
        assert!(v.take_clear_ask_fields());

        // A lock closes it, also with a call in flight; the late refusal
        // shows nothing.
        assert!(v.ask_again_toggled());
        assert_eq!(v.begin_set_ask_again("pw-typed-here"), Some(true));
        v.on_lock();
        assert!(!v.ask_prompt_open());
        v.apply_set_ask_again_at(Err(CoreError::WrongPassword), t0);
        assert_eq!(v.ask_error(), "");
        assert_eq!(v.ask_note(), "");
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
            assert!(!ask_again_error_message(&e).contains("secret-pw-xyz"));
            assert!(!turn_off_error_message(&e).contains("secret-pw-xyz"));
            assert_eq!(code_error_message(&e), None, "not a two-step answer");
        }
    }

    // ── P6-V21: Turn off and the reset line ──────────────────────────────

    #[test]
    fn turn_off_needs_two_step_on_a_password_and_a_code() {
        let t0 = Instant::now();
        let mut v = SettingsSecurityVm::new();
        assert!(!v.open_turn_off(), "not before Core's status");
        v.apply_status(&unlocked(true, false));
        assert!(!v.open_turn_off(), "two-step is off: nothing to turn off");
        v.apply_status(&unlocked(true, true));
        assert!(v.open_turn_off());
        assert!(!v.begin_turn_off("", true));
        assert_eq!(v.off_error(), "Enter your password first");
        assert!(!v.begin_turn_off("pw", false));
        assert_eq!(
            v.off_code_error(),
            "Enter the code from your authenticator app."
        );
        assert!(v.begin_turn_off("pw", true));
        assert!(!v.begin_turn_off("pw", true), "one call at a time");
        // A wrong code keeps it on, the prompt open, with its line + note.
        v.apply_turn_off_at(Err(CoreError::SecondFactorWrong), t0);
        assert!(v.second_factor() && v.off_prompt_open());
        assert_eq!(v.off_code_error(), "That code is not right. Try again.");
        assert_eq!(v.off_note(), TWO_STEP_STILL_ON);
        assert!(v.take_clear_off_fields(), "the boxes empty after a refusal");
        // Core's wait counts down on the prompt and disables it.
        assert!(v.begin_turn_off("pw", true));
        v.apply_turn_off_at(Err(CoreError::SecondFactorWait { seconds: 2 }), t0);
        assert!(v.off_waiting());
        assert!(!v.begin_turn_off("pw", true), "no call during the wait");
        assert!(v.tick(t0 + Duration::from_secs(2)));
        assert!(!v.off_waiting());
        // Success: off, the prompt closes, the boxes empty.
        assert!(v.begin_turn_off("pw", true));
        v.apply_turn_off_at(Ok(unlocked(true, false)), t0);
        assert!(!v.second_factor() && !v.off_prompt_open());
        assert!(v.take_clear_off_fields());
        assert_eq!(v.two_step_state_text(), "2FA is off.");
    }

    /// P6-X22 (a2 GPT F3 = a2 Gemini F2): words that show fold the Turn off
    /// prompt away like the switch's prompt (closed, boxes empty); a Turn off
    /// call already running is left to its own answer.
    #[test]
    fn shown_words_close_the_turn_off_prompt() {
        let t0 = Instant::now();
        let mut v = SettingsSecurityVm::new();
        v.apply_status(&unlocked(true, true));
        assert!(v.open_turn_off());
        assert!(!v.begin_turn_off("pw", false), "a refusal: a line to clear");
        let _ = v.take_clear_off_fields();
        assert!(v.begin_show_words("pw-typed-here"));
        v.apply_show_words_at(Ok(Zeroizing::new(vec!["abandon".to_owned()])), t0);
        assert!(v.has_words());
        assert!(!v.off_prompt_open(), "the prompt folds away");
        assert_eq!(v.off_code_error(), "", "its line goes with it");
        assert!(v.take_clear_off_fields(), "its boxes empty");

        let mut v = SettingsSecurityVm::new();
        v.apply_status(&unlocked(true, true));
        assert!(v.open_turn_off());
        assert!(v.begin_turn_off("pw", true));
        assert!(v.begin_show_words("pw-typed-here"));
        v.apply_show_words_at(Ok(Zeroizing::new(vec!["abandon".to_owned()])), t0);
        assert!(
            v.off_prompt_open() && v.off_in_flight(),
            "a running Turn off keeps its prompt until Core answers"
        );
    }

    /// P6-X22 (a2 GPT F5 = a2 Gemini F3): Core asked for a code on every
    /// form (a line, a wait, the switch's box); once two-step turns off no
    /// box, line or wait is left, and the buttons work again.
    #[test]
    fn turning_two_step_off_resets_every_code_box() {
        let t0 = Instant::now();
        let mut v = SettingsSecurityVm::new();
        v.apply_status(&unlocked(true, true));
        assert!(v.begin_show_words("pw-typed-here"));
        v.apply_show_words_at(Err(CoreError::SecondFactorRequired), t0);
        assert!(v.begin_change_password("old-pw", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        assert!(!v.apply_change_password_at(Err(CoreError::SecondFactorWait { seconds: 30 }), t0));
        assert!(v.ask_again_toggled());
        assert_eq!(v.begin_set_ask_again("pw"), Some(false));
        v.apply_set_ask_again_at(Err(CoreError::SecondFactorWrong), t0);
        assert!(v.words_code_shown() && v.change_waiting() && v.ask_code_shown());
        assert_ne!(v.words_code_error(), "");
        assert_ne!(v.ask_code_error(), "");

        assert!(v.open_turn_off());
        assert!(v.begin_turn_off("pw", true));
        v.apply_turn_off_at(Ok(unlocked(true, false)), t0);
        assert!(!v.second_factor());
        assert!(
            !v.words_code_shown() && !v.change_code_shown() && !v.ask_code_shown(),
            "no code box is left"
        );
        assert_eq!(v.words_code_error(), "");
        assert_eq!(v.change_code_error(), "");
        assert_eq!(v.ask_code_error(), "");
        assert!(
            !v.words_waiting() && !v.change_waiting() && !v.ask_waiting(),
            "no wait is left"
        );
        assert!(v.take_clear_code_fields(), "what was typed in them empties");
        assert!(!v.take_clear_code_fields(), "once");
        assert!(v.begin_change_password("old-pw", "Cp2!xNv7#qLm", "Cp2!xNv7#qLm"));
        // A status that only repeats "off" clears nothing more.
        v.apply_status(&unlocked(true, false));
        assert!(!v.take_clear_code_fields());
    }

    #[test]
    fn the_lock_closes_the_turn_off_prompt() {
        let mut v = SettingsSecurityVm::new();
        v.apply_status(&unlocked(true, true));
        assert!(v.open_turn_off());
        v.on_lock();
        assert!(!v.off_prompt_open());
        assert!(v.take_clear_off_fields());
        v.cancel_turn_off();
        assert!(
            v.take_clear_off_fields(),
            "Keep it on empties the boxes too"
        );
    }

    #[test]
    fn the_reset_line_names_the_way_and_the_date() {
        let mut v = SettingsSecurityVm::new();
        let mut st = unlocked(true, false);
        // 2026-11-24 00:00:00 UTC.
        st.second_factor_reset = Some((1_795_478_400, ResetKind::Code));
        v.apply_status(&st);
        // P6-V30d: the date is the local day — pinned through the seam (UTC
        // here; still the 23rd in New York), never the machine's zone.
        assert_eq!(
            reset_note_in(1_795_478_400, ResetKind::Code, &TimeZone::UTC),
            "2FA was turned off with the reset code on Nov 24, 2026"
        );
        let new_york = crate::vm::format::zone_by_id("America/New_York").expect("tzdb");
        assert_eq!(
            reset_note_in(1_795_478_400, ResetKind::Code, &new_york),
            "2FA was turned off with the reset code on Nov 23, 2026"
        );
        assert_eq!(
            v.two_step_reset_note(),
            reset_note(1_795_478_400, ResetKind::Code)
        );
        st.second_factor_reset = Some((1_795_478_400, ResetKind::Words));
        v.apply_status(&st);
        assert!(
            v.two_step_reset_note()
                .contains("with the recovery words on")
        );
        // Two-step on again: no line (Core drops the record then too).
        st.second_factor = true;
        v.apply_status(&st);
        assert_eq!(v.two_step_reset_note(), "");
    }
}
