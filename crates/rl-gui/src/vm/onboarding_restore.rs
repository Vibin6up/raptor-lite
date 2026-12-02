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
//! (the default since P6-X63b, the owner, 11-27) restarts it with the
//! Electrum fast path on (decision 2 — `fast_restore_config` in
//! `vm/mod.rs`) and creates the wallet on the new Core before its startup
//! runs, so the startup's Scan phase takes the fast path. Progress
//! (P6-UI2g): the restoring step shows a centred block — phase title, bar,
//! blocks / ETA / peers lines — filled from the real `Sync` numbers
//! (`sync_progress` + `restore_lines`, P5-FX-020c) and the runtime step
//! (P6-F014b, as `vm/home.rs` reads it); once the vault exists the screen
//! stays up until the block scan BEGINS (P6-X118: the headers, and in Fast
//! the Electrum check, are its whole work) and Home shows the scan.
//! Cancel PAUSES the scan through
//! `LiveDriver::cancel_scan` (never the shutdown flag — P5-FX-004b): once
//! the vault exists it KEEPS the wallet (the UI converges on it: Home + the
//! "Scan paused — Resume" banner, the owner D5); before that it returns to
//! the form — the words + passphrase fields clear with it (P5-FX-014).

use super::messages::{self, WalletSetup};
use super::password_checklist::{self, PasswordChecklist};
use super::scan_steps::{FirstSync, StepRow};
use rl_core::api::{
    CoreError, RestoreSource, RestoreWallet, SecretString, SyncPhase, SyncProgress, WalletInfo,
    WordError,
};
use rl_core::spv::FastRestoreStatus;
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

/// What a Cancel did (P5-FX-004b, Fable 004 item a — the owner D5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// No restore was in flight — nothing to cancel.
    None,
    /// Cancelled before the vault exists: the form came back (words
    /// wiped, as before). The caller pauses the scan anyway — it is
    /// checked at the first batch, and there may not be a scan yet.
    PreVault,
    /// Cancelled once the vault exists: the wallet is KEPT. The caller
    /// mirrors Core's unlock state in the lock VM, routes Home and raises
    /// the "Scan paused — Resume" banner (the scan stays paused until
    /// Resume, `LiveDriver::resume_scan`).
    PostVault,
}

/// What applying a restore result did (P5-FX-004b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// Dropped: a stale failure, or no flight. The form owns the UI (the
    /// error is set on the VM where it applies).
    None,
    /// The vault was created and the first scan still runs: the restore
    /// screen STAYS UP — the real progress line + Cancel (P5-FX-020c
    /// numbers) — until the scan reaches steady state.
    ScanRunning,
    /// A cancel already returned the form and the wallet arrived anyway:
    /// the UI converges on the EXISTING wallet (the AppVm mirrors the
    /// unlock, routes Home and shows the paused banner — the cancel
    /// paused the scan, and Resume continues it).
    PausedConverge,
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
        format!(
            "{} {}",
            crate::i18n::tr(MONTH_NAMES[(self.month - 1) as usize]),
            self.year
        )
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
    let mut out = vec![crate::i18n::tr("I don't know").into_owned()];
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
    /// P6-V20: the live password checklist.
    checklist: PasswordChecklist,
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
    /// Field-level word error ("Word 5 isn't in the list" / checksum).
    word_error: String,
    /// The live counter line ("5 of 12 words" / "All 12 words valid").
    word_counter: String,
    /// The month the picker covers THROUGH (the clock at form open —
    /// P5-A2-2-F1): every month from `Month::GENESIS` to `now`.
    now: Month,
    /// Picker selection: 0 = "I don't know", 1.. = a month (newest first).
    birthday_sel: i32,
    mode: Mode,
    restore_in_flight: bool,
    /// The created wallet's first sync is on this screen (progress line +
    /// Cancel up — P5-FX-004b item 2). Set when the vault result lands with
    /// the screen still up; cleared when the block scan begins (P6-X118:
    /// route on) or a cancel leaves the screen.
    scan_in_progress: bool,
    error: String,
    /// The restoring step's phase title (P6-UI2g: "Downloading headers" /
    /// "Scanning blocks" / "Starting", the runtime step text, or the pill's
    /// retry / incomplete words — `restore_lines`).
    progress_title: String,
    /// Bar fill fraction height / target, clamped to 0..=1 (`restore_lines`).
    bar_fraction: f64,
    /// The bar is up while the target height is known (target > 0).
    bar_visible: bool,
    /// "Block 412,000 of 1,475,836" (grouped digits; no "of" at target 0).
    blocks_line: String,
    /// The peers line ("6 peers" / "1 peer").
    peers_line: String,
    /// The restoring step's step list, bar and time left (P6-X63b, P6-X118).
    first: FirstSync,
    created: bool,
}

impl OnboardingRestoreVm {
    /// A fresh form: 12-word default, "I don't know" birthday, Fast mode
    /// (P6-X63b, the owner, 11-27: "they will prefer the speed of electrum and
    /// they should be steered to it"); the picker range ends at the current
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
            checklist: PasswordChecklist::default(),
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
            mode: Mode::Fast,
            restore_in_flight: false,
            scan_in_progress: false,
            error: String::new(),
            progress_title: String::new(),
            bar_fraction: 0.0,
            bar_visible: false,
            blocks_line: String::new(),
            peers_line: String::new(),
            first: FirstSync::new(true),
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

    /// P6-X63b: the restoring step's rows (empty outside the step).
    #[must_use]
    pub fn step_rows(&self) -> Vec<StepRow> {
        if self.step == Step::Restoring {
            self.first.rows()
        } else {
            Vec::new()
        }
    }

