//! Two-step unlock (2FA) in the GUI (P6-V21, finding 066 cards 6-7, lock-2fa
//! spec §5 V21 and decisions D4/D5): the setup page, the "Lost your
//! authenticator?" reset form and the nudge after onboarding. Core already
//! has every call (P6-V17b); this module only drives them.
//!
//! - **Setup page** (`ui/screens/second-factor-setup.slint`, route
//!   [`Screen::SecondFactorSetup`]): entering it calls
//!   `Core::begin_second_factor_setup` (the QR is drawn on the command
//!   thread, like Receive's); Turn on calls `confirm_second_factor_setup`
//!   with the password and the code (D4: the password is asked once, at the
//!   end of the one page). The page closes after [`SETUP_LIMIT`]. Leaving it
//!   (Back, Escape, Cancel, the top strip), the timeout and any lock call
//!   `cancel_second_factor_setup` and empty every global it holds: the QR
//!   image, the setup key, the reset code, the code and the password. While
//!   it shows, the window is excluded from screen capture
//!   (`set_content_protected`, which only has an effect on Windows and
//!   macOS).
//! - **Reset form** (`ui/screens/lock-reset.slint`, route
//!   [`Screen::LockReset`] over the lock screen): the recovery words (+ the
//!   optional passphrase) or the reset code, by Core's `reset_kind`, and the
//!   password. Any failure is [`RESET_FAILED`]; Core's wait counts down. A
//!   success does NOT unlock (D5): back to the lock screen, which then asks
//!   only the password and says [`LOCK_LINE`].
//! - **Nudge**: after Create (words verified), Restore or Import, Home shows
//!   one card once; "Later" leaves one Home line with a dismiss control.
//!   The answer is `gui.toml`'s `two_step_nudge` (written by
//!   [`GuiConfig::save_two_step_nudge`] alone). A wallet with two-step on
//!   shows neither.
//!
//! Secrets (rule 8): the key and the reset code arrive as `Zeroizing`
//! strings and are copied into the Slint globals only (the one display
//! surface; Slint strings are freed, not zeroized — docs/THREAT-MODEL.md);
//! the QR pixel buffer is freed, not zeroized. Codes, passwords and words
//! are user input in the globals, read once at the press into
//! `SecretString`s. Nothing here is printed: [`SfResult`]'s `Debug` redacts.

use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use rl_core::api::{CoreError, LockStatus, ResetKind, SecretString};
use rl_core::password_reset::PasswordResetError;
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString};
use zeroize::Zeroizing;

use super::onboarding_restore::word_error_text;
use super::password_checklist::{self, PasswordChecklist};
use super::router::Screen;
use super::settings_security::code_error_message;
use super::{AppVm, Toast, ToastKind, VmResult, flatten_result, with_vm};
use crate::config::{GuiConfig, TwoStepNudge};
use crate::{
    App, LockReset as LockResetGlobal, SecondFactor as SecondFactorGlobal,
    Security as SecurityGlobal,
};

/// The setup page closes this long after it opened (Core holds the pending
/// secret for the same five minutes).
pub const SETUP_LIMIT: Duration = Duration::from_secs(5 * 60);

/// P6-X22 (a2 Fable F2): the reset form closes (every box empty, back to
/// the lock screen) after this long without input. The idle timer does not
/// run on a locked wallet, and the form holds the recovery words in a
/// plain box.
pub const RESET_IDLE_LIMIT: Duration = Duration::from_secs(5 * 60);

/// The reset form's one failure sentence (Core never says which input was
/// wrong).
pub const RESET_FAILED: &str = "That did not match this wallet.";

/// The lock screen's line after a reset (D5: it asks only the password).
pub const LOCK_LINE: &str = "Two-Factor Authentication (2FA) is off. Unlock with your password.";

/// The lock screen's line after the recovery words set a new password
/// (P6-X140), and the same when two-step unlock went off with it.
pub const NEW_PASSWORD_LINE: &str = "Your new password is set. Unlock with it.";
/// See [`NEW_PASSWORD_LINE`].
pub const NEW_PASSWORD_2FA_LINE: &str = "Your new password is set and Two-Factor Authentication (2FA) is off. Unlock with the new password.";

/// The forgotten-password form: words of another wallet (P6-X140).
pub const NOT_THIS_WALLET: &str =
    "These words do not belong to this wallet. If it has a passphrase, enter that too.";

/// The forgotten-password form: a wallet the words cannot bring back whole
/// (the same sentence the form shows instead of its boxes).
pub const RESET_NOT_POSSIBLE: &str = "This wallet holds imported private keys. Recovery words can't bring those back, so its password can't be reset. The user guide says how to get your coins back from the private key, the dump file or a backup file.";

/// The forgotten-password form: any other refusal. Nothing was changed.
pub const RESET_PROBLEM: &str = "The password was not changed. Try again.";

/// The toast after Turn on succeeds.
pub const TURNED_ON: &str =
    "Two-Factor Authentication (2FA) is on. Every unlock now asks for a code.";

/// The toast after the setup page timed out.
pub const TIMED_OUT: &str = "The Two-Factor Authentication (2FA) setup closed after 5 minutes. \
     Start it again in Settings, Security.";

/// The setup page's line when Core could not start the setup.
pub const BEGIN_FAILED: &str = "The setup could not start. Go back and try again.";

/// The setup page's line for a refusal that belongs to neither box (the
/// pending setup expired or is gone).
pub const NOT_TURNED_ON: &str = "2FA was not turned on. Go back and start the setup again.";

/// An empty password box.
const PASSWORD_EMPTY: &str = "Enter your password first";

/// Turn on pressed before the reset-code switch (the button is disabled
/// then; the VM refuses too).
const SAVE_FIRST: &str = "Save the reset code, then switch on \"I have saved this\".";

/// The reset form's validation lines (no call, no strike).
pub const WORDS_EMPTY: &str = "Enter your recovery words.";
const CODE_EMPTY: &str = "Enter the reset code.";

/// "1 second" / "N seconds" (V19a's wording).
fn seconds_words(n: u64) -> String {
    if n == 1 {
        crate::i18n::tr("1 second").into_owned()
    } else {
        let count = n.to_string();
        crate::i18n::tr_args("{} seconds", &[&count])
    }
}

/// The typed recovery words as Core takes them: one space between words,
/// lower case (BIP39 English). P6-X22 (a5 GPT-1 F8): built straight into
/// one zeroizing buffer of the exact size — no plain per-word `String`s,
/// no joined copy, and no reallocation that would leave an old buffer
/// behind.
fn normalize_reset_words(typed: &str) -> SecretString {
    let lower = |w: &str| -> usize {
        w.chars()
            .flat_map(char::to_lowercase)
            .map(char::len_utf8)
            .sum()
    };
    let words = || typed.split_whitespace();
    let len = words().map(lower).sum::<usize>() + words().count().saturating_sub(1);
    let mut out: SecretString = Zeroizing::new(String::with_capacity(len));
    for (i, w) in words().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.extend(w.chars().flat_map(char::to_lowercase));
    }
    out
}

