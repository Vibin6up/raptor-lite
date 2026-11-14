//! The onboarding restore screen's view-model (P5-A2-2, PLAN §7.2/§6.9).
//!
//! Closed lane (seed words): the words and passphrase live in `SecretString`
//! end to end and are never logged, printed or snapshotted (manual `Debug`
//! below); the ONLY word oracle is `Core::check_words` (P5-C1-1) — rl-gui
//! never parses BIP-39 itself. `begin_restore` hands the validated words to
//! `Core::restore_wallet`; the VM keeps its copies until the result returns
//! (mirroring `onboarding_create::begin_create`), then clears them on both
//! outcomes.
//!
//! Birthday (PLAN §6.9): "I created it around \<month year\>" sends the Unix
//! time of the day BEFORE that month's first day (UTC), so any history from
//! that month is scanned; "I don't know" sends `None` = full history. The
//! picker offers EVERY month from the chain's genesis month (February
//! 2021) through the current month (read from the clock when the form
//! opens), newest first — P5-A2-2-F1.
//!
//! Mode (PLAN §7.2): Private restores on the running Core (P2P only); Fast
//! first restarts it with the Electrum fast path on (decision 2 —
//! `fast_restore_config` in `vm/mod.rs`), then restores. Progress
//! ("Restoring… \<phase\>") comes from `Sync` events (`sync_phase`); cancel
//! stops the scan through the driver's stop flag (P5-A0-3) and returns to
//! the form — the words + passphrase fields clear with it (P5-FX-014).

use rl_core::api::{
    CoreError, RestoreSource, RestoreWallet, SecretString, SyncPhase, WalletInfo, WordError,
};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use zeroize::Zeroize;

/// The form step (mirrors the screen's `step`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The input form.
    Form = 0,
    /// A restore is in flight (the form is replaced by progress + Cancel).
    Restoring = 1,
    /// The wallet was restored; the VM routes Home (AppVm).
    Done = 2,
}

/// The restore mode (PLAN §7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// P2P only: restore on the running Core, no external servers.
    Private = 0,
    /// Electrum verified fast restore: the Core restarts with Electrum on.
    Fast = 1,
}

/// A calendar month: `year` plus `month` (1 = January … 12 = December).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Month {
    /// The year (e.g. 2026).
    pub year: i32,
    /// The month, 1..=12 (1 = January).
    pub month: i32,
}

impl Month {
    /// The chain's genesis month: Raptoreum mainnet's genesis block
    /// (`CMainParams::CreateGenesisBlock(1614369600, …)`, Core develop@458a069
    /// `chainparams.cpp:238`) = 2021-02-26 20:00 UTC → February 2021;
    /// regtest's genesis uses the same `nTime` (`chainparams.cpp:738`), so the
    /// const covers both chains. `rl-primitives::Params` carries no
    /// genesis-time field and rl-gui depends only on rl-core, so the month is
    /// a const (P5-A2-2-F1 decision 1).
    pub const GENESIS: Self = Self {
        year: 2021,
        month: 2,
    };

    /// Absolute month index (January of year 0 = 0) for range math.
    fn index(self) -> i32 {
        self.year * 12 + self.month - 1
    }

    /// The inverse of `index`: absolute index → (year, month).
    fn from_index(i: i32) -> Self {
        Self {
            year: i / 12,
            month: i % 12 + 1,
        }
    }

    /// The picker's label ("November 2026").
    fn label(self) -> String {
        format!("{} {}", MONTH_NAMES[(self.month - 1) as usize], self.year)
    }
}