    /// P6-X63b: the "using the peer-to-peer network instead" line ("" when
    /// Fast reached its servers, or for Private).
    #[must_use]
    pub fn note_line(&self) -> &'static str {
        if self.step == Step::Restoring {
            self.first.note_line()
        } else {
            ""
        }
    }

    /// P6-X118: this restore's Fast pick reached no Electrum server (it
    /// outlives the screen).
    #[must_use]
    pub const fn fell_back_unreachable(&self) -> bool {
        self.first.unreachable()
    }

    /// P6-X151: why this restore's Fast pick runs on the peer-to-peer network
    /// after all ("" = it does not; it outlives the screen).
    #[must_use]
    pub const fn fallback_line(&self) -> &'static str {
        self.first.note_line()
    }

    /// P6-X151: Core's warning said why, while the screen is up.
    pub fn note_fallback(&mut self, line: &'static str) {
        if self.step == Step::Restoring {
            self.first.note_reason(line);
        }
    }

    /// P6-X63b: the restore runs P2P only after all (a Fast pick with no
    /// startup config to restart on): the step list is the Private one.
    pub fn scan_as_private(&mut self) {
        self.first = FirstSync::new(false);
    }

    /// Test seam: the clock of the time left (`None` = the real one).
    pub fn set_time_ms(&mut self, ms: Option<i64>) {
        self.first.set_time_ms(ms);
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

    /// The cost line under the birthday picker for the "I don't know
    /// (full history)" pick (P5-FX-004b item 3 — the owner D3): the option
    /// itself says what full-history scanning costs. Empty for a picked
    /// month (the birthday bounds the scan — no cost line needed).
    #[must_use]
    pub fn birthday_hint(&self) -> std::borrow::Cow<'static, str> {
        // P6-X136 item 3: "scans from the first block" is only true in Private
        // mode — while Fast is selected the line stays empty (it follows the
        // mode choice, not just the "I don't know" row).
        if self.birthday_sel == 0 && self.mode == Mode::Private {
            crate::i18n::tr(
                "Scans from the first block: about 118 MB of headers and roughly 40 minutes.",
            )
        } else {
            "".into()
        }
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

    /// The first scan of a created wallet is still running on this screen
    /// (the progress line + Cancel are up — P5-FX-004b item 2).
    pub fn scan_in_progress(&self) -> bool {
        self.scan_in_progress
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

    /// The restoring step's title (P6-UI2g: the old "Restoring…" line
    /// became the title of the centred block).
    pub fn progress(&self) -> &str {
        &self.progress_title
    }

    /// The restoring step's phase title (P6-UI2g).
    pub fn progress_title(&self) -> &str {
        &self.progress_title
    }

    /// The bar's fill fraction (0..=1; meaningful while [`Self::bar_visible`]).
    pub fn bar_fraction(&self) -> f64 {
        self.bar_fraction
    }

    /// The running step's bar is up ([`FirstSync::bar`]).
    pub fn bar_visible(&self) -> bool {
        self.bar_visible
    }

    /// The blocks line ("Block 412,000 of 1,475,836"; grouped digits).
    pub fn blocks_line(&self) -> &str {
        &self.blocks_line
    }

    /// The header download's time left ("" = hidden; P6-X118).
    pub fn eta_line(&self) -> String {
        if self.step == Step::Restoring {
            self.first.time_line()
        } else {
            String::new()
        }
    }

    /// The peers line ("6 peers" / "1 peer").
    pub fn peers_line(&self) -> &str {
        &self.peers_line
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
            crate::i18n::tr("You've typed 24 words — switch to 24 above").to_string()
        } else if n == 12 && self.word_count_sel == 24 {
            crate::i18n::tr("You've typed 12 words — switch to 12 above (or keep typing)")
                .to_string()
        } else {
            crate::i18n::tr_args(
                "This restore takes {} words — you've typed {}",
                &[&self.word_count_sel.to_string(), &n.to_string()],
            )
        }
    }

    fn refresh_word_counter(&mut self) {
        let n = self.word_count_typed();
        let sel = self.word_count_sel;
        self.word_counter = if n == 0 {
            String::new()
        } else if n < sel {
            crate::i18n::tr_args("{} of {} words", &[&n.to_string(), &sel.to_string()])
        } else if n > sel {
            crate::i18n::tr_args("{} words", &[&n.to_string()])
        } else if self.words_ok {
            crate::i18n::tr_args("All {} words valid", &[&sel.to_string()])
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
            Err(e) => {
                self.words_ok = false;
                self.word_error = word_error_text(&e);
            }
        }
        self.refresh_word_counter();
    }

    /// The live password checklist (P6-V20: rl-core's rule on every edit).
    #[must_use]
    pub const fn checklist(&self) -> &PasswordChecklist {
        &self.checklist
    }

    /// The password or the name field was edited: judge the password again
    /// with rl-core's rule (P6-V20).
    pub fn password_edited(&mut self, password: &str, name: &str) {
        self.checklist.edited(password, name);
        // P6-X121: a standing error goes when its field is right.
        if super::onboarding_create::name_error_for(name).is_none() {
            self.name_error.clear();
        }
        if self.checklist.ok() {
            self.password_error.clear();
        }
    }

    /// P6-X121: the repeat field lost the focus: it says its mismatch there,
    /// not only on the submit (an empty field has nothing to say yet).
    pub fn confirm_blurred(&mut self, password: &str, confirm: &str) {
        if !confirm.is_empty() {
            self.judge_confirm(password, confirm);
        }
    }

    fn judge_confirm(&mut self, password: &str, confirm: &str) {
        self.confirm_error = if password == confirm {
            String::new()
        } else {
            crate::i18n::tr("The passwords don't match").into_owned()
        };
    }

    /// P6-X121: the password or the repeat field was edited: a stale
    /// mismatch goes (the next blur or submit says it again).
    pub fn confirm_edited(&mut self) {
        self.confirm_error.clear();
    }

    /// The password field was cleared (leaving the screen, a result).
    pub fn clear_checklist(&mut self) {
        self.checklist.clear();
        // P6-X121: errors about the emptied fields go with them.
        self.name_error.clear();
        self.password_error.clear();
        self.confirm_error.clear();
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
            self.password_error = crate::i18n::tr("Choose a password").to_string();
        } else {
            // P6-V20: Core's rule (the button is disabled until it passes).
            self.password_error =
                password_checklist::problem_message(password, name).unwrap_or_default();
        }
        self.judge_confirm(password, confirm);
        if !self.words_ok {
            if self.word_error.is_empty() {
                self.word_error = crate::i18n::tr("Enter a valid 12 or 24 word phrase").to_string();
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
            // P6-UI2g: seed the block with the idle lines ("Starting"
            // title, no bar, zero lines) until the first real `Sync`.
            self.apply_lines(Self::placeholder_lines());
            self.first = FirstSync::new(self.mode == Mode::Fast);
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

    /// The lines shown between the restore click and the first real
    /// `Sync` (P6-UI2g): the idle title, no bar, zero lines.
    fn placeholder_lines() -> RestoreLines {
        idle_lines()
    }

    /// Apply one mapped line-set to the mirrors (P6-UI2g).
    fn apply_lines(&mut self, l: RestoreLines) {
        self.progress_title = l.title;
        self.bar_fraction = l.bar_fraction;
        self.bar_visible = l.bar_visible;
        self.blocks_line = l.blocks;
        self.peers_line = l.peers;
    }

    /// Clear the restoring step's lines (the end and cancel paths).
    fn clear_progress_lines(&mut self) {
        self.progress_title.clear();
        self.bar_fraction = 0.0;
        self.bar_visible = false;
        self.blocks_line.clear();
        self.peers_line.clear();
    }

    /// A real `Sync` reached the app (AppVm forwards the `UiFlush`):
    /// drives the restoring step's lines from the numbers (P6-UI2g) — the
    /// phase title, the bar, the blocks / time left / peers lines — via
    /// `restore_lines` (the retry / incomplete words mirror
    /// `format::sync_pill`'s verbatim; the step text is P6-F014b's slot,
    /// read as `vm/home.rs` does). Once the wallet exists
    /// (`scan_in_progress`) the screen routes on when the block scan begins
    /// — returns `true` on that tick (the AppVm routes services, then Home;
    /// P5-FX-004b item 2, P6-X118).
    pub fn sync_progress(&mut self, p: &SyncProgress) -> bool {
        self.sync_progress_in(p, &ScanContext::read())
    }

    /// [`Self::sync_progress`] with what Core is doing beside the numbers
    /// given (P6-X60; the seam for tests — the live path reads rl-core's
    /// slots). The screen is over when the scan has begun, or (a wallet with
    /// nothing to scan) on [`first_scan_settled`].
    pub fn sync_progress_in(&mut self, p: &SyncProgress, ctx: &ScanContext) -> bool {
        if self.step != Step::Restoring {
            return false;
        }
        self.first.update(p, ctx);
        let mut lines = scan_lines(p, ctx);
        (lines.bar_visible, lines.bar_fraction) = self.first.bar(&lines);
        self.apply_lines(lines);
        if self.scan_in_progress && (self.first.began() || first_scan_settled(p, ctx)) {
            self.scan_in_progress = false;
            self.step = Step::Done;
            self.clear_progress_lines();
            true
        } else {
            false
        }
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

    /// Cancel fired (the Cancel button on the restoring step).
    ///
    /// P5-FX-004b, Fable 004 item a — the owner D5: the scan PAUSES, it is
    /// not shut down (the caller routes through `LiveDriver::cancel_scan`,
    /// never the shutdown flag). Once the vault exists the wallet is KEPT
    /// (`PostVault`) — the AppVm mirrors Core's unlock state, routes Home
    /// and raises the "Scan paused — Resume" banner. Before the vault
    /// exists the form comes back, exactly as before (`PreVault`).
    /// P5-FX-014 (Fable 014): the words and passphrase fields are
    /// CLEARED on cancel either way (the password stays — only the secret
    /// word material wipes).
    pub fn cancel_restore(&mut self) -> CancelOutcome {
        if self.step != Step::Restoring {
            return CancelOutcome::None;
        }
        if self.scan_in_progress {
            // The vault exists: keep it (D5). The screen leaves through
            // the AppVm (unlock mirror + Home + the paused banner); the
            // form state resets to a clean form in case the screen is
            // revisited.
            self.scan_in_progress = false;
            self.step = Step::Form;
            self.clear_progress_lines();
            self.error.clear();
            self.wipe_words();
            return CancelOutcome::PostVault;
        }
        // Before the vault exists: return to the form, as before.
        self.step = Step::Form;
        self.restore_in_flight = false;
        self.clear_progress_lines();
        self.wipe_words();
        self.error = crate::i18n::tr("Restore cancelled — your words were cleared").to_string();
        CancelOutcome::PreVault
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

    /// The `restore_wallet` result (P5-FX-004b): an `Ok` ALWAYS converges
    /// the UI on the wallet Core created — even when a cancel already
    /// returned the form. The old drop-on-stale left a live wallet behind
    /// (the next restore then hit "a wallet already exists").
    ///
    /// - in-flight `Ok` → [`RestoreOutcome::ScanRunning`]: the screen
    ///   stays up through the first scan (progress line + Cancel);
    /// - stale `Ok` (a cancel already returned the form) →
    ///   [`RestoreOutcome::PausedConverge`]: the AppVm mirrors the unlock,
    ///   routes Home and shows the paused banner (the cancel paused the
    ///   scan; Resume continues it);
    /// - `Err` → the form comes back with the error, as before
    ///   ([`RestoreOutcome::None`]).
    ///
    /// Clears the secrets either way (mirrors `onboarding_create::apply_create`).
    pub fn apply_restore(&mut self, res: Result<WalletInfo, CoreError>) -> RestoreOutcome {
        let in_flight = self.restore_in_flight;
        self.restore_in_flight = false;
        self.password.clear();
        self.passphrase.clear();
        match res {
            Ok(_info) => {
                // The vault exists in Core — converge the UI on it.
                self.created = true;
                self.error.clear();
                if in_flight {
                    // The screen is still up: keep it until the block scan
                    // begins — the real progress line + Cancel (P5-FX-020c
                    // numbers, P5-FX-004b item 2, P6-X118).
                    self.step = Step::Restoring;
                    self.scan_in_progress = true;
                    self.first.wallet_exists();
                    if self.progress_title.is_empty() {
                        self.apply_lines(Self::placeholder_lines());
                    }
                    RestoreOutcome::ScanRunning
                } else {
                    // A cancel already returned the form (words wiped);
                    // the wallet arrived anyway: the AppVm mirrors the
                    // unlock, routes Home and shows the paused banner
                    // (P5-FX-004b, the owner D5).
                    self.step = Step::Form;
                    self.clear_progress_lines();
                    RestoreOutcome::PausedConverge
                }
            }
            Err(e) => {
                self.step = Step::Form;
                self.clear_progress_lines();
                // Kind-only log: a restore error must never carry the words.
                self.error = messages::wallet_setup_failed(WalletSetup::Restore, &e);
                RestoreOutcome::None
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

/// What Core is doing beside the `SyncProgress` numbers (P6-X60), read
/// from rl-core's process slots when a `Sync` lands: the long-step label
/// (P6-F014b), the growth rescan's pass (2 and up) and a running header
/// extension's `(fetched, total)` headers. Both first-scan screens (restore
/// and import) map it with the numbers ([`scan_lines`]) and hold their
/// settle while any of it is going on ([`first_scan_settled`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanContext {
    /// The step slot ("checking 3 withheld transactions", …).
    pub step: Option<String>,
    /// The growth rescan's pass number (2 and up) while one runs.
    pub pass: Option<u32>,
    /// The header extension's `(fetched, total)` headers while one runs.
    pub extension: Option<(u64, u64)>,
    /// P6-X63b: the startup fast restore's status (`None` before it ran).
    pub fast: Option<FastRestoreStatus>,
    /// P6-X113: the fast restore's `(payments proven, payments listed)`
    /// (`None` while no server has listed one); read it through
    /// [`Self::checking`].
    pub payments: Option<(u64, u64)>,
}

/// P6-X118: Core's "checking 114 withheld transactions", in plain words.
pub const WITHHELD_WORDS: &str = "Checking a few blocks once more";

/// P6-X113: how full the Electrum step's bar gets while the servers are
/// still being asked: the last payment proven is not the end of the step
/// (the cross-check and the booking follow).
const CHECKING_FULL: f64 = 0.99;

impl ScanContext {
    /// The live slots (rl-core's `spv_sync_step` / `spv_scan_pass` /
    /// `spv_header_extension`).
    #[must_use]
    pub fn read() -> Self {
        Self {
            step: rl_core::spv::spv_sync_step(),
            pass: rl_core::spv::spv_scan_pass(),
            extension: rl_core::spv::spv_header_extension(),
            fast: rl_core::spv::spv_fast_restore_status(),
            payments: rl_core::spv::spv_fast_restore_progress(),
        }
    }

    /// P6-X113: the payment counter of a running Electrum exchange, once a
    /// server has listed any: `(proven, listed)`, proven never above listed.
    #[must_use]
    pub fn checking(&self) -> Option<(u64, u64)> {
        self.payments
            .filter(|&(_, total)| total > 0 && self.fast == Some(FastRestoreStatus::Asking))
            .map(|(done, total)| (done.min(total), total))
    }

    /// The fill of the Electrum step's bar, below 1 while the exchange runs.
    #[must_use]
    pub fn checking_fraction(&self) -> Option<f64> {
        self.checking()
            .map(|(done, total)| (done as f64 / total as f64).min(CHECKING_FULL))
    }

    /// The Electrum step's detail line ("Checking payment 1,200 of 3,815").
    #[must_use]
    pub fn checking_line(&self) -> Option<String> {
        self.checking().map(|(done, total)| {
            let done = super::format::group_digits(done);
            let total = super::format::group_digits(total);
            crate::i18n::tr_args("Checking payment {} of {}", &[&done, &total])
        })
    }

    /// The step's words for the line `p` (P6-X118). The check that runs in
    /// between (withheld transactions) has none while a scan pass runs: it
    /// came and went with every batch, and the scan is what is happening. A
    /// step that IS the pass (the peer search, a re-check's label) keeps its
    /// words, and so does the full-block read after the scan (P6-X123).
    #[must_use]
    pub fn step_words(&self, p: &SyncProgress) -> Option<String> {
        let step = self.step.as_deref().filter(|s| !s.is_empty())?;
        let withheld = step.contains("withheld transaction");
        let in_pass =
            self.pass.is_some() || (p.phase == SyncPhase::Scanning && p.height < p.target_height);
        if withheld && in_pass {
            return None;
        }
        Some(if withheld {
            crate::i18n::tr(WITHHELD_WORDS).into_owned()
        } else {
            super::sync_bar::capitalize_first(&crate::i18n::tr_dyn(step))
        })
    }

    /// Core is in the middle of something the numbers do not show.
    fn busy(&self) -> bool {
        self.step.as_deref().is_some_and(|s| !s.is_empty())
            || self.pass.is_some()
            || self.extension.is_some()
            || self.fast == Some(FastRestoreStatus::Asking)
    }
}

/// The restoring step's line-set for one `SyncProgress` (P6-UI2g): the
/// phase title, the bar state, and the blocks / peers lines. The
/// retry and uncovered words reuse the Home sync pill's wording
/// (`format::sync_pill`) verbatim — the "Restoring…" prefix goes.
#[derive(Clone, Debug, PartialEq)]
pub struct RestoreLines {
    /// "Downloading headers" / "Scanning blocks" / "Starting" / "Finishing
    /// up", the runtime step text (first char uppercased), "Retrying in
    /// 45 s", or the uncovered-range phase's words ("Downloading older
    /// headers", P6-X135 — the Home pill keeps its "incomplete: …"
    /// wording); P6-X60: "Pass 2: checking again for spent coins and new
    /// addresses" (a growth rescan: the first pass booked a coin, whose
    /// spends need a second look, or found a new address).
    pub title: String,
    /// Bar fill fraction height / target (a header extension's fetched /
    /// total), clamped to 0..=1.
    pub bar_fraction: f64,
    /// The bar is up while the target height is known (target > 0) or a
    /// header extension runs; while the Electrum servers are asked, once
    /// the payments are counted.
    pub bar_visible: bool,
    /// "Block 412,000 of 1,475,836" (grouped digits; "Block 412,000" while
    /// the target is 0; "" while the done height is 0, P6-X135); "Header
    /// 12,000 of 400,000" during an extension; "Checking payment 1,200 of
    /// 3,815" during the Electrum exchange.
    pub blocks: String,
    /// "6 peers" / "1 peer".
    pub peers: String,
}

/// The lines shown between the submit and the first real `Sync` (P6-UI2g;
/// shared with the import screen, P6-X60): the idle title, no bar, zero
/// lines.
#[must_use]
pub(crate) fn idle_lines() -> RestoreLines {
    restore_lines(
        &SyncProgress {
            phase: SyncPhase::Idle,
            height: 0,
            target_height: 0,
            peers: 0,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        },
        None,
    )
}

/// Map one `SyncProgress` (+ the runtime step text, P6-F014b) into the
/// restoring step's lines (P6-UI2g) — [`scan_lines`] with only the step.
#[must_use]
pub fn restore_lines(p: &SyncProgress, step: Option<&str>) -> RestoreLines {
    scan_lines(
        p,
        &ScanContext {
            step: step.map(str::to_owned),
            ..ScanContext::default()
        },
    )
}

/// Map one `SyncProgress` and what Core is doing beside it (P6-X60) into
/// the first-scan screens' lines (P6-UI2g). Title priority mirrors
/// `format::sync_pill`: a retry is urgent, then a header extension (its
/// own bar and count: the scan numbers cannot move meanwhile), then the
/// step ("Reading 2,638 blocks for futures and assets"), then the growth
/// rescan's pass, then an uncovered range, then the phase.
#[must_use]
pub fn scan_lines(p: &SyncProgress, ctx: &ScanContext) -> RestoreLines {
    let height = u64::from(p.height);
    let target = u64::from(p.target_height);
    let mut bar_visible = target > 0;
    let mut bar_fraction = if bar_visible {
        (height as f64 / target as f64).min(1.0)
    } else {
        0.0
    };
    let mut blocks = if height == 0 {
        // P6-X135: no "Block 0" / "Block 0 of N" while the done height is
        // 0 — the space it takes stays, so nothing jumps.
        String::new()
    } else if bar_visible {
        let height = super::format::group_digits(height);
        let target = super::format::group_digits(target);
        crate::i18n::tr_args("Block {} of {}", &[&height, &target])
    } else {
        crate::i18n::tr_args("Block {}", &[&super::format::group_digits(height)])
    };
    let peers = if p.peers == 1 {
        crate::i18n::tr("1 peer").to_string()
    } else {
        crate::i18n::tr_args("{} peers", &[&p.peers.to_string()])
    };
    // P6-X60: a header extension owns the bar and the count while it runs
    // (the store goes down to the wallet's start before the scan can).
    let extension = ctx.extension.filter(|&(_, total)| total > 0);
    if let Some((done, total)) = extension {
        bar_visible = true;
        bar_fraction = (done as f64 / total as f64).min(1.0);
        let done = super::format::group_digits(done.min(total));
        let total = super::format::group_digits(total);
        blocks = crate::i18n::tr_args("Header {} of {}", &[&done, &total]);
    }
    let title = if let Some(secs) = p.next_retry_secs {
        crate::i18n::tr_args("Retrying in {} s", &[&secs.to_string()])
    } else if extension.is_some() {
        crate::i18n::tr("Downloading older headers").to_string()
    } else if ctx.fast == Some(FastRestoreStatus::Asking) {
        // P6-X63b: the Fast exchange runs (the scan numbers wait for it).
        // P6-X113: once a server has listed the payments, the bar and the
        // line count them.
        bar_visible = false;
        if let (Some(line), Some(fraction)) = (ctx.checking_line(), ctx.checking_fraction()) {
            bar_visible = true;
            bar_fraction = fraction;
            blocks = line;
        }
        crate::i18n::tr("Asking the Electrum servers").to_string()
    } else if let Some(words) = ctx.step_words(p) {
        words
    } else if let Some(pass) = ctx.pass {
        // P6-X60: the watch set grew during the last pass (a new coin, whose
        // spends need another look, or a new address), so the scan goes over
        // the range again — said, not hidden (the owner, 11-27). A WIF import
        // has one address, so the words must cover both kinds of growth.
        crate::i18n::tr_args(
            "Pass {}: checking again for spent coins and new addresses",
            &[&pass.to_string()],
        )
    } else if p.uncovered_below.is_some() {
        // P6-X135: the phase's own words on the first-scan screens — the
        // Home pill keeps its "incomplete: …" wording.
        crate::i18n::tr("Downloading older headers").to_string()
    } else {
        match p.phase {
            SyncPhase::Idle => crate::i18n::tr("Starting").to_string(),
            SyncPhase::Headers => crate::i18n::tr("Downloading headers").to_string(),
            SyncPhase::Scanning => crate::i18n::tr("Scanning blocks").to_string(),
            SyncPhase::SteadyState => crate::i18n::tr("Finishing up").to_string(),
        }
    };
    RestoreLines {
        title,
        bar_fraction,
        bar_visible,
        blocks,
        peers,
    }
}

/// The "first scan done" gate (P5-FX-004b item 2): the latest sync has
/// reached its target with no uncovered range below the store base
/// (Fable 016 D3 — `uncovered_below` set means the wallet is NOT synced,
/// whatever the height says). A PAUSED scan never reports settled: its
/// last emission sits at a finished batch (height < target), and the
/// steady-state marker after a pause is only reachable after the screen
/// has left (a cancel routes Home first).
#[must_use]
pub fn scan_settled(p: &SyncProgress) -> bool {
    p.uncovered_below.is_none() && p.height >= p.target_height
}

/// The first-scan screens' settle (P6-X60, the owner: "never report synced
/// until it is synced"): [`scan_settled`] on a scan line (a `Headers` or
/// `Idle` line at `0 of 0` is not a finished scan), with nothing going on
/// beside the numbers — no step, no growth rescan pass, no header
/// extension. Each of those ends with a re-sent line, so the settle comes
/// on the line after.
#[must_use]
pub fn first_scan_settled(p: &SyncProgress, ctx: &ScanContext) -> bool {
    matches!(p.phase, SyncPhase::Scanning | SyncPhase::SteadyState)
        && scan_settled(p)
        && !ctx.busy()
}

/// What is wrong with typed recovery words, in the user's words (the
/// position only, never a word).
pub(super) fn word_error_text(e: &WordError) -> String {
    match e {
        // Core positions are 0-indexed; the user counts from 1.
        WordError::Unknown { position } => {
            crate::i18n::tr_args("Word {} isn't in the list", &[&(position + 1).to_string()])
        }
        WordError::Checksum => {
            crate::i18n::tr("The checksum doesn't match — re-check the words").into_owned()
        }
        WordError::Count => crate::i18n::tr("The phrase needs 12 or 24 words").into_owned(),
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
        assert_eq!(vm.word_error(), "Word 5 isn't in the list");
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
        assert_eq!(vm.word_counter(), "All 12 words valid");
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
    fn stale_result_after_cancel_converges_on_the_wallet() {
        // P5-FX-004b: the Core may finish the vault work AFTER a cancel.
        // The old drop-on-stale left the wallet behind (the next restore
        // hit "a wallet already exists"); now the UI converges on the
        // wallet that exists — the AppVm mirrors the unlock, routes Home
        // and shows the paused banner (the cancel paused the scan).
        let mut vm = vm_with_phrase(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        );
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.begin_restore("main", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
            .expect("submit");
        assert_eq!(vm.cancel_restore(), CancelOutcome::PreVault);
        assert_eq!(vm.step(), Step::Form);
        // P5-FX-014: the cancel wiped the phrase (the wipe is a side
        // effect of the cancel).
        assert_eq!(vm.word_count_typed(), 0, "the words were cleared on cancel");
        assert!(!vm.words_ok());
        // The result lands after the cancel: it converges, not drops.
        assert_eq!(
            vm.apply_restore(Ok(WalletInfo {
                name: "main".to_string(),
                created_at: 0,
                words: None,
                xpub: None,
                warnings: Vec::new(),
            })),
            RestoreOutcome::PausedConverge
        );
        assert!(vm.created(), "UI and Core agree a wallet exists");
        assert_eq!(vm.step(), Step::Form, "the form owns the screen again");
    }

    #[test]
    fn stale_failure_after_cancel_reports_the_error() {
        // The vault never existed (the restore failed on the driver): the
        // stale failure goes to the form with its error, as before.
        let mut vm = vm_with_phrase(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        );
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.begin_restore("main", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
            .expect("submit");
        assert_eq!(vm.cancel_restore(), CancelOutcome::PreVault);
        assert_eq!(
            vm.apply_restore(Err(CoreError::NotStarted)),
            RestoreOutcome::None
        );
        assert!(!vm.created());
        assert_eq!(vm.step(), Step::Form);
        assert_eq!(vm.error(), messages::SERVICE_NOT_RUNNING);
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
        vm.begin_restore("main", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "");
        assert!(vm.name_error().is_empty());
        assert!(vm.password_error().is_empty());
        assert!(vm.confirm_error().is_empty());
        assert!(!vm.words_ok());
        assert!(
            vm.begin_restore("main", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
                .is_none()
        );
        // mismatched confirm
        vm.begin_restore("main", "Gu7$hYp2!kMz", "other", "");
        assert!(!vm.confirm_error().is_empty());
        assert!(
            vm.begin_restore("main", "Gu7$hYp2!kMz", "other", "")
                .is_none()
        );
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
            .begin_restore(
                "restore-main",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "pass-phrase",
            )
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
            vm.begin_restore("x-1", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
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
        assert!(
            vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
                .is_some()
        );
        assert_eq!(vm.cancel_restore(), CancelOutcome::PreVault);
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.restore_in_flight());
        assert!(vm.error().contains("cancelled"));
        // the phrase and its validation are gone
        assert_eq!(vm.word_count_typed(), 0);
        assert!(!vm.words_ok());
        // a resubmit without the words is refused
        assert!(
            vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
                .is_none()
        );
        // and the form can submit again once the words are back and checked
        vm.words_edited(phrase);
        let check_gen = vm.begin_check().expect("a full phrase is checkable");
        vm.apply_check_words(check_gen, Ok(()));
        assert!(
            vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
                .is_some()
        );
    }

    #[test]
    fn apply_restore_failure_returns_to_form() {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = vm_with_phrase(phrase);
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        assert!(
            vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
                .is_some()
        );
        assert_eq!(
            vm.apply_restore(Err(CoreError::NotStarted)),
            RestoreOutcome::None
        );
        assert_eq!(vm.step(), Step::Form);
        assert_eq!(vm.error(), messages::SERVICE_NOT_RUNNING);
        assert!(vm.words_ok(), "the words must survive a failed restore");
    }

    #[test]
    fn cancel_before_the_result_keeps_the_form() {
        // P5-FX-004b card test 2: cancel before the vault exists → back on
        // the form (words wiped, as before).
        let mut vm = vm_with_phrase(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        );
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
            .expect("submit");
        assert_eq!(vm.step(), Step::Restoring);
        assert_eq!(vm.cancel_restore(), CancelOutcome::PreVault);
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.restore_in_flight());
        assert_eq!(vm.word_count_typed(), 0);
    }

    #[test]
    fn cancel_once_the_vault_exists_keeps_the_wallet() {
        // P5-FX-004b card test 1 (VM side, the owner D5): the result landed
        // (vault exists, first scan running on the screen) and the user
        // cancels → PostVault: the wallet is KEPT (`created` stays), the
        // screen leaves through the AppVm (Home + the paused banner), the
        // form resets clean.
        let mut vm = vm_with_phrase(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        );
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
            .expect("submit");
        let info = WalletInfo {
            name: "m".to_string(),
            created_at: 0,
            words: None,
            xpub: None,
            warnings: Vec::new(),
        };
        assert_eq!(vm.apply_restore(Ok(info)), RestoreOutcome::ScanRunning);
        assert!(vm.scan_in_progress());
        assert!(vm.created());
        assert_eq!(vm.cancel_restore(), CancelOutcome::PostVault);
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.scan_in_progress());
        assert!(vm.created(), "the wallet is kept — not deleted");
        assert_eq!(vm.word_count_typed(), 0, "words wiped on cancel");
        // A second cancel with nothing in flight does nothing.
        assert_eq!(vm.cancel_restore(), CancelOutcome::None);
    }

    #[test]
    fn scripted_sync_drives_the_line_and_settles() {
        // P5-FX-004b card test 3: the restore screen shows progress from a
        // scripted `Sync` (real numbers, P5-FX-020c) and routes on only
        // when the first scan settles.
        let mut vm = vm_with_phrase(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
        );
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        vm.begin_restore("m", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "")
            .expect("submit");
        let info = WalletInfo {
            name: "m".to_string(),
            created_at: 0,
            words: None,
            xpub: None,
            warnings: Vec::new(),
        };
        assert_eq!(vm.apply_restore(Ok(info)), RestoreOutcome::ScanRunning);
        assert_eq!(vm.progress(), "Starting");
        assert!(!vm.bar_visible(), "no bar before the first Sync");

        let mut p = SyncProgress {
            phase: SyncPhase::Scanning,
            height: 1_000,
            target_height: 120_000,
            peers: 3,
            eta_secs: Some(4_200),
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        };
        assert!(!vm.sync_progress(&p), "a first scan line settles nothing");
        assert_eq!(vm.blocks_line(), "Block 1,000 of 120,000");
        assert_eq!(
            vm.eta_line(),
            "",
            "Core's scan estimate is Home's (P6-X118)"
        );
        assert_eq!(vm.peers_line(), "3 peers");

        p.phase = SyncPhase::Headers;
        p.height = 500;
        assert!(!vm.sync_progress(&p));
        assert_eq!(vm.progress_title(), "Downloading headers");
        assert!(vm.bar_visible());
        assert_eq!(vm.blocks_line(), "Block 500 of 120,000");
        assert_eq!(vm.eta_line(), "");

        // An uncovered range below the store base blocks the settle gate,
        // whatever the heights say (Fable 016 D3).
        p.phase = SyncPhase::SteadyState;
        p.height = 120_000;
        p.uncovered_below = Some(12);
        assert!(!vm.sync_progress(&p), "uncovered history is not settled");
        assert_eq!(vm.progress_title(), "Downloading older headers");
        assert_eq!(vm.step(), Step::Restoring);

        p.uncovered_below = None;
        assert!(vm.sync_progress(&p), "reached the target — settled");
        assert!(!vm.scan_in_progress());
        assert_eq!(vm.step(), Step::Done);
        assert!(vm.progress_title().is_empty(), "the lines clear on settle");
        assert!(!vm.bar_visible());
        // A further sync after the route-on is ignored (screen moved on).
        assert!(!vm.sync_progress(&p));
    }

    /// A `SyncProgress` from named fields (the `restore_lines` mapping tests).
    fn sp(
        phase: SyncPhase,
        height: u32,
        target: u32,
        peers: u32,
        eta: Option<u64>,
        retry: Option<u64>,
        uncovered: Option<u64>,
    ) -> SyncProgress {
        SyncProgress {
            phase,
            height,
            target_height: target,
            peers,
            eta_secs: eta,
            last_error: None,
            next_retry_secs: retry,
            uncovered_below: uncovered,
        }
    }

    #[test]
    fn restore_lines_maps_the_phases() {
        // Headers: the phase title, the bar fraction, grouped digits.
        let h = restore_lines(
            &sp(SyncPhase::Headers, 500, 120_000, 3, None, None, None),
            None,
        );
        assert_eq!(h.title, "Downloading headers");
        assert!(h.bar_visible);
        assert!((h.bar_fraction - 500.0 / 120_000.0).abs() < 1e-12);
        assert_eq!(h.blocks, "Block 500 of 120,000");
        assert_eq!(h.peers, "3 peers");

        // Scanning.
        let s = restore_lines(
            &sp(
                SyncPhase::Scanning,
                412_000,
                1_475_836,
                6,
                Some(4_200),
                None,
                None,
            ),
            None,
        );
        assert_eq!(s.title, "Scanning blocks");
        assert_eq!(s.blocks, "Block 412,000 of 1,475,836");
        assert_eq!(s.peers, "6 peers");

        // Idle and SteadyState.
        assert_eq!(
            restore_lines(&sp(SyncPhase::Idle, 0, 0, 0, None, None, None), None).title,
            "Starting"
        );
        assert_eq!(
            restore_lines(
                &sp(SyncPhase::SteadyState, 99, 99, 2, None, None, None),
                None
            )
            .title,
            "Finishing up"
        );
        // The fill never runs past the track.
        let over = restore_lines(
            &sp(SyncPhase::Scanning, 110, 100, 1, None, None, None),
            None,
        );
        assert!((over.bar_fraction - 1.0).abs() < 1e-12);
    }

    #[test]
    fn restore_lines_one_peer_reads_one_peer() {
        assert_eq!(
            restore_lines(
                &sp(SyncPhase::Headers, 500, 120_000, 1, None, None, None),
                None
            )
            .peers,
            "1 peer"
        );
    }

    #[test]
    fn restore_lines_target_zero_has_no_bar() {
        // While the target is 0 (the height not counted against a target
        // yet) the bar is down and the blocks line drops the "of".
        let l = restore_lines(
            &sp(SyncPhase::Scanning, 412_000, 0, 0, None, None, None),
            None,
        );
        assert!(!l.bar_visible);
        assert_eq!(l.bar_fraction, 0.0);
        assert_eq!(l.blocks, "Block 412,000");
        assert_eq!(l.peers, "0 peers");
    }

    /// P6-F014b's runtime step text reads like the pill's: the first char
    /// uppercased. P6-X118: a check has words only outside a scan pass; a
    /// withheld check has plain ones; the pass's own step keeps its words.
    #[test]
    fn restore_lines_step_beats_the_phase() {
        let scan = |height| sp(SyncPhase::Scanning, height, 1_475_836, 6, None, None, None);
        for check in [
            "checking 114 withheld transactions",
            "checking 1 withheld transaction",
        ] {
            assert_eq!(
                restore_lines(&scan(412_000), Some(check)).title,
                "Scanning blocks",
                "{check}"
            );
        }
        let top = scan(1_475_836);
        assert_eq!(
            restore_lines(&top, Some("checking 114 withheld transactions")).title,
            "Checking a few blocks once more"
        );
        // P6-X123: the full blocks are read after the scan, and Core keeps the
        // height one below the target meanwhile.
        assert_eq!(
            restore_lines(
                &scan(1_475_835),
                Some("reading 2,638 blocks for futures and assets")
            )
            .title,
            "Reading 2,638 blocks for futures and assets"
        );
        let steady = sp(SyncPhase::SteadyState, 99, 99, 2, None, None, None);
        assert_eq!(
            restore_lines(&steady, Some("checking 1 withheld transaction")).title,
            "Checking a few blocks once more"
        );
        // A pass slot without a height below the target is a pass too.
        let pass = ScanContext {
            step: Some("checking 2 withheld transactions".to_owned()),
            pass: Some(2),
            ..ScanContext::default()
        };
        assert!(pass.step_words(&top).is_none());
        // What the pass itself is doing stays.
        assert_eq!(
            restore_lines(&scan(412_000), Some("looking for fast peers")).title,
            "Looking for fast peers"
        );
        // An empty step falls through to the phase.
        assert_eq!(
            restore_lines(&scan(412_000), Some("")).title,
            "Scanning blocks"
        );
    }

    /// P6-X60: the extension and the second pass have their own titles;
    /// a retry still wins (the network is the news), the extension owns
    /// the bar and the count, a step outranks the pass line.
    #[test]
    fn x60_scan_lines_extension_and_pass_titles() {
        let p = sp(SyncPhase::Headers, 0, 0, 2, Some(60), None, None);
        let ext = ScanContext {
            extension: Some((250, 1_000)),
            ..ScanContext::default()
        };
        let l = scan_lines(&p, &ext);
        assert_eq!(l.title, "Downloading older headers");
        assert!(l.bar_visible);
        assert!((l.bar_fraction - 0.25).abs() < 1e-12);
        assert_eq!(l.blocks, "Header 250 of 1,000");
        assert_eq!(l.peers, "2 peers");
        let ext0 = ScanContext {
            extension: Some((0, 0)),
            ..ScanContext::default()
        };
        assert_eq!(
            scan_lines(&p, &ext0).title,
            "Downloading headers",
            "an empty count is no extension"
        );

        let s = sp(SyncPhase::Scanning, 40, 100, 3, None, None, None);
        let pass = ScanContext {
            pass: Some(2),
            ..ScanContext::default()
        };
        let l = scan_lines(&s, &pass);
        assert_eq!(
            l.title,
            "Pass 2: checking again for spent coins and new addresses"
        );
        assert_eq!(l.blocks, "Block 40 of 100", "the pass's own X of Y");
        let both = ScanContext {
            step: Some("checking 2 withheld transactions".to_string()),
            pass: Some(2),
            extension: None,
            fast: None,
            payments: None,
        };
        assert_eq!(
            scan_lines(&s, &both).title,
            "Pass 2: checking again for spent coins and new addresses",
            "P6-X118: no check's words during a pass"
        );
        let retry = sp(SyncPhase::Scanning, 40, 100, 0, None, Some(45), None);
        assert_eq!(scan_lines(&retry, &ext).title, "Retrying in 45 s");
    }

    /// P6-X60: the first-scan screens settle on a finished scan only — a
    /// Headers line at 0 of 0 (the old gate's 0 >= 0) is not one, and
    /// nothing settles while Core is still busy beside the numbers.
    #[test]
    fn x60_first_scan_settled_needs_a_finished_idle_scan() {
        let none = ScanContext::default();
        assert!(
            scan_settled(&sp(SyncPhase::Headers, 0, 0, 2, None, None, None)),
            "the old gate"
        );
        assert!(!first_scan_settled(
            &sp(SyncPhase::Headers, 0, 0, 2, None, None, None),
            &none
        ));
        assert!(!first_scan_settled(
            &sp(SyncPhase::Idle, 0, 0, 0, None, None, None),
            &none
        ));
        let top = sp(SyncPhase::Scanning, 100, 100, 3, None, None, None);
        assert!(first_scan_settled(&top, &none));
        assert!(first_scan_settled(
            &sp(SyncPhase::SteadyState, 100, 100, 3, None, None, None),
            &none
        ));
        for busy in [
            ScanContext {
                pass: Some(2),
                ..ScanContext::default()
            },
            ScanContext {
                step: Some("verifying".to_string()),
                ..ScanContext::default()
            },
            ScanContext {
                extension: Some((1, 2)),
                ..ScanContext::default()
            },
        ] {
            assert!(!first_scan_settled(&top, &busy), "{busy:?}");
        }
        let blank_step = ScanContext {
            step: Some(String::new()),
            ..ScanContext::default()
        };
        assert!(
            first_scan_settled(&top, &blank_step),
            "an empty step is no step"
        );
    }

    /// P6-X118 (owner decision 11-29): the restore screen is over when the
    /// block scan begins (the pass slot of a growth rescan is a scan too), and
    /// says so once.
    #[test]
    fn x118_the_restore_screen_ends_when_the_scan_begins() {
        for pass in [None, Some(2)] {
            let mut vm = x63b_restoring(false);
            let info = WalletInfo {
                name: "m".to_string(),
                created_at: 0,
                words: None,
                xpub: None,
                warnings: Vec::new(),
            };
            assert_eq!(vm.apply_restore(Ok(info)), RestoreOutcome::ScanRunning);
            let none = ScanContext::default();
            let at = |height| sp(SyncPhase::Scanning, height, 120_000, 3, None, None, None);
            assert!(!vm.sync_progress_in(&at(0), &none));
            assert!(!vm.sync_progress_in(&at(1_000), &none));
            assert_eq!(vm.step(), Step::Restoring);
            let ctx = ScanContext {
                pass,
                ..ScanContext::default()
            };
            let height = if pass.is_some() { 1_000 } else { 5_000 };
            assert!(vm.sync_progress_in(&at(height), &ctx), "{pass:?}");
            assert_eq!(vm.step(), Step::Done);
            assert!(!vm.scan_in_progress());
            assert!(!vm.sync_progress_in(&at(120_000), &none), "once");
        }
    }

    #[test]
    fn restore_lines_retry_and_uncovered_use_the_pill_words() {
        // A failing phase is the most urgent line — it beats the step
        // (the same priority as `format::sync_pill`).
        let retry = sp(
            SyncPhase::Scanning,
            412_000,
            1_475_836,
            0,
            None,
            Some(45),
            None,
        );
        assert_eq!(
            restore_lines(&retry, Some("reading 2,638 blocks for futures and assets")).title,
            "Retrying in 45 s"
        );
        // An uncovered range keeps the pill's wording verbatim.
        let uncovered = sp(SyncPhase::SteadyState, 99, 99, 2, None, None, Some(12));
        assert_eq!(
            restore_lines(&uncovered, None).title,
            "Downloading older headers"
        );
    }

    #[test]
    fn full_history_option_says_what_it_costs() {
        // P5-FX-004b card test 4 (the owner D3): the "I don't know (full
        // history)" row carries its cost; a picked month does not.
        // P6-X136: the cost is a Private-mode fact (a P2P full-history scan
        // costs that; Fast pulls via Electrum) — with Fast selected the
        // line is empty, and it follows the mode choice.
        let mut vm = OnboardingRestoreVm::with_now(NOW); // default: Fast
        assert_eq!(vm.birthday_hint(), "", "Fast: no cost line");
        vm.mode_selected(0); // Private
        assert_eq!(
            vm.birthday_hint(),
            "Scans from the first block: about 118 MB of headers and roughly 40 minutes."
        );
        vm.birthday_selected(1); // the current month
        assert_eq!(vm.birthday_hint(), "");
        vm.birthday_selected(0); // back to "I don't know"
        assert_eq!(
            vm.birthday_hint(),
            "Scans from the first block: about 118 MB of headers and roughly 40 minutes."
        );
        vm.mode_selected(1); // Fast again — the line follows the mode
        assert_eq!(vm.birthday_hint(), "");
    }

    #[test]
    fn scan_settled_requires_target_and_full_coverage() {
        let p = SyncProgress {
            phase: SyncPhase::Scanning,
            height: 9,
            target_height: 10,
            peers: 1,
            eta_secs: None,
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        };
        assert!(!scan_settled(&p), "below the target is not settled");
        let mut q = p;
        q.height = 10;
        assert!(scan_settled(&q));
        q.uncovered_below = Some(1);
        assert!(!scan_settled(&q), "uncovered history is not settled");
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
                "Hunter2-Pass-9!",
                "Hunter2-Pass-9!",
                "zaphod-pass-7"
            )
            .is_some(),
            "the form must submit so the secrets are held"
        );
        let dbg = format!("{vm:?}");
        for secret in ["abandon", "Hunter2-Pass-9!", "zaphod-pass-7"] {
            assert!(!dbg.contains(secret), "Debug leaked {secret:?}: {dbg}");
        }
        assert!(
            dbg.contains("secret-name"),
            "the (non-secret) name may print"
        );
    }

    // ── P6-X63b: Fast by default, the steps and the total bar ──

    fn x63b_restoring(fast: bool) -> OnboardingRestoreVm {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut vm = OnboardingRestoreVm::with_now(NOW);
        vm.words_edited(phrase);
        vm.begin_check();
        vm.apply_check_words(vm.check_gen.unwrap(), Ok(()));
        if !fast {
            vm.mode_selected(0);
        }
        let req = vm
            .begin_restore("m", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "")
            .expect("valid form submits");
        assert_eq!(req.fast, fast);
        vm
    }

    fn x63b_now(vm: &OnboardingRestoreVm) -> Option<&'static str> {
        vm.step_rows()
            .iter()
            .find(|r| r.state == crate::vm::scan_steps::StepState::Now)
            .map(|r| r.kind.name())
    }

    /// P6-X63b (the owner, 11-27): Fast is preselected on the restore screen
    /// (it was Private), and the request says so.
    #[test]
    fn x63b_restore_defaults_to_fast() {
        let vm = OnboardingRestoreVm::with_now(NOW);
        assert_eq!(vm.mode(), Mode::Fast);
        let vm = x63b_restoring(true);
        assert_eq!(vm.step_rows().len(), 3, "the Fast list, up to the scan");
    }

    /// P6-X63b: the restoring step's rows follow the phases for both picks;
    /// the fallback line shows only for a Fast restore that reached no server.
    #[test]
    fn x63b_restore_steps_and_fallback_line() {
        use rl_core::spv::FastRestoreStatus;
        let sync = |phase, height, target| sp(phase, height, target, 2, None, None, None);
        let none = ScanContext::default();
        let unreachable = ScanContext {
            fast: Some(FastRestoreStatus::Unreachable),
            ..ScanContext::default()
        };
        // Private: no Electrum step, no line ever.
        let mut p = x63b_restoring(false);
        assert_eq!(p.step_rows().len(), 2);
        p.sync_progress_in(&sync(SyncPhase::Headers, 50, 100), &none);
        assert_eq!(x63b_now(&p), Some("Download block headers"));
        p.sync_progress_in(&sync(SyncPhase::Scanning, 500, 1000), &unreachable);
        assert_eq!(p.note_line(), "");
        // Fast, unreachable: the line, the Private list.
        let mut f = x63b_restoring(true);
        f.sync_progress_in(&sync(SyncPhase::Headers, 100, 100), &none);
        assert_eq!(f.step_rows().len(), 3);
        f.sync_progress_in(&sync(SyncPhase::Scanning, 1, 1000), &unreachable);
        assert_eq!(f.note_line(), crate::vm::scan_steps::FALLBACK_LINE);
        assert_eq!(f.step_rows().len(), 2);
        assert!(f.fell_back_unreachable());
    }

    /// P6-X113: while the Electrum servers are asked, the step's line and
    /// bar count the payments once they are listed: at 0, in the middle,
    /// at the last one (the bar is not full before the exchange is done),
    /// and not any more after it.
    #[test]
    fn x113_the_electrum_step_counts_the_payments() {
        let p = SyncProgress {
            phase: SyncPhase::Scanning,
            height: 0,
            target_height: 1_475_836,
            peers: 2,
            eta_secs: Some(90),
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        };
        let ctx = |fast, payments| ScanContext {
            fast: Some(fast),
            payments,
            ..ScanContext::default()
        };
        // Nothing listed yet: as before.
        let l = scan_lines(&p, &ctx(FastRestoreStatus::Asking, None));
        assert_eq!(l.title, "Asking the Electrum servers");
        assert!(!l.bar_visible);
        for (done, line, fill) in [
            (0, "Checking payment 0 of 3,815", 0.0),
            (1_200, "Checking payment 1,200 of 3,815", 1_200.0 / 3_815.0),
            (3_815, "Checking payment 3,815 of 3,815", 0.99),
            // A count above the total is never shown.
            (4_000, "Checking payment 3,815 of 3,815", 0.99),
        ] {
            let l = scan_lines(&p, &ctx(FastRestoreStatus::Asking, Some((done, 3_815))));
            assert_eq!(l.title, "Asking the Electrum servers");
            assert_eq!(l.blocks, line);
            assert!(l.bar_visible, "{line}");
            assert!((l.bar_fraction - fill).abs() < 1e-9, "{}", l.bar_fraction);
        }
        // The exchange is over: the scan's own numbers again.
        for over in [
            FastRestoreStatus::Done,
            FastRestoreStatus::Failed,
            FastRestoreStatus::Unreachable,
        ] {
            let l = scan_lines(&p, &ctx(over, Some((3_815, 3_815))));
            assert_eq!(l.title, "Scanning blocks");
            assert_eq!(
                l.blocks, "",
                "the done height is 0 — the line is not shown (P6-X135)"
            );
        }
    }
}