/// Seconds left until `until` at `now`, rounded up.
fn secs_left(until: Instant, now: Instant) -> u64 {
    let left = until.saturating_duration_since(now);
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

/// What Core handed the setup page (built on the command thread).
pub struct SetupReady {
    /// The setup key, groups of four.
    pub setup_key: Zeroizing<String>,
    /// The one reset code (an imported-keys wallet only).
    pub reset_code: Option<Zeroizing<String>>,
    /// The QR of the `otpauth://` text (`None` if it could not be drawn —
    /// the key still works).
    pub qr: Option<SharedPixelBuffer<Rgba8Pixel>>,
}

/// The Core answers this module waits for ([`VmResult::SecondFactor`]).
pub enum SfResult {
    /// `begin_second_factor_setup` for the page opened as `generation`.
    Begin {
        generation: u64,
        res: Result<SetupReady, CoreError>,
    },
    /// `confirm_second_factor_setup` for the page opened as `generation`.
    Confirm {
        generation: u64,
        res: Result<LockStatus, CoreError>,
    },
    /// `disable_second_factor` (the Security page's Turn off).
    Disable(Result<LockStatus, CoreError>),
    /// `reset_second_factor_with_words` / `_with_code`.
    Reset(Result<(), CoreError>),
    /// `reset_password_with_words` (P6-X140).
    PasswordReset(Result<(), PasswordResetError>),
}

impl fmt::Debug for SfResult {
    /// Never the setup key, the reset code or the QR (rule 8).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Begin { res: Ok(_), .. } => f.write_str("Begin(Ok(redacted))"),
            Self::Begin { res: Err(e), .. } => {
                f.debug_tuple("Begin").field(&Err::<(), _>(e)).finish()
            }
            Self::Confirm { res, .. } => write!(f, "Confirm({res:?})"),
            Self::Disable(res) => write!(f, "Disable({res:?})"),
            Self::Reset(res) => write!(f, "Reset({res:?})"),
            Self::PasswordReset(res) => write!(f, "PasswordReset({res:?})"),
        }
    }
}

/// How a `confirm_second_factor_setup` answer lands.
#[derive(Debug)]
pub enum ConfirmOutcome {
    /// Two-step unlock is on (also when the page was already left: Core
    /// turned it on regardless).
    On(LockStatus),
    /// Refused: the page shows the line.
    Refused,
    /// A refusal for a page that is no longer open: nothing to show.
    Stale,
}

/// The setup page's state. It holds no secret: the key, the reset code
/// and the QR go straight into the global; the code and password are user
/// input there.
#[derive(Debug, Default)]
pub struct SetupVm {
    /// Bumped on every open and close: an answer for an older page is
    /// dropped.
    generation: u64,
    /// While open: when the page closes ([`SETUP_LIMIT`] after it opened).
    deadline: Option<Instant>,
    /// Core handed the setup over.
    ready: bool,
    /// An imported-keys wallet (the reset code shows).
    has_reset_code: bool,
    begin_error: String,
    in_flight: bool,
    password_error: String,
    code_error: String,
    note: String,
    /// Core's code wait runs on the code box.
    waiting: bool,
    wait_until: Option<Instant>,
    wait_secs: u64,
}

impl SetupVm {
    /// The page is open (between [`Self::open_at`] and [`Self::close`]).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.deadline.is_some()
    }

    /// Core handed the setup over (the QR and the boxes show).
    #[must_use]
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// An imported-keys wallet: the reset code and its switch show.
    #[must_use]
    pub fn has_reset_code(&self) -> bool {
        self.has_reset_code
    }

    /// A confirm call is in flight.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// The current page's generation (the begin/confirm answers carry it).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Open the page at `now`: a fresh state, the 5-minute deadline, and a
    /// new generation (returned) for the begin call.
    pub fn open_at(&mut self, now: Instant) -> u64 {
        let generation = self.generation.wrapping_add(1);
        *self = Self {
            generation,
            deadline: Some(now + SETUP_LIMIT),
            ..Self::default()
        };
        generation
    }

    /// Close the page: everything resets and any answer still on its way
    /// is dropped (a success still turns two-step on — see
    /// [`ConfirmOutcome::On`]).
    pub fn close(&mut self) {
        let generation = self.generation.wrapping_add(1);
        *self = Self {
            generation,
            ..Self::default()
        };
    }

    /// The deadline has passed at `now`.
    #[must_use]
    pub fn due(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|d| now >= d)
    }

    /// The begin answer for `generation` (`Ok(has_reset_code)`): the page
    /// shows the setup, or the begin line. Returns whether it applied.
    pub fn apply_begin(&mut self, generation: u64, res: Result<bool, CoreError>) -> bool {
        if generation != self.generation || !self.is_open() {
            return false;
        }
        match res {
            Ok(has_reset_code) => {
                self.ready = true;
                self.has_reset_code = has_reset_code;
            }
            Err(_) => self.begin_error = crate::i18n::tr(BEGIN_FAILED).into_owned(),
        }
        true
    }

    /// Turn on was pressed: whether to fire the confirm call. Not before
    /// the setup is ready, during a call or Core's wait, without the
    /// reset-code switch, or with an empty box (that box shows its line).
    #[must_use]
    pub fn begin_confirm(&mut self, code_typed: bool, password_typed: bool, saved: bool) -> bool {
        if !self.ready || self.in_flight || self.waiting() {
            return false;
        }
        self.password_error.clear();
        self.code_error.clear();
        self.note.clear();
        if self.has_reset_code && !saved {
            self.note = crate::i18n::tr(SAVE_FIRST).into_owned();
            return false;
        }
        if !code_typed {
            self.code_error = CoreError::SecondFactorRequired.to_string();
            return false;
        }
        if !password_typed {
            self.password_error = crate::i18n::tr(PASSWORD_EMPTY).into_owned();
            return false;
        }
        self.in_flight = true;
        true
    }

    /// The confirm answer for `generation` at `now`. V19a's texts: a wrong
    /// password on the password box, a code answer (wrong, the clock, the
    /// wait countdown) on the code box, anything else as the page's note.
    pub fn apply_confirm_at(
        &mut self,
        generation: u64,
        res: Result<LockStatus, CoreError>,
        now: Instant,
    ) -> ConfirmOutcome {
        let current = generation == self.generation && self.is_open();
        if current {
            self.in_flight = false;
        }
        let e = match res {
            Ok(st) => return ConfirmOutcome::On(st),
            Err(e) => e,
        };
        if !current {
            return ConfirmOutcome::Stale;
        }
        match &e {
            CoreError::WrongPassword => {
                self.password_error = crate::i18n::tr("Wrong password").into_owned()
            }
            CoreError::SecondFactorWait { seconds } if *seconds > 0 => {
                self.waiting = true;
                self.wait_until = Some(now + Duration::from_secs(*seconds));
                self.wait_secs = *seconds;
            }
            _ => match code_error_message(&e) {
                Some(line) => self.code_error = line,
                None => self.note = crate::i18n::tr(NOT_TURNED_ON).into_owned(),
            },
        }
        ConfirmOutcome::Refused
    }

    /// Core's wait runs (Turn on is disabled).
    #[must_use]
    pub fn waiting(&self) -> bool {
        self.waiting && self.wait_secs > 0
    }

    /// The code box's line: the countdown while the wait runs.
    #[must_use]
    pub fn code_error(&self) -> String {
        if self.waiting() {
            crate::i18n::tr_args(
                "Wait {}, then enter a new code.",
                &[&seconds_words(self.wait_secs)],
            )
        } else {
            self.code_error.clone()
        }
    }

    /// The password box's line.
    #[must_use]
    pub fn password_error(&self) -> &str {
        &self.password_error
    }

    /// The page's note (a refusal for neither box).
    #[must_use]
    pub fn note(&self) -> &str {
        &self.note
    }

    /// The begin line ("" = none).
    #[must_use]
    pub fn begin_error(&self) -> &str {
        &self.begin_error
    }

    /// One clock tick: the wait recounts; at zero Turn on works again.
    /// Returns whether anything shown changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let Some(until) = self.wait_until else {
            return false;
        };
        let secs = secs_left(until, now);
        if secs == 0 {
            self.wait_until = None;
            self.waiting = false;
        }
        let changed = secs != self.wait_secs;
        self.wait_secs = secs;
        changed
    }
}