/// The current UTC calendar month (the clock read when the form opens —
/// P5-A2-2-F1 decision 1). A clock before the epoch degrades to 1970-01;
/// the range then offers no months (only "I don't know").
pub fn system_now() -> Month {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default() as i64;
    let (y, m, _d) = civil_from_days(secs / 86_400);
    Month {
        year: y as i32,
        month: m as i32,
    }
}
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Days from the civil epoch 1970-01-01 (Howard Hinnant's algorithm; the
/// dep list is closed, so no chrono).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// The inverse of `days_from_civil` (Howard Hinnant's algorithm): days from
/// the civil epoch → (year, month, day).
fn civil_from_days(z0: i64) -> (i64, i64, i64) {
    let z = z0 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn last_day(year: i32, month: i32) -> i32 {
    match month {
        2 => i32::from(is_leap(year)) + 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The picker's labels for `now`: index 0 = "I don't know" (full history),
/// then every month from `now` back to the genesis month — newest first
/// (P5-A2-2-F1 decisions 1–2).
pub fn month_labels(now: Month) -> Vec<String> {
    let mut out = vec!["I don't know".to_string()];
    for i in (Month::GENESIS.index()..=now.index()).rev() {
        out.push(Month::from_index(i).label());
    }
    out
}

/// The number of month rows offered for `now` (genesis month through
/// `now`, both inclusive; 0 when `now` precedes the genesis month).
pub fn month_count(now: Month) -> i32 {
    (now.index() - Month::GENESIS.index() + 1).max(0)
}

/// The Unix time (seconds, UTC) a picker selection sends as the restore
/// birthday: the midnight of the day before that month's first day
/// (decision 3 kept). Selection 0 ("I don't know") → `None` = full history
/// (PLAN §6.9); a selection past the end of `now`'s range is `None` too.
/// Selections are newest-first: sel 1 = `now`, sel `month_count(now)` = the
/// genesis month.
pub fn birthday_unix(birthday_sel: i32, now: Month) -> Option<i64> {
    if birthday_sel < 1 || birthday_sel > month_count(now) {
        return None;
    }
    let m = Month::from_index(now.index() - (birthday_sel - 1));
    let (py, pm, pd) = if m.month == 1 {
        (m.year - 1, 12, 31)
    } else {
        (m.year, m.month - 1, last_day(m.year, m.month - 1))
    };
    Some(days_from_civil(i64::from(py), i64::from(pm), i64::from(pd)) * 86_400)
}

/// A validated restore request (decision 2): built once per submit from the
/// form values; the VM keeps the secrets until `apply_restore`, AppVm moves
/// this into `Core::restore_wallet`.
pub struct RestoreRequest {
    /// Wallet name (validated: non-empty, ≤ 32 chars, no `/`).
    pub name: String,
    /// Vault password.
    pub password: SecretString,
    /// The validated words, space-separated (P5-FX-014 / Fable 014:
    /// zeroized while they ride the request; the frozen `RestoreSource`
    /// boundary is plain — the copy happens once, in `into_wallet`).
    pub words: SecretString,
    /// Optional BIP39 passphrase.
    pub passphrase: Option<SecretString>,
    /// The restore birthday (PLAN §6.9), `None` = full history.
    pub birthday: Option<i64>,
    /// True = Fast: the Core restarts with Electrum on first (decision 2).
    pub fast: bool,
}

impl RestoreRequest {
    /// Move into the frozen `RestoreWallet` request (api.rs). The frozen
    /// `RestoreSource::Mnemonic` is plain — the words cross there exactly
    /// once (P5-FX-014 / Fable 014: zeroized storage up to this boundary).
    pub fn into_wallet(self) -> RestoreWallet {
        RestoreWallet {
            name: self.name,
            password: self.password,
            source: RestoreSource::Mnemonic {
                words: self.words.to_string(),
                passphrase: self.passphrase,
            },
            birthday: self.birthday,
        }
    }
}

/// The restore screen's view model (pure synchronous state — see
/// `onboarding_create` for the pattern).
pub struct OnboardingRestoreVm {
    step: Step,
    name: String,
    password: SecretString,
    passphrase: SecretString,
    name_error: String,
    password_error: String,
    confirm_error: String,
    /// The chosen word count (12 or 24).
    word_count_sel: usize,
    /// The words field, as typed (closed lane: SecretString).
    words_raw: SecretString,
    /// `check_words` accepted the full phrase (count + words + checksum).
    words_ok: bool,
    /// The generation of the in-flight `check_words`, if any.
    check_gen: Option<u32>,
    /// Bumped on every edit — stale check results carry an older generation.
    edit_gen: u32,
    /// Field-level word error ("word 5 isn't in the list" / checksum).
    word_error: String,
    /// The live counter line ("5 of 12 words" / "all 12 words valid").
    word_counter: String,
    /// The month the picker covers THROUGH (the clock at form open —
    /// P5-A2-2-F1): every month from `Month::GENESIS` to `now`.
    now: Month,
    /// Picker selection: 0 = "I don't know", 1.. = a month (newest first).
    birthday_sel: i32,
    mode: Mode,
    restore_in_flight: bool,
    error: String,
    /// The "Restoring… \<phase\>" line (from `Sync` events).
    progress: String,
    created: bool,
}

impl OnboardingRestoreVm {
    /// A fresh form: 12-word default, "I don't know" birthday, Private mode
    /// (the safe default — P2P only); the picker range ends at the current
    /// month (the clock, P5-A2-2-F1).
    pub fn new() -> Self {
        Self::with_now(system_now())
    }

    /// A form whose picker covers `Month::GENESIS`…`now` (tests inject the
    /// clock here; production uses [`OnboardingRestoreVm::new`]).
    #[must_use]
    pub fn with_now(now: Month) -> Self {
        Self {
            step: Step::Form,
            name: String::new(),
            password: SecretString::new(String::new()),
            passphrase: SecretString::new(String::new()),
            name_error: String::new(),
            password_error: String::new(),
            confirm_error: String::new(),
            word_count_sel: 12,
            words_raw: SecretString::new(String::new()),
            words_ok: false,
            check_gen: None,
            edit_gen: 0,
            word_error: String::new(),
            word_counter: String::new(),
            now,
            birthday_sel: 0,
            mode: Mode::Private,
            restore_in_flight: false,
            error: String::new(),
            progress: String::new(),
            created: false,
        }
    }

    // ── state reads (sync_all + tests) ─────────────────────────────────────

    pub fn step(&self) -> Step {
        self.step
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn word_count_sel(&self) -> usize {
        self.word_count_sel
    }

    pub fn birthday_sel(&self) -> i32 {
        self.birthday_sel
    }

    /// The month the picker covers through (P5-A2-2-F1).
    pub fn now(&self) -> Month {
        self.now
    }

    /// The Unix seconds this picker selection sends (PLAN §6.9).
    pub fn birthday_unix(&self) -> Option<i64> {
        birthday_unix(self.birthday_sel, self.now)
    }

    /// The picker's labels for this form's `now` (0 = "I don't know", then
    /// newest month first through the genesis month).
    #[must_use]
    pub fn month_labels(&self) -> Vec<String> {
        month_labels(self.now)
    }

    pub fn word_error(&self) -> &str {
        &self.word_error
    }

    pub fn word_counter(&self) -> &str {
        &self.word_counter
    }

    pub fn words_ok(&self) -> bool {
        self.words_ok
    }

    pub fn restore_in_flight(&self) -> bool {
        self.restore_in_flight
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    pub fn name_error(&self) -> &str {
        &self.name_error
    }

    pub fn password_error(&self) -> &str {
        &self.password_error
    }

    pub fn confirm_error(&self) -> &str {
        &self.confirm_error
    }

    pub fn progress(&self) -> &str {
        &self.progress
    }

    pub fn created(&self) -> bool {
        self.created
    }

    /// A passphrase was typed (the UI test asserts it rides along).
    pub fn passphrase_set(&self) -> bool {
        !self.passphrase.is_empty()
    }

    /// How many words are in the field (whitespace-separated).
    pub fn word_count_typed(&self) -> usize {
        self.words_raw.split_whitespace().count()
    }

    // ── picker selections ───────────────────────────────────────────────────

    /// The typed words (closed lane: handed to `Core::check_words` /
    /// `restore_wallet` only — never logged, printed or snapshotted).
    /// P5-FX-014 (Fable 014): the snapshot is a `SecretString` (a zeroized
    /// clone) instead of a plain `String` per check.
    #[must_use]
    pub fn words_snapshot(&self) -> SecretString {
        self.words_raw.clone()
    }

    /// The 12/24 toggle (the field content is NEVER touched — no stomping).
    pub fn word_count_selected(&mut self, n: i32) {
        let n = match n {
            12 => 12,
            24 => 24,
            _ => return,
        };
        if n == self.word_count_sel {
            return;
        }
        self.word_count_sel = n;
        self.words_ok = false;
        self.word_error.clear();
        self.edit_gen += 1; // invalidate any in-flight check of the other count
        self.refresh_word_counter();
    }

    /// The birthday picker (0 = "I don't know").
    pub fn birthday_selected(&mut self, sel: i32) {
        let max = month_count(self.now);
        if sel < 0 || sel > max || sel == self.birthday_sel {
            return;
        }
        self.birthday_sel = sel;
    }

    /// The Private/Fast picker.
    pub fn mode_selected(&mut self, m: i32) {
        let m = match m {
            0 => Mode::Private,
            1 => Mode::Fast,
            _ => return,
        };
        self.mode = m;
    }

    // ── the words field (each word checked as typed) ────────────────────────

    /// The words field changed (the screen's `changed value`). The phrase is
    /// re-checked once it holds exactly the selected count; partial counts
    /// show no error yet (the checksum lands at the end — decision 1).
    pub fn words_edited(&mut self, text: &str) {
        self.words_raw = SecretString::new(text.to_string());
        self.edit_gen += 1;
        self.words_ok = false;
        self.word_error.clear();
        self.refresh_word_counter();
        if self.word_count_typed() > self.word_count_sel {
            self.word_error = self.too_many_message();
        }
    }

    fn too_many_message(&self) -> String {
        let n = self.word_count_typed();
        if n == 24 && self.word_count_sel == 12 {
            "you've typed 24 words — switch to 24 above".to_string()
        } else if n == 12 && self.word_count_sel == 24 {
            "you've typed 12 words — switch to 12 above (or keep typing)".to_string()
        } else {
            format!(
                "this restore takes {} words — you've typed {n}",
                self.word_count_sel
            )
        }
    }

    fn refresh_word_counter(&mut self) {
        let n = self.word_count_typed();
        let sel = self.word_count_sel;
        self.word_counter = if n == 0 {
            String::new()
        } else if n < sel {
            format!("{n} of {sel} words")
        } else if n > sel {
            format!("{n} words")
        } else if self.words_ok {
            format!("all {sel} words valid")
        } else {
            "checking…".to_string()
        };
    }

    /// Whether a `check_words` call should fire now (the wire handler asks
    /// after every edit). Returns the generation to tag the result with.
    pub fn begin_check(&mut self) -> Option<u32> {
        if self.step != Step::Form || self.words_ok || self.check_gen.is_some() {
            return None;
        }
        if self.word_count_typed() != self.word_count_sel || self.word_count_typed() == 0 {
            return None;
        }
        self.check_gen = Some(self.edit_gen);
        Some(self.edit_gen)
    }

    /// A `check_words` result landed (only the matching generation applies —
    /// results arrive in send order, but edits may have superseded the
    /// phrase it checked).
    pub fn apply_check_words(&mut self, generation: u32, res: Result<(), WordError>) {
        if self.check_gen == Some(generation) && generation == self.edit_gen {
            self.check_gen = None;
        } else {
            // Stale: an edit (or a count toggle) superseded the phrase this
            // result checked. Drop the result; clear the in-flight mark when
            // it is ours so the current phrase can be re-checked.
            if self.check_gen == Some(generation) {
                self.check_gen = None;
            }
            return;
        }
        match res {
            Ok(()) => {
                self.words_ok = true;
                self.word_error.clear();
            }
            Err(WordError::Unknown { position }) => {
                // Core positions are 0-indexed; the user counts from 1.
                self.words_ok = false;
                self.word_error = format!("word {} isn't in the list", position + 1);
            }
            Err(WordError::Checksum) => {
                self.words_ok = false;
                self.word_error = "the checksum doesn't match — re-check the words".to_string();
            }
            Err(WordError::Count) => {
                self.words_ok = false;
                self.word_error = "the phrase needs 12 or 24 words".to_string();
            }
        }
        self.refresh_word_counter();
    }

    // ── submit / progress / cancel ──────────────────────────────────────────

    /// Validate the form and move to Restoring (decision 2). Returns the
    /// request on success; on failure the field errors are set and the VM
    /// stays on the form.
    pub fn begin_restore(
        &mut self,
        name: &str,
        password: &str,
        confirm: &str,
        passphrase: &str,
    ) -> Option<RestoreRequest> {
        if self.step != Step::Form || self.restore_in_flight {
            return None;
        }
        let name_err = super::onboarding_create::name_error_for(name);
        self.name_error = name_err.map(|s| s.to_string()).unwrap_or_default();
        if password.is_empty() {
            self.password_error = "choose a password".to_string();
        } else {
            self.password_error.clear();
        }
        if password != confirm {
            self.confirm_error = "the passwords don't match".to_string();
        } else {
            self.confirm_error.clear();
        }
        if !self.words_ok {
            if self.word_error.is_empty() {
                self.word_error = "enter a valid 12 or 24 word phrase".to_string();
            }
            self.refresh_word_counter();
        }
        if self.name_error.is_empty()
            && self.password_error.is_empty()
            && self.confirm_error.is_empty()
            && self.words_ok
        {
            // Capture the secrets; the VM keeps them until the result.
            self.name = name.to_string();
            self.password = SecretString::new(password.to_string());
            self.passphrase = if passphrase.is_empty() {
                SecretString::new(String::new())
            } else {
                SecretString::new(passphrase.to_string())
            };
            self.error.clear();
            self.progress = "Restoring… starting".to_string();
            self.step = Step::Restoring;
            self.restore_in_flight = true;
            return Some(RestoreRequest {
                name: self.name.clone(),
                password: self.password.clone(),
                // Zeroized clone (P5-FX-014): the request rides the secret
                // until the frozen API boundary.
                words: self.words_raw.clone(),
                passphrase: (if self.passphrase.is_empty() {
                    None
                } else {
                    Some(self.passphrase.clone())
                }),
                birthday: birthday_unix(self.birthday_sel, self.now),
                fast: self.mode == Mode::Fast,
            });
        }
        None
    }

    /// A `Sync` event reached the app (AppVm forwards `UiFlush`): drives the
    /// "Restoring… \<phase\>" line while a restore is in flight.
    pub fn sync_phase(&mut self, phase: SyncPhase) {
        if self.step != Step::Restoring {
            return;
        }
        let label = match phase {
            SyncPhase::Idle => "starting",
            SyncPhase::Headers => "syncing headers",
            SyncPhase::Scanning => "scanning for your history",
            SyncPhase::SteadyState => "finishing up",
        };
        self.progress = format!("Restoring… {label}");
    }

    /// Wipe the typed phrase and passphrase (P5-FX-014 / Fable 014 —
    /// cancel and lock call it): the mirrors zeroize, validation resets
    /// and the counter refreshes. A stale `words_ok` must never let a
    /// submit ride on words the field no longer shows; an in-flight check
    /// of the wiped phrase is voided through the edit generation.
    pub fn wipe_words(&mut self) {
        self.words_raw.zeroize();
        self.words_raw.clear();
        self.passphrase.zeroize();
        self.passphrase.clear();
        self.words_ok = false;
        self.word_error.clear();
        self.edit_gen += 1;
        self.check_gen = None;
        self.refresh_word_counter();
    }

    /// Cancel: stop the scan (the caller also sets the driver's stop flag,
    /// P5-A0-3) and return to the form. P5-FX-014 (Fable 014): the words
    /// and passphrase fields are CLEARED on cancel (the password stays —
    /// only the secret word material wipes; a FAILED restore keeps its
    /// fields for the retry).
    pub fn cancel_restore(&mut self) -> bool {
        if self.step != Step::Restoring {
            return false;
        }
        self.step = Step::Form;
        self.restore_in_flight = false;
        self.progress.clear();
        self.wipe_words();
        self.error = "restore cancelled — your words were cleared".to_string();
        true
    }

    /// An in-flight `check_words` could not run (transport failure): clear
    /// the in-flight mark so the next edit can re-check; no word state
    /// changes (the counter stays "checking…").
    pub fn abort_check(&mut self, generation: u32) {
        if self.check_gen == Some(generation) {
            self.check_gen = None;
            self.refresh_word_counter();
        }
    }

    /// The `restore_wallet` result: on success the wallet is created (and
    /// already unlocked in Core — the VM routes Home); on failure the form
    /// comes back with the error, words intact. Clears the secrets either
    /// way (mirrors `onboarding_create::apply_create`). A result that lands
    /// after a cancel (`restore_in_flight` already cleared) is dropped —
    /// the Core may finish the vault work, but the UI has returned to the
    /// form and the user's words are still there.
    pub fn apply_restore(&mut self, res: Result<WalletInfo, CoreError>) -> bool {
        if !self.restore_in_flight {
            return false; // stale (cancelled) — the form already owns the UI
        }
        self.restore_in_flight = false;
        self.password.clear();
        self.passphrase.clear();
        match res {
            Ok(_info) => {
                self.created = true;
                self.step = Step::Done;
                self.error.clear();
                self.progress.clear();
                true
            }
            Err(e) => {
                self.step = Step::Form;
                self.progress.clear();
                self.error = format!("restore failed: {e}");
                false
            }
        }
    }
}

impl Default for OnboardingRestoreVm {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OnboardingRestoreVm {
    /// Closed lane: the words, passphrase and vault password are never
    /// printed (AGENTS rule 8).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnboardingRestoreVm")
            .field("step", &self.step)
            .field("name", &self.name)
            .field("word_count_sel", &self.word_count_sel)
            .field("words", &format!("<{} words>", self.word_count_typed()))
            .field("words_ok", &self.words_ok)
            .field("passphrase", &"<redacted>")
            .field("now", &self.now)
            .field("birthday_sel", &self.birthday_sel)
            .field("mode", &self.mode)
            .field("word_error", &self.word_error)
            .field("error", &self.error)
            .field("created", &self.created)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm_with_phrase(phrase: &str) -> OnboardingRestoreVm {
        let mut vm = OnboardingRestoreVm::new();
        vm.words_edited(phrase);
        vm
    }

    /// The injected clock for the range tests (P5-A2-2-F1 decision 4).
    const NOW: Month = Month {
        year: 2026,
        month: 11,
    };

    #[test]
    fn birthday_unknown_is_none() {
        assert_eq!(birthday_unix(0, NOW), None);
        assert_eq!(birthday_unix(-1, NOW), None);
        // past the end of NOW's range (November 2026 → 70 month rows)
        assert_eq!(birthday_unix(month_count(NOW) + 1, NOW), None);
    }

    #[test]
    fn birthday_month_gives_day_before_first() {
        // November 2026 (sel 1, the current month) → 2026-10-31 00:00 UTC
        assert_eq!(birthday_unix(1, NOW), Some(1_793_404_800));
        // May 2023 (sel 43) → 2023-04-30 00:00 UTC (day before the 1st)
        assert_eq!(birthday_unix(43, NOW), Some(1_682_812_800));
        // March 2024 (sel 33) → 2024-02-29 00:00 UTC (leap day before the 1st)
        assert_eq!(birthday_unix(33, NOW), Some(1_709_164_800));
        // February 2024 (sel 34) → 2024-01-31 00:00 UTC
        assert_eq!(birthday_unix(34, NOW), Some(1_706_659_200));
        // December 2025 (sel 12) → 2025-11-30 00:00 UTC
        assert_eq!(birthday_unix(12, NOW), Some(1_764_460_800));
        // February 2021 (sel 70, the genesis month) → 2021-01-31 00:00 UTC
        assert_eq!(birthday_unix(70, NOW), Some(1_612_051_200));
    }

    #[test]
    fn picker_starts_at_genesis_and_ends_at_now() {
        // The range starts at the genesis month (February 2021) and ends at
        // the current month (November 2026) — decision 1.
        let labels = month_labels(NOW);
        assert_eq!(labels[0], "I don't know");
        assert_eq!(labels[1], "November 2026");
        assert_eq!(*labels.last().unwrap(), "February 2021");
        assert_eq!(labels.len(), month_count(NOW) as usize + 1);
        assert_eq!(month_count(NOW), 70);
    }

    #[test]
    fn picker_is_newest_first_across_years() {
        // Newest month first (decision 2), wrapping across a year boundary.
        let now = Month {
            year: 2026,
            month: 1,
        };
        let labels = month_labels(now);
        assert_eq!(
            &labels[1..=3],
            ["January 2026", "December 2025", "November 2025"]
        );
        assert_eq!(*labels.last().unwrap(), "February 2021");
    }

    #[test]
    fn a_2021_month_maps_to_the_right_unix() {
        // Pre-fix the picker stopped at December 2025, so a 2021 wallet's
        // earliest offered month scanned too late. Now the 2021 months map
        // to the right Unix values (decision 4).
        assert_eq!(birthday_unix(70, NOW), Some(1_612_051_200)); // Feb 2021 → 2021-01-31
        assert_eq!(birthday_unix(69, NOW), Some(1_614_470_400)); // Mar 2021 → 2021-02-28
        // January 2023 (sel 47) → 2022-12-31 00:00 UTC (the old sel-1 value
        // stays reachable, at its newest-first index).
        assert_eq!(birthday_unix(47, NOW), Some(1_672_444_800));
    }

    #[test]
    fn vm_uses_the_injected_now() {
        let mut vm = OnboardingRestoreVm::with_now(NOW);
        assert_eq!(vm.now(), NOW);
        assert_eq!(vm.month_labels()[1], "November 2026");
        vm.birthday_selected(70); // February 2021 (the last row)
        assert_eq!(vm.birthday_sel(), 70);
        assert_eq!(vm.birthday_unix(), Some(1_612_051_200));
        vm.birthday_selected(71); // past the end — ignored
        assert_eq!(vm.birthday_sel(), 70);
        vm.birthday_selected(0); // "I don't know"
        assert_eq!(vm.birthday_unix(), None);
    }

    #[test]
    fn days_from_civil_sanity() {
        assert_eq!(days_from_civil(1970, 1, 1) * 86_400, 0);
        assert_eq!(days_from_civil(2000, 1, 1) * 86_400, 946_684_800);
        assert_eq!(days_from_civil(2024, 2, 29) * 86_400, 1_709_164_800);
    }

    #[test]
    fn civil_from_days_roundtrip() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2000, 1, 1),
            (2021, 2, 26), // mainnet genesis day (chainparams.cpp:238)
            (2024, 2, 29), // leap day
            (2026, 11, 10),
        ] {
            let days = days_from_civil(i64::from(y), i64::from(m), i64::from(d));
            assert_eq!(
                civil_from_days(days),
                (i64::from(y), i64::from(m), i64::from(d))
            );
        }
    }

    #[test]
    fn word_counter_tracks_typing() {
        let mut vm = OnboardingRestoreVm::new();
        vm.words_edited("abandon");
        assert_eq!(vm.word_counter(), "1 of 12 words");
        vm.words_edited("abandon ability able");
        assert_eq!(vm.word_counter(), "3 of 12 words");
        vm.word_count_selected(24);
        assert_eq!(vm.word_counter(), "3 of 24 words");
        vm.word_count_selected(12);
        assert_eq!(vm.word_counter(), "3 of 12 words");
    }

    #[test]
    fn too_many_words_points_at_the_toggle() {
        let mut vm = OnboardingRestoreVm::new();
        vm.words_edited("abandon ".repeat(24).trim_end());
        assert!(
            vm.word_error().contains("switch to 24"),
            "{}",
            vm.word_error()
        );
        assert!(!vm.words_ok());
    }

    #[test]
    fn bad_word_names_its_position() {
        // 12 words, the 5th (index 4) off-vocabulary → "word 5".
        let mut words = ["abandon"; 12];
        words[4] = "quux";
        let mut vm = vm_with_phrase(&words.join(" "));
        let generation = vm.begin_check().expect("a full phrase is checkable");
        vm.apply_check_words(generation, Err(WordError::Unknown { position: 4 }));
        assert_eq!(vm.word_error(), "word 5 isn't in the list");
        assert!(!vm.words_ok());
    }

    #[test]
    fn bad_checksum_is_said_at_the_end() {
        // All 12 words real, checksum invalid.
        let mut vm = vm_with_phrase("abandon ".repeat(12).trim_end());
        let generation = vm.begin_check().expect("a full phrase is checkable");
        vm.apply_check_words(generation, Err(WordError::Checksum));
        assert!(vm.word_error().contains("checksum"));
        assert!(!vm.words_ok());
    }

    #[test]
    fn valid_phrase_marks_ok() {
        // The BIP39 test-vector 12-word phrase.
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = vm_with_phrase(phrase);
        let generation = vm.begin_check().expect("a full phrase is checkable");
        vm.apply_check_words(generation, Ok(()));
        assert!(vm.words_ok());
        assert_eq!(vm.word_error(), "");
        assert_eq!(vm.word_counter(), "all 12 words valid");
    }

    #[test]
    fn stale_check_result_is_dropped() {
        let mut vm = OnboardingRestoreVm::new();
        vm.words_edited("abandon ".repeat(12).trim_end());
        let generation = vm.begin_check().expect("first check");
        // The user edits again BEFORE the first result lands.
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        vm.words_edited(phrase);
        vm.apply_check_words(generation, Err(WordError::Checksum)); // stale generation
        assert!(vm.word_error().is_empty(), "stale result must not stick");
        assert!(!vm.words_ok());
    }

    #[test]
    fn restore_result_after_cancel_is_dropped() {
        let mut vm = vm_with_phrase(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        );
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.begin_restore("main", "pw-12345", "pw-12345", "")
            .expect("submit");
        assert!(vm.cancel_restore());
        // The Core may finish the vault work after the cancel: the result
        // must not route the app anywhere (the form owns the UI again).
        assert!(!vm.apply_restore(Ok(WalletInfo {
            name: "main".to_string(),
            created_at: 0,
            words: None,
            xpub: None,
            warnings: Vec::new(),
        })));
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.created());
        // P5-FX-014: the cancel wiped the phrase (the stale-result guard is
        // the point of this test — the wipe is a side effect of the cancel).
        assert_eq!(vm.word_count_typed(), 0, "the words were cleared on cancel");
        assert!(!vm.words_ok());
    }

    #[test]
    fn begin_restore_validates_the_form() {
        let mut vm = OnboardingRestoreVm::new();
        // empty everything: name + password flagged (two empty fields don't
        // "mismatch", so the confirm error stays clear)
        assert!(vm.begin_restore("", "", "", "").is_none());
        assert!(!vm.name_error().is_empty());
        assert!(!vm.password_error().is_empty());
        assert!(vm.confirm_error().is_empty());
        assert_eq!(vm.step(), Step::Form);
        // name + password, but no valid words
        vm.begin_restore("main", "pw-12345", "pw-12345", "");
        assert!(vm.name_error().is_empty());
        assert!(vm.password_error().is_empty());
        assert!(vm.confirm_error().is_empty());
        assert!(!vm.words_ok());
        assert!(
            vm.begin_restore("main", "pw-12345", "pw-12345", "")
                .is_none()
        );
        // mismatched confirm
        vm.begin_restore("main", "pw-12345", "other", "");
        assert!(!vm.confirm_error().is_empty());
        assert!(vm.begin_restore("main", "pw-12345", "other", "").is_none());
    }

    #[test]
    fn begin_restore_builds_the_request() {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = OnboardingRestoreVm::with_now(NOW);
        vm.words_edited(phrase);
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.birthday_selected(34); // February 2024 (newest-first index from November 2026)
        vm.mode_selected(1); // Fast
        let req = vm
            .begin_restore("restore-main", "pw-12345", "pw-12345", "pass-phrase")
            .expect("valid form submits");
        assert_eq!(req.name, "restore-main");
        assert_eq!(req.words.as_str(), phrase);
        assert_eq!(req.birthday, Some(1_706_659_200));
        assert!(req.fast);
        assert_eq!(
            req.passphrase.as_deref().map(|s| s.as_str()),
            Some("pass-phrase")
        );
        assert_eq!(vm.step(), Step::Restoring);
        assert!(vm.restore_in_flight());
        // a second submit while in flight is refused
        assert!(
            vm.begin_restore("x-1", "pw-12345", "pw-12345", "")
                .is_none()
        );
    }

    #[test]
    fn cancel_wipes_the_phrase() {
        // P5-FX-014 (Fable 014): cancel clears the words + passphrase — a
        // stale `words_ok` must not let a resubmit ride on hidden words.
        // The form submits again once the phrase is re-typed and re-checked.
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = vm_with_phrase(phrase);
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        assert!(vm.begin_restore("m", "pw-12345", "pw-12345", "").is_some());
        assert!(vm.cancel_restore());
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.restore_in_flight());
        assert!(vm.error().contains("cancelled"));
        // the phrase and its validation are gone
        assert_eq!(vm.word_count_typed(), 0);
        assert!(!vm.words_ok());
        // a resubmit without the words is refused
        assert!(vm.begin_restore("m", "pw-12345", "pw-12345", "").is_none());
        // and the form can submit again once the words are back and checked
        vm.words_edited(phrase);
        let check_gen = vm.begin_check().expect("a full phrase is checkable");
        vm.apply_check_words(check_gen, Ok(()));
        assert!(vm.begin_restore("m", "pw-12345", "pw-12345", "").is_some());
    }

    #[test]
    fn apply_restore_failure_returns_to_form() {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = vm_with_phrase(phrase);
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        assert!(vm.begin_restore("m", "pw-12345", "pw-12345", "").is_some());
        assert!(!vm.apply_restore(Err(CoreError::NotStarted)));
        assert_eq!(vm.step(), Step::Form);
        assert!(vm.error().contains("restore failed"));
        assert!(vm.words_ok(), "the words must survive a failed restore");
    }

    #[test]
    fn debug_never_prints_the_secrets() {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = vm_with_phrase(phrase);
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        assert!(
            vm.begin_restore(
                "secret-name",
                "hunter2-pass-9",
                "hunter2-pass-9",
                "zaphod-pass-7"
            )
            .is_some(),
            "the form must submit so the secrets are held"
        );
        let dbg = format!("{vm:?}");
        for secret in ["abandon", "hunter2-pass-9", "zaphod-pass-7"] {
            assert!(!dbg.contains(secret), "Debug leaked {secret:?}: {dbg}");
        }
        assert!(
            dbg.contains("secret-name"),
            "the (non-secret) name may print"
        );
    }
}