/// The reset form's state (its boxes are user input in the global).
#[derive(Debug, Default)]
pub struct ResetVm {
    in_flight: bool,
    error: String,
    wait_until: Option<Instant>,
    wait_secs: u64,
}

impl ResetVm {
    /// A reset call is in flight.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// Core's wait runs (the button is disabled).
    #[must_use]
    pub fn waiting(&self) -> bool {
        self.wait_secs > 0
    }

    /// The form's line: the countdown while the wait runs, else the one
    /// failure sentence or a validation line.
    #[must_use]
    pub fn error(&self) -> String {
        if self.waiting() {
            let left = seconds_words(self.wait_secs);
            crate::i18n::tr_args("Wait {}, then try again.", &[&left])
        } else {
            self.error.clone()
        }
    }

    /// The reset button fired: whether to call Core. Not during a call or
    /// the wait; an empty box shows its line (no call, so no strike).
    #[must_use]
    pub fn begin(&mut self, kind: ResetKind, secret_typed: bool, password_typed: bool) -> bool {
        if self.in_flight || self.waiting() {
            return false;
        }
        self.error.clear();
        if !secret_typed {
            self.error = match kind {
                ResetKind::Words => crate::i18n::tr(WORDS_EMPTY).into_owned(),
                ResetKind::Code => crate::i18n::tr(CODE_EMPTY).into_owned(),
            };
            return false;
        }
        if !password_typed {
            self.error = crate::i18n::tr(PASSWORD_EMPTY).into_owned();
            return false;
        }
        self.in_flight = true;
        true
    }

    /// The reset answer at `now`: `true` on success. Core's wait counts
    /// down; every other failure is [`RESET_FAILED`].
    pub fn apply_at(&mut self, res: &Result<(), CoreError>, now: Instant) -> bool {
        self.in_flight = false;
        match res {
            Ok(()) => {
                self.clear();
                true
            }
            Err(CoreError::SecondFactorWait { seconds }) if *seconds > 0 => {
                self.error.clear();
                self.wait_until = Some(now + Duration::from_secs(*seconds));
                self.wait_secs = *seconds;
                false
            }
            Err(_) => {
                self.error = crate::i18n::tr(RESET_FAILED).into_owned();
                false
            }
        }
    }

    /// P6-X140: "Set new password" fired: whether to call Core. A missing or
    /// refused box shows its line.
    #[must_use]
    pub fn begin_password(&mut self, words_typed: bool, new: &str, repeat: &str) -> bool {
        if self.in_flight {
            return false;
        }
        self.error.clear();
        if !words_typed {
            self.error = crate::i18n::tr(WORDS_EMPTY).into_owned();
        } else if let Some(problem) = password_checklist::problem_message(new, "") {
            self.error = problem;
        } else if new != repeat {
            self.error = crate::i18n::tr("The passwords don't match").into_owned();
        }
        self.in_flight = self.error.is_empty();
        self.in_flight
    }

    /// The answer: `true` when the new password is set.
    pub fn apply_password(&mut self, res: &Result<(), PasswordResetError>) -> bool {
        self.in_flight = false;
        let Err(e) = res else {
            self.error.clear();
            return true;
        };
        self.error = match e {
            PasswordResetError::Words(e) => word_error_text(e),
            PasswordResetError::NotThisWallet => crate::i18n::tr(NOT_THIS_WALLET).into_owned(),
            PasswordResetError::NotPossible => crate::i18n::tr(RESET_NOT_POSSIBLE).into_owned(),
            // The name rule is Core's alone: the app does not know the
            // wallet's name while it is locked.
            PasswordResetError::Core(CoreError::WeakPassword(_)) => {
                crate::i18n::tr(password_checklist::TOO_COMMON).into_owned()
            }
            PasswordResetError::Core(CoreError::Io(_)) => {
                crate::i18n::tr(crate::vm::messages::FILE_PROBLEM).into_owned()
            }
            PasswordResetError::Core(_) => crate::i18n::tr(RESET_PROBLEM).into_owned(),
        };
        false
    }

    /// The form closed: its line goes (a running wait stays — Core keeps
    /// it on disk anyway).
    pub fn clear(&mut self) {
        self.error.clear();
    }

    /// One clock tick: the wait recounts. Returns whether it changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let Some(until) = self.wait_until else {
            return false;
        };
        let secs = secs_left(until, now);
        if secs == 0 {
            self.wait_until = None;
        }
        let changed = secs != self.wait_secs;
        self.wait_secs = secs;
        changed
    }
}

/// The lock screen's line after a reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LockLine {
    #[default]
    None,
    /// Two-step unlock was turned off.
    TwoStepOff,
    /// The words set a new password (P6-X140).
    NewPassword { two_step_off: bool },
}

/// Everything P6-V21 keeps in the app VM.
#[derive(Debug, Default)]
pub struct SecondFactorVm {
    pub(super) setup: SetupVm,
    pub(super) reset: ResetVm,
    /// `gui.toml`'s answer to the nudge.
    nudge: TwoStepNudge,
    /// Where `gui.toml` lives (`None` until the config is applied).
    data_dir: Option<PathBuf>,
    /// The nudge card is due on Home (armed by an onboarding end, this run
    /// only).
    card: bool,
    /// Core says two-step unlock is on (its last unlocked status).
    two_step_on: Option<bool>,
    /// Core's hint: which reset form applies.
    reset_kind: Option<ResetKind>,
    /// After a reset: what the lock screen says.
    lock_line: LockLine,
    /// P6-X140: the form on screen is the forgotten-password one.
    forgot: bool,
    /// P6-X140: Core's last word: the words can set a new password.
    password_possible: Option<bool>,
    /// P6-X140: the form opened for a wallet whose words cannot do it.
    forgot_blocked: bool,
    /// P6-X140: the checklist under the new password.
    new_password_checks: PasswordChecklist,
    /// What the window was last asked: excluded from screen capture.
    content_protected: bool,
    /// P6-X22 (a5 whole-Gemini F4): Turn on succeeded while the lock screen
    /// was up; its toast waits for the unlock.
    turned_on_while_locked: bool,
}

impl SecondFactorVm {
    /// The setup page's state.
    #[must_use]
    pub fn setup(&self) -> &SetupVm {
        &self.setup
    }

    /// The reset form's state.
    #[must_use]
    pub fn reset(&self) -> &ResetVm {
        &self.reset
    }

    /// The nudge's saved answer.
    #[must_use]
    pub fn nudge(&self) -> TwoStepNudge {
        self.nudge
    }

    /// Core's last unlocked word on two-step unlock (`None` = not asked).
    #[must_use]
    pub fn two_step_on(&self) -> Option<bool> {
        self.two_step_on
    }

    /// The reset form Core's hint picks.
    #[must_use]
    pub fn reset_kind(&self) -> ResetKind {
        self.reset_kind.unwrap_or(ResetKind::Words)
    }

    /// The window was last asked to be excluded from screen capture (the
    /// setup page shows).
    #[must_use]
    pub fn content_protected(&self) -> bool {
        self.content_protected
    }

    /// Home shows the nudge card: armed by an onboarding end, unanswered,
    /// and Core said two-step unlock is off (never before Core's answer, so
    /// a wallet with two-step on never shows it, not even for a frame).
    #[must_use]
    pub fn card_shown(&self) -> bool {
        self.card && self.two_step_on == Some(false)
    }

    /// Home shows the line "Later" left: Core said two-step is off.
    #[must_use]
    pub fn home_line_shown(&self) -> bool {
        !self.card_shown() && self.nudge == TwoStepNudge::Later && self.two_step_on == Some(false)
    }

    /// The lock screen's line after a reset.
    #[must_use]
    pub fn lock_line(&self) -> bool {
        self.lock_line != LockLine::None
    }

    /// The form on screen is the forgotten-password one (P6-X140).
    #[must_use]
    pub fn forgot(&self) -> bool {
        self.forgot
    }

    /// P6-X140: Core's last word on whether the words can set a new
    /// password (`None`: no status yet).
    #[must_use]
    pub fn password_possible(&self) -> Option<bool> {
        self.password_possible
    }

    /// P6-X140: the lock screen's line is good news.
    #[must_use]
    pub fn lock_line_good(&self) -> bool {
        matches!(self.lock_line, LockLine::NewPassword { .. })
    }

    /// A `lock_status` landed: the reset form's kind always, the two-step
    /// state from an unlocked one.
    pub fn note_status(&mut self, st: &LockStatus) {
        if !st.exists {
            return;
        }
        self.reset_kind = Some(st.reset_kind);
        self.password_possible = Some(st.words_reset_password);
        if st.unlocked {
            self.two_step_on = Some(st.second_factor);
        }
    }

    /// Save `nudge` to `gui.toml` (only that key). A failed write keeps the
    /// answer for this run.
    fn save_nudge(&mut self, nudge: TwoStepNudge) {
        self.nudge = nudge;
        if let Some(dir) = &self.data_dir {
            let mut cfg = GuiConfig::defaults(dir.clone());
            cfg.two_step_nudge = nudge;
            let _ = cfg.save_two_step_nudge();
        }
    }
}

impl AppVm {
    /// P6-V21: the two-step state (tests and shots).
    #[must_use]
    pub fn second_factor(&self) -> &SecondFactorVm {
        &self.second_factor
    }

    /// The loaded `gui.toml` (from [`AppVm::apply_gui_config`]).
    pub(super) fn second_factor_apply_gui_config(&mut self, cfg: &GuiConfig) {
        self.second_factor.nudge = cfg.two_step_nudge;
        self.second_factor.data_dir = Some(cfg.data_dir.clone());
        if self.route() == Screen::Home {
            self.two_step_on_home();
        }
        self.sync_second_factor();
    }

    /// Ask the window to be excluded from screen capture (or not). The
    /// winit accessor is `None` under other backends (the headless tests),
    /// where only the VM's mirror changes.
    fn set_content_protected(&mut self, on: bool) {
        use slint::winit_030::WinitWindowAccessor;
        self.second_factor.content_protected = on;
        let _ = self
            .app
            .window()
            .with_winit_window(|w| w.set_content_protected(on));
    }

    // ── The setup page ───────────────────────────────────────────────────

    /// Entering the setup page: a fresh page, the capture exclusion on, and
    /// `Core::begin_second_factor_setup` (the QR drawn on the command
    /// thread). Without a handle the page stays on its loading line.
    pub(super) fn enter_second_factor_setup(&mut self) {
        let generation = self.second_factor.setup.open_at(Instant::now());
        self.clear_setup_globals();
        self.set_content_protected(true);
        self.sync_second_factor();
        let Some(h) = &self.handle else { return };
        let h = h.clone();
        let tx = self.results_tx.clone();
        h.call(
            |core, rt| {
                rt.block_on(core.begin_second_factor_setup()).map(|s| {
                    let qr = crate::qr::qr_to_pixels(s.otpauth_uri.as_str()).ok();
                    SetupReady {
                        setup_key: s.setup_key,
                        reset_code: s.reset_code,
                        qr,
                    }
                })
            },
            move |res| {
                let _ = tx.send(VmResult::SecondFactor(SfResult::Begin {
                    generation,
                    res: flatten_result(res),
                }));
            },
        );
    }

    /// Every global the setup page holds, emptied: the QR image, the key,
    /// the reset code, the switch, the code and the password.
    fn clear_setup_globals(&mut self) {
        let g = self.app.global::<SecondFactorGlobal>();
        g.set_qr(Image::default());
        g.set_setup_key(SharedString::new());
        g.set_reset_code(SharedString::new());
        g.set_saved(false);
        g.set_code(SharedString::new());
        g.set_password(SharedString::new());
    }

    /// The setup page is left (any route change away from it), timed out
    /// or covered by a lock: Core drops the pending setup, every global
    /// empties and the capture exclusion ends. Safe to call twice.
    pub(super) fn close_second_factor_setup(&mut self) {
        if self.second_factor.setup.is_open()
            && let Some(h) = &self.handle
        {
            h.call(
                |core, rt| rt.block_on(core.cancel_second_factor_setup()),
                |_res| {},
            );
        }
        self.second_factor.setup.close();
        self.clear_setup_globals();
        if self.second_factor.content_protected {
            self.set_content_protected(false);
        }
        self.sync_second_factor();
    }

    /// Leave the setup page the way Back does (the route change closes it).
    fn leave_setup_page(&mut self) {
        if self.router.current() == Screen::SecondFactorSetup {
            if self.router.can_go_back() {
                let _ = self.router.go_back();
            } else {
                self.router.reset_root(Screen::Home);
                self.enter_home();
            }
        }
        self.close_second_factor_setup();
        self.sync_all();
    }

    /// The setup page's Cancel. P6-X22 (a5 GPT-1 F6): not while the Turn on
    /// call runs — Core may still turn two-step on, which Cancel cannot
    /// undo (the button is disabled then too). Back, Escape and the top
    /// strip still leave; Core's answer then lands as usual (on: the toast
    /// and the Security page say so).
    pub fn second_factor_cancel(&mut self) {
        self.note_activity();
        if self.second_factor.setup.in_flight() {
            self.sync_second_factor();
            return;
        }
        self.leave_setup_page();
    }

    /// Turn on: the code and the password are read once into
    /// `SecretString`s and `Core::confirm_second_factor_setup` is fired. The
    /// two boxes empty once the call is taken.
    pub fn second_factor_turn_on(&mut self) {
        self.note_activity();
        let (code, password, saved) = {
            let g = self.app.global::<SecondFactorGlobal>();
            let code: SecretString = Zeroizing::new(g.get_code().to_string());
            let password: SecretString = Zeroizing::new(g.get_password().to_string());
            (code, password, g.get_saved())
        };
        if !self.second_factor.setup.begin_confirm(
            !code.trim().is_empty(),
            !password.is_empty(),
            saved,
        ) {
            self.sync_second_factor();
            return;
        }
        let generation = self.second_factor.setup.generation();
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| rt.block_on(core.confirm_second_factor_setup(password, code)),
                    move |res| {
                        let _ = tx.send(VmResult::SecondFactor(SfResult::Confirm {
                            generation,
                            res: flatten_result(res),
                        }));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::SecondFactor(SfResult::Confirm {
                    generation,
                    res: Err(CoreError::NotStarted),
                }));
            }
        }
        let g = self.app.global::<SecondFactorGlobal>();
        g.set_code(SharedString::new());
        g.set_password(SharedString::new());
        self.sync_second_factor();
    }

    /// The clock seam (the app's 200 ms tick; tests pass their own `now`):
    /// the setup page closes at its deadline, and the setup page's and the
    /// reset form's waits count down. The wall clock is read here; tests that
    /// need a suspend pass both readings to [`Self::on_second_factor_tick_at`].
    pub fn on_second_factor_tick(&mut self, now: Instant) {
        self.on_second_factor_tick_at(now, SystemTime::now());
    }

    /// [`Self::on_second_factor_tick`] with the wall clock passed in
    /// (P6-X31, fix-check a2 Fable F3: the reset form's idle close reads
    /// both clocks from the caller, as the auto-lock tick does).
    pub fn on_second_factor_tick_at(&mut self, now: Instant, now_wall: SystemTime) {
        if self.second_factor.setup.due(now) {
            self.leave_setup_page();
            self.push_toast(Toast {
                kind: ToastKind::Info,
                message: crate::i18n::tr(TIMED_OUT).into_owned(),
                sticky: false,
            });
        }
        if self.second_factor.setup.tick(now) {
            self.sync_second_factor();
        }
        if self.second_factor.reset.tick(now) {
            self.sync_lock_reset();
        }
        // P6-X22 (a2 Fable F2): the reset form's idle close. The wallet is
        // locked here, so the idle timer does not run; the same two clock
        // readings decide (a suspend counts).
        if self.router.current() == Screen::LockReset {
            let mono = now.saturating_duration_since(self.last_activity);
            let wall = now_wall
                .duration_since(self.last_activity_wall)
                .unwrap_or(Duration::ZERO);
            if Self::auto_lock_due(mono, wall, RESET_IDLE_LIMIT) && self.close_lock_reset_form() {
                self.sections.lock.dirty = true;
                self.sync_all();
                if self.router.current() == Screen::Lock {
                    self.app.invoke_focus_lock_field();
                }
            }
        }
    }

    /// A [`SfResult`] landed (the pump).
    pub(super) fn apply_second_factor_result(&mut self, r: SfResult) {
        let now = Instant::now();
        match r {
            SfResult::Begin { generation, res } => {
                let has_reset_code = res
                    .as_ref()
                    .map(|s| s.reset_code.is_some())
                    .map_err(Clone::clone);
                let ready = res.ok();
                if self
                    .second_factor
                    .setup
                    .apply_begin(generation, has_reset_code)
                    && let Some(s) = ready
                {
                    let g = self.app.global::<SecondFactorGlobal>();
                    if let Some(buf) = s.qr {
                        g.set_qr(Image::from_rgba8(buf));
                    }
                    g.set_setup_key(s.setup_key.as_str().into());
                    if let Some(code) = &s.reset_code {
                        g.set_reset_code(code.as_str().into());
                    }
                }
                // An answer for a page that is gone drops here (zeroized).
                self.sync_second_factor();
            }
            SfResult::Confirm { generation, res } => {
                match self
                    .second_factor
                    .setup
                    .apply_confirm_at(generation, res, now)
                {
                    ConfirmOutcome::On(st) => {
                        self.second_factor.note_status(&st);
                        self.security.apply_status(&st);
                        self.sync_security();
                        if self.lock_screen_up() {
                            // P6-X22 (a5 whole-Gemini F4): a lock came during
                            // the call. The lock screen reads Core again (its
                            // code box shows now, not after a refused try);
                            // the toast waits for the unlock.
                            self.second_factor.turned_on_while_locked = true;
                            self.sections.lock.dirty = true;
                            self.request_lock_status();
                        } else {
                            self.push_toast(Toast {
                                kind: ToastKind::Success,
                                message: crate::i18n::tr(TURNED_ON).into_owned(),
                                sticky: false,
                            });
                        }
                        self.leave_setup_page();
                    }
                    ConfirmOutcome::Refused | ConfirmOutcome::Stale => {
                        self.sync_second_factor();
                    }
                }
            }
            SfResult::Disable(res) => {
                if let Ok(st) = &res {
                    self.second_factor.note_status(st);
                }
                self.security.apply_turn_off_at(res, now);
                self.sync_security();
                self.sync_second_factor();
            }
            SfResult::PasswordReset(res) => {
                if self.second_factor.reset.apply_password(&res) {
                    self.password_reset_done();
                } else {
                    self.sync_lock_reset();
                }
            }
            SfResult::Reset(res) => {
                let ok = self.second_factor.reset.apply_at(&res, now);
                if ok {
                    self.lock_reset_done();
                } else if self.second_factor.reset.waiting() {
                    // P6-X31 (fix-check a2 GPT F3): a wait began. The words,
                    // code and password typed go now (no retry can use them
                    // before the wait ends); the wait line stays. Any other
                    // refusal keeps them for an at-once retry.
                    self.clear_lock_reset();
                } else {
                    self.sync_lock_reset();
                }
            }
        }
    }

    /// The setup page's and the nudge's globals.
    pub(super) fn sync_second_factor(&mut self) {
        let sf = &self.second_factor;
        let g = self.app.global::<SecondFactorGlobal>();
        g.set_ready(sf.setup.ready());
        g.set_begin_error(crate::i18n::tr_dyn(sf.setup.begin_error()).into());
        g.set_has_reset_code(sf.setup.has_reset_code());
        g.set_code_error(crate::i18n::tr_dyn(&sf.setup.code_error()).into());
        g.set_password_error(crate::i18n::tr_dyn(sf.setup.password_error()).into());
        g.set_note(crate::i18n::tr_dyn(sf.setup.note()).into());
        g.set_in_flight(sf.setup.in_flight());
        g.set_waiting(sf.setup.waiting());
        g.set_nudge_shown(sf.card_shown());
        g.set_home_line_shown(sf.home_line_shown());
    }

    // ── Settings → Security: the section ─────────────────────────────────

    /// "Turn on two-step unlock": the setup page.
    pub fn two_step_turn_on_pressed(&mut self) {
        if !self.security.two_step_known() || self.security.second_factor() {
            return;
        }
        self.navigate(Screen::SecondFactorSetup);
    }

    /// "Turn off two-step unlock": the prompt opens.
    pub fn two_step_turn_off_pressed(&mut self) {
        self.note_activity();
        self.security.open_turn_off();
        self.sync_security();
    }

    /// The prompt's confirm: the password and the code are read once into
    /// `SecretString`s and `Core::disable_second_factor` is fired. The two
    /// boxes empty once the call is taken.
    pub fn request_turn_off(&mut self) {
        self.note_activity();
        let (password, code) = {
            let g = self.app.global::<SecurityGlobal>();
            let password: SecretString = Zeroizing::new(g.get_off_password().to_string());
            let code: SecretString = Zeroizing::new(g.get_off_code().to_string());
            (password, code)
        };
        if self
            .security
            .begin_turn_off(&password, !code.trim().is_empty())
        {
            let tx = self.results_tx.clone();
            match &self.handle {
                Some(h) => {
                    let h = h.clone();
                    h.call(
                        move |core, rt| rt.block_on(core.disable_second_factor(password, code)),
                        move |res| {
                            let _ = tx.send(VmResult::SecondFactor(SfResult::Disable(
                                flatten_result(res),
                            )));
                        },
                    );
                }
                None => {
                    let _ = tx.send(VmResult::SecondFactor(SfResult::Disable(Err(
                        CoreError::NotStarted,
                    ))));
                }
            }
            let g = self.app.global::<SecurityGlobal>();
            g.set_off_password(SharedString::new());
            g.set_off_code(SharedString::new());
        }
        self.sync_security();
    }

    /// "Keep it on": the prompt closes, its boxes empty.
    pub fn cancel_turn_off(&mut self) {
        self.note_activity();
        self.security.cancel_turn_off();
        self.sync_security();
    }

    /// The section's part of `sync_security`.
    pub(super) fn sync_two_step_section(&mut self) {
        let sec = &mut self.security;
        let s = self.app.global::<SecurityGlobal>();
        if sec.take_clear_off_fields() {
            s.set_off_password(SharedString::new());
            s.set_off_code(SharedString::new());
        }
        // P6-X22: two-step turned off — the code boxes Core opened go.
        if sec.take_clear_code_fields() {
            s.set_words_code(SharedString::new());
            s.set_change_code(SharedString::new());
            s.set_ask_code(SharedString::new());
        }
        s.set_two_step_on(sec.second_factor());
        s.set_two_step_known(sec.two_step_known());
        s.set_two_step_state(sec.two_step_state_text().into());
        s.set_two_step_reset_note(sec.two_step_reset_note().into());
        s.set_off_prompt_open(sec.off_prompt_open());
        s.set_off_error(crate::i18n::tr_dyn(sec.off_error()).into());
        s.set_off_code_error(crate::i18n::tr_dyn(&sec.off_code_error()).into());
        s.set_off_note(sec.off_note().into());
        s.set_off_in_flight(sec.off_in_flight());
        s.set_off_waiting(sec.off_waiting());
    }

    // ── The lock-reset form ──────────────────────────────────────────────

    /// "Lost your authenticator?" on the lock screen: the reset form, its
    /// kind from Core's last hint (refreshed on entry).
    pub(super) fn open_lock_reset(&mut self) {
        // P6-X22 (a5 Fable F4): not while an unlock runs (the link is
        // disabled then too) — its answer must find the lock screen.
        if self.router.current() != Screen::Lock || self.lock.unlock_in_flight() {
            return;
        }
        self.second_factor.forgot = false;
        self.clear_lock_reset();
        self.navigate(Screen::LockReset);
    }

    /// P6-X140: "Forgot your password?" on the lock screen: the reset form
    /// asks the recovery words and a new password. The same rule as above
    /// while an unlock runs. Whether the words can do it is decided here,
    /// from Core's last word (read when the lock screen came up), so no box
    /// goes away under the user; Core refuses on its own in any case.
    pub fn forgot_password(&mut self) {
        self.note_activity();
        if self.router.current() != Screen::Lock || self.lock.unlock_in_flight() {
            return;
        }
        self.second_factor.forgot = true;
        self.second_factor.forgot_blocked = self.second_factor.password_possible == Some(false);
        self.clear_lock_reset();
        self.navigate(Screen::LockReset);
    }

    /// P6-X140: the new password box changed.
    pub fn reset_new_password_edited(&mut self, password: &str) {
        self.note_activity();
        self.second_factor.new_password_checks.edited(password, "");
        self.sync_lock_reset();
    }

    /// P6-X140: "Set new password". The boxes are read once into
    /// `SecretString`s; they stay for a retry until the form is left.
    fn request_password_reset(&mut self) {
        if self.second_factor.forgot_blocked {
            return;
        }
        let (words, passphrase, new, repeat) = {
            let g = self.app.global::<LockResetGlobal>();
            let passphrase = g.get_passphrase();
            (
                normalize_reset_words(&g.get_words()),
                (!passphrase.is_empty()).then(|| Zeroizing::new(passphrase.to_string())),
                Zeroizing::new(g.get_new_password().to_string()),
                Zeroizing::new(g.get_repeat_password().to_string()),
            )
        };
        let go = self
            .second_factor
            .reset
            .begin_password(!words.is_empty(), &new, &repeat);
        if go {
            let tx = self.results_tx.clone();
            match &self.handle {
                Some(h) => h.call(
                    move |core, rt| {
                        rt.block_on(core.reset_password_with_words(words, passphrase, new))
                    },
                    move |res| {
                        let res = res.unwrap_or_else(|e| Err(PasswordResetError::Core(e)));
                        let _ = tx.send(VmResult::SecondFactor(SfResult::PasswordReset(res)));
                    },
                ),
                None => {
                    let _ = tx.send(VmResult::SecondFactor(SfResult::PasswordReset(Err(
                        PasswordResetError::Core(CoreError::NotStarted),
                    ))));
                }
            }
        }
        self.sync_lock_reset();
    }

    /// P6-X140: the new password is set: the lock screen comes back (it asks
    /// only that password) and says so, as after a two-step reset.
    fn password_reset_done(&mut self) {
        let two_step_off = self.lock.code_shown();
        self.lock.password_replaced();
        self.lock_reset_done();
        self.second_factor.lock_line = LockLine::NewPassword { two_step_off };
        self.sections.lock.dirty = true;
        self.sync_all();
    }

    /// P6-X22: the reset form goes (its boxes empty) and the lock screen
    /// under it is back on top — on an unlock that lands over the form (a5
    /// Fable F4: the unlock then pops the lock screen too) and on the
    /// form's idle close (a2 Fable F2). Returns whether the form was open.
    pub(super) fn close_lock_reset_form(&mut self) -> bool {
        if self.router.current() != Screen::LockReset {
            return false;
        }
        self.clear_lock_reset();
        if self.router.can_go_back() {
            let _ = self.router.go_back();
        }
        true
    }

    /// Entering the reset form: Core's hint is read again.
    pub(super) fn enter_lock_reset(&mut self) {
        self.sync_lock_reset();
        self.request_lock_status();
    }

    /// The reset button: the boxes are read once into `SecretString`s and
    /// the reset for Core's kind is fired. The password box empties at
    /// once; the words / code stay for a retry until the form is left.
    pub fn request_lock_reset(&mut self) {
        self.note_activity();
        if self.second_factor.forgot {
            self.request_password_reset();
            return;
        }
        let kind = self.second_factor.reset_kind();
        let (password, secret, passphrase) = {
            let g = self.app.global::<LockResetGlobal>();
            let password: SecretString = Zeroizing::new(g.get_password().to_string());
            let secret: SecretString = match kind {
                // One space between words, lower case (BIP39 English).
                ResetKind::Words => normalize_reset_words(&g.get_words()),
                ResetKind::Code => Zeroizing::new(g.get_reset_code().trim().to_owned()),
            };
            let passphrase: Option<SecretString> = match kind {
                ResetKind::Words if !g.get_passphrase().is_empty() => {
                    Some(Zeroizing::new(g.get_passphrase().to_string()))
                }
                _ => None,
            };
            (password, secret, passphrase)
        };
        if !self
            .second_factor
            .reset
            .begin(kind, !secret.is_empty(), !password.is_empty())
        {
            self.sync_lock_reset();
            return;
        }
        self.app
            .global::<LockResetGlobal>()
            .set_password(SharedString::new());
        let tx = self.results_tx.clone();
        match &self.handle {
            Some(h) => {
                let h = h.clone();
                h.call(
                    move |core, rt| match kind {
                        ResetKind::Words => rt.block_on(
                            core.reset_second_factor_with_words(password, secret, passphrase),
                        ),
                        ResetKind::Code => {
                            rt.block_on(core.reset_second_factor_with_code(password, secret))
                        }
                    },
                    move |res| {
                        let _ =
                            tx.send(VmResult::SecondFactor(SfResult::Reset(flatten_result(res))));
                    },
                );
            }
            None => {
                let _ = tx.send(VmResult::SecondFactor(SfResult::Reset(Err(
                    CoreError::NotStarted,
                ))));
            }
        }
        self.sync_lock_reset();
    }

    /// A reset succeeded (D5): the form's boxes empty, the lock screen
    /// comes back (it asks only the password now) with the line, and
    /// Core's status is read again.
    fn lock_reset_done(&mut self) {
        self.second_factor.two_step_on = Some(false);
        self.second_factor.lock_line = LockLine::TwoStepOff;
        // A Turn on toast still waiting would contradict the reset.
        self.second_factor.turned_on_while_locked = false;
        // P6-X31 (fix-check a2 Fable F2): a send's refusal kept for the
        // unlock goes too (the reset starts the lock screen over).
        self.refusal_while_locked = None;
        self.clear_lock_reset();
        if self.router.current() == Screen::LockReset {
            let _ = self.router.go_back();
        }
        self.lock.begin_lock_screen();
        self.sections.lock.dirty = true;
        self.sync_all();
        if self.router.current() == Screen::Lock {
            self.app.invoke_focus_lock_field();
        }
        self.request_lock_status();
    }

    /// The reset form's boxes, emptied (every exit path, and
    /// `clear_secret_globals`).
    pub(super) fn clear_lock_reset(&mut self) {
        self.second_factor.reset.clear();
        let g = self.app.global::<LockResetGlobal>();
        g.set_words(SharedString::new());
        g.set_passphrase(SharedString::new());
        g.set_reset_code(SharedString::new());
        g.set_password(SharedString::new());
        g.set_new_password(SharedString::new());
        g.set_repeat_password(SharedString::new());
        self.second_factor.new_password_checks.clear();
        self.sync_lock_reset();
    }

    /// The reset form's global.
    pub(super) fn sync_lock_reset(&mut self) {
        let sf = &self.second_factor;
        let g = self.app.global::<LockResetGlobal>();
        g.set_code_kind(sf.reset_kind() == ResetKind::Code);
        g.set_password_kind(sf.forgot);
        g.set_blocked(sf.forgot && sf.forgot_blocked);
        g.set_two_step(sf.forgot && self.lock.code_shown());
        g.set_checks(sf.new_password_checks.to_ui());
        // The wait is about authenticator codes: it does not hold up a new
        // password.
        g.set_error(if sf.forgot {
            sf.reset.error.as_str().into()
        } else {
            crate::i18n::tr_dyn(&sf.reset.error()).into()
        });
        g.set_in_flight(sf.reset.in_flight());
        g.set_waiting(!sf.forgot && sf.reset.waiting());
    }

    /// The lock screen's notice: its own (the wallet file changed) first,
    /// else the line after a reset.
    pub(super) fn lock_notice_text(&self) -> SharedString {
        let own = self.lock.notice();
        if !own.is_empty() {
            return own.into();
        }
        match self.second_factor.lock_line {
            LockLine::None => SharedString::new(),
            LockLine::TwoStepOff => crate::i18n::tr(LOCK_LINE).into_owned().into(),
            LockLine::NewPassword { two_step_off: true } => {
                crate::i18n::tr(NEW_PASSWORD_2FA_LINE).into_owned().into()
            }
            LockLine::NewPassword { .. } => crate::i18n::tr(NEW_PASSWORD_LINE).into_owned().into(),
        }
    }

    /// A lock covers the app: the setup page and the reset form are taken
    /// off the stack first (the unlock then returns to the page under
    /// them), and both empty (`clear_secret_globals` runs next).
    pub(super) fn leave_second_factor_routes(&mut self) {
        if matches!(
            self.router.current(),
            Screen::SecondFactorSetup | Screen::LockReset
        ) && self.router.can_go_back()
        {
            let _ = self.router.go_back();
        }
    }

    /// A `lock_status` landed (the pump's arm).
    pub(super) fn second_factor_note_status(&mut self, st: &LockStatus) {
        self.second_factor.note_status(st);
        self.sync_second_factor();
        self.sync_lock_reset();
    }

    /// A successful unlock: the reset line has done its job, and a Turn on
    /// that landed behind the lock screen says so now (P6-X22).
    pub(super) fn second_factor_on_unlock(&mut self) {
        self.second_factor.lock_line = LockLine::None;
        if std::mem::take(&mut self.second_factor.turned_on_while_locked) {
            self.push_toast(Toast {
                kind: ToastKind::Success,
                message: crate::i18n::tr(TURNED_ON).into_owned(),
                sticky: false,
            });
        }
    }

    // ── The nudge ────────────────────────────────────────────────────────

    /// An onboarding end (Create once the words are verified, Restore,
    /// Import): Home shows the card next.
    pub(super) fn arm_two_step_nudge(&mut self) {
        self.second_factor.card = true;
        self.sync_second_factor();
    }

    /// Home was entered: when the card or the line could show and Core's
    /// two-step state is not known yet, ask Core.
    pub(super) fn two_step_on_home(&mut self) {
        let sf = &self.second_factor;
        let may_show = sf.card || sf.nudge == TwoStepNudge::Later;
        // Core's status only counts when unlocked (`note_status`).
        if may_show && sf.two_step_on.is_none() {
            self.request_lock_status();
        }
        self.sync_second_factor();
    }

    /// The card's "Set up now": the setup page.
    pub fn nudge_set_up_now(&mut self) {
        self.second_factor.card = false;
        self.sync_second_factor();
        self.navigate(Screen::SecondFactorSetup);
    }

    /// The card's "Later": the Home line stays (saved).
    pub fn nudge_later(&mut self) {
        self.note_activity();
        self.second_factor.card = false;
        self.second_factor.save_nudge(TwoStepNudge::Later);
        self.sync_second_factor();
    }

    /// The Home line's "Set it up": the setup page.
    pub fn line_set_up(&mut self) {
        self.navigate(Screen::SecondFactorSetup);
    }

    /// The Home line's dismiss: nothing more is shown (saved).
    pub fn line_dismissed(&mut self) {
        self.note_activity();
        self.second_factor.save_nudge(TwoStepNudge::Dismissed);
        self.sync_second_factor();
    }
}

/// Wire the `SecondFactor` and `LockReset` callbacks and the Security
/// section's (called from [`super::wire`]).
pub fn wire_second_factor(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<SecondFactorGlobal>();
    let v = vm.clone();
    g.on_turn_on_requested(move || with_vm(&v, AppVm::second_factor_turn_on));
    let v = vm.clone();
    g.on_cancel_requested(move || with_vm(&v, AppVm::second_factor_cancel));
    let v = vm.clone();
    g.on_nudge_set_up(move || with_vm(&v, AppVm::nudge_set_up_now));
    let v = vm.clone();
    g.on_nudge_later(move || with_vm(&v, AppVm::nudge_later));
    let v = vm.clone();
    g.on_line_set_up(move || with_vm(&v, AppVm::line_set_up));
    let v = vm.clone();
    g.on_line_dismissed(move || with_vm(&v, AppVm::line_dismissed));
    let r = app.global::<LockResetGlobal>();
    let v = vm.clone();
    r.on_reset_requested(move || with_vm(&v, AppVm::request_lock_reset));
    let v = vm.clone();
    r.on_new_password_edited(move |t| with_vm(&v, |vm| vm.reset_new_password_edited(&t)));
    let s = app.global::<SecurityGlobal>();
    let v = vm.clone();
    s.on_two_step_turn_on(move || with_vm(&v, AppVm::two_step_turn_on_pressed));
    let v = vm.clone();
    s.on_two_step_turn_off(move || with_vm(&v, AppVm::two_step_turn_off_pressed));
    let v = vm.clone();
    s.on_off_confirm_requested(move || with_vm(&v, AppVm::request_turn_off));
    let v = vm.clone();
    s.on_off_cancel_requested(move || with_vm(&v, AppVm::cancel_turn_off));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unlocked(second_factor: bool) -> LockStatus {
        LockStatus {
            exists: true,
            unlocked: true,
            second_factor,
            ..LockStatus::default()
        }
    }

    #[test]
    fn the_setup_page_closes_at_its_deadline_and_drops_old_answers() {
        let t0 = Instant::now();
        let mut s = SetupVm::default();
        let g1 = s.open_at(t0);
        assert!(s.is_open() && !s.due(t0 + SETUP_LIMIT - Duration::from_secs(1)));
        assert!(s.due(t0 + SETUP_LIMIT));
        s.close();
        assert!(!s.is_open());
        assert!(
            !s.apply_begin(g1, Ok(false)),
            "an answer for a closed page drops"
        );
        let g2 = s.open_at(t0);
        assert!(
            !s.apply_begin(g1, Ok(false)),
            "an older page's answer drops"
        );
        assert!(s.apply_begin(g2, Ok(true)));
        assert!(s.ready() && s.has_reset_code());
    }

    #[test]
    fn turn_on_needs_the_switch_a_code_and_a_password() {
        let t0 = Instant::now();
        let mut s = SetupVm::default();
        assert!(
            !s.begin_confirm(true, true, true),
            "not before the setup is ready"
        );
        let g = s.open_at(t0);
        s.apply_begin(g, Ok(true));
        assert!(
            !s.begin_confirm(true, true, false),
            "the reset code switch first"
        );
        assert_eq!(s.note(), SAVE_FIRST);
        assert!(!s.begin_confirm(false, true, true));
        assert_eq!(
            s.code_error(),
            "Enter the code from your authenticator app."
        );
        assert!(!s.begin_confirm(true, false, true));
        assert_eq!(s.password_error(), "Enter your password first");
        assert!(s.begin_confirm(true, true, true));
        assert!(!s.begin_confirm(true, true, true), "one call at a time");
    }

    #[test]
    fn confirm_answers_use_v19a_texts() {
        let t0 = Instant::now();
        let mut s = SetupVm::default();
        let g = s.open_at(t0);
        s.apply_begin(g, Ok(false));
        assert!(s.begin_confirm(true, true, true));
        assert!(matches!(
            s.apply_confirm_at(g, Err(CoreError::WrongPassword), t0),
            ConfirmOutcome::Refused
        ));
        assert_eq!(s.password_error(), "Wrong password");
        assert!(s.begin_confirm(true, true, true));
        s.apply_confirm_at(g, Err(CoreError::SecondFactorWrong), t0);
        assert_eq!(s.code_error(), "That code is not right. Try again.");
        assert!(s.begin_confirm(true, true, true));
        s.apply_confirm_at(g, Err(CoreError::ClockOff), t0);
        assert_eq!(s.code_error(), "Check this computer's date and time.");
        assert!(s.begin_confirm(true, true, true));
        s.apply_confirm_at(g, Err(CoreError::SecondFactorWait { seconds: 2 }), t0);
        assert!(s.waiting());
        assert_eq!(s.code_error(), "Wait 2 seconds, then enter a new code.");
        assert!(
            !s.begin_confirm(true, true, true),
            "no call during the wait"
        );
        assert!(s.tick(t0 + Duration::from_millis(1500)));
        assert_eq!(s.code_error(), "Wait 1 second, then enter a new code.");
        assert!(s.tick(t0 + Duration::from_secs(2)));
        assert!(!s.waiting());
        assert!(s.begin_confirm(true, true, true));
        s.apply_confirm_at(g, Err(CoreError::Other("x".into())), t0);
        assert_eq!(s.note(), NOT_TURNED_ON);
        assert!(s.begin_confirm(true, true, true));
        assert!(matches!(
            s.apply_confirm_at(g, Ok(unlocked(true)), t0),
            ConfirmOutcome::On(_)
        ));
        // A refusal for a page that was left shows nothing; a success
        // still counts.
        s.close();
        assert!(matches!(
            s.apply_confirm_at(g, Err(CoreError::SecondFactorWrong), t0),
            ConfirmOutcome::Stale
        ));
        assert!(matches!(
            s.apply_confirm_at(g, Ok(unlocked(true)), t0),
            ConfirmOutcome::On(_)
        ));
    }

    #[test]
    fn every_reset_failure_is_one_sentence_and_the_wait_counts_down() {
        let t0 = Instant::now();
        let mut r = ResetVm::default();
        assert!(!r.begin(ResetKind::Words, false, true));
        assert_eq!(r.error(), WORDS_EMPTY);
        assert!(!r.begin(ResetKind::Code, false, true));
        assert_eq!(r.error(), CODE_EMPTY);
        assert!(!r.begin(ResetKind::Code, true, false));
        assert_eq!(r.error(), PASSWORD_EMPTY);
        for e in [
            CoreError::SecondFactorWrong,
            CoreError::WrongPassword,
            CoreError::NoWords,
            CoreError::Other("secret-xyz".into()),
        ] {
            assert!(r.begin(ResetKind::Words, true, true));
            assert!(!r.apply_at(&Err(e), t0));
            assert_eq!(r.error(), RESET_FAILED);
        }
        assert!(r.begin(ResetKind::Words, true, true));
        r.apply_at(&Err(CoreError::SecondFactorWait { seconds: 3 }), t0);
        assert_eq!(r.error(), "Wait 3 seconds, then try again.");
        assert!(
            !r.begin(ResetKind::Words, true, true),
            "no call during the wait"
        );
        assert!(r.tick(t0 + Duration::from_secs(3)));
        assert!(!r.waiting());
        assert!(r.begin(ResetKind::Words, true, true));
        assert!(r.apply_at(&Ok(()), t0));
        assert_eq!(r.error(), "");
    }

    #[test]
    fn the_nudge_shows_only_with_two_step_off() {
        let mut v = SecondFactorVm::default();
        assert!(!v.card_shown() && !v.home_line_shown());
        v.card = true;
        assert!(!v.card_shown(), "not before Core's answer");
        v.note_status(&unlocked(false));
        assert!(v.card_shown(), "a new wallet: two-step is off");
        v.note_status(&unlocked(true));
        assert!(!v.card_shown(), "two-step on: no card");
        v.note_status(&unlocked(false));
        assert!(v.card_shown());
        v.card = false;
        v.nudge = TwoStepNudge::Later;
        assert!(v.home_line_shown());
        v.note_status(&unlocked(true));
        assert!(!v.home_line_shown(), "two-step on: no line");
        v.note_status(&unlocked(false));
        v.nudge = TwoStepNudge::Dismissed;
        assert!(!v.home_line_shown());
        // A locked status says nothing about two-step; it carries the kind.
        let mut locked = LockStatus {
            exists: true,
            ..LockStatus::default()
        };
        locked.reset_kind = ResetKind::Code;
        locked.second_factor = true;
        v.note_status(&locked);
        assert_eq!(v.two_step_on(), Some(false));
        assert_eq!(v.reset_kind(), ResetKind::Code);
    }

    #[test]
    fn debug_never_prints_the_setup() {
        let r = SfResult::Begin {
            generation: 1,
            res: Ok(SetupReady {
                setup_key: Zeroizing::new("ABCD EFGH SECRETKEY".into()),
                reset_code: Some(Zeroizing::new("RESETCODE-SECRET".into())),
                qr: None,
            }),
        };
        let s = format!("{r:?}");
        assert!(!s.contains("SECRETKEY") && !s.contains("RESETCODE"));
    }

    /// P6-X22 (a5 GPT-1 F8): the typed words become Core's form (one space,
    /// lower case), and the result's buffer has exactly its length.
    ///
    /// P6-X31 (fix-check a2 GPT F6): that is all this proves. It checks the
    /// output and the final capacity only; it cannot see temporary copies
    /// made on the way (the old per-word `join` also ends at an exact
    /// capacity). That `normalize_reset_words` makes none is read from its
    /// code, not measured here.
    #[test]
    fn reset_words_normalize_to_the_exact_output_and_capacity() {
        for (typed, want) in [
            ("  Abandon\tABILITY \n able  ", "abandon ability able"),
            ("zoo", "zoo"),
            ("", ""),
            ("   ", ""),
            ("ÉCOLE Wörd", "école wörd"),
        ] {
            let got = normalize_reset_words(typed);
            assert_eq!(got.as_str(), want, "{typed:?}");
            assert_eq!(
                got.capacity(),
                got.len(),
                "{typed:?}: sized once, never grown"
            );
        }
    }
}
