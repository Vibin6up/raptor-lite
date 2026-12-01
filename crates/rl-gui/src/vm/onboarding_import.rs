//! The onboarding import screen's view-model (P5-A2-3, PLAN §7.2).
//!
//! Three sources reach `Core::restore_wallet` (spec 13, the same call the
//! restore screen uses): a `dumpwallet` file path
//! ([`RestoreSource::DumpFile`]), a WIF private key
//! ([`RestoreSource::Wif`]) or an account xpub ([`RestoreSource::Xpub`] —
//! watch-only: the UI says the wallet cannot send). rl-gui never parses
//! any of the three itself — the typed Core error is the only oracle
//! (malformed WIF/xpub/garbage dump → the error line, the form comes back
//! with everything kept).
//!
//! Closed lane: the vault password lives in a `SecretString` end to end
//! (manual `Debug` below redacts it, AGENTS rule 8). A valid submit hands
//! the request to the AppVm, which fires `restore_wallet`; progress (the
//! restore screen's line-set since P6-X60: the phase title, the bar, the
//! blocks / ETA / peers lines) comes from `Sync` events (`sync_progress`,
//! real numbers, P5-FX-020c), and
//! cancel PAUSES the scan through `LiveDriver::cancel_scan` (P5-FX-004b,
//! The owner D5 — never the shutdown flag; once the vault exists the wallet
//! is KEPT and the app converges on Home + the paused banner). A
//! successful import keeps the screen up through the first scan
//! (progress + Cancel) and then routes on to the services screen
//! (decision 2: services comes after create/restore/import —
//! `set_settings` returns `NoWallet` before a wallet exists, Fable 046).
//!
//! P6-X63b (the owner, 11-27): the restore screen's Private / Fast choice,
//! Fast by default. Fast restarts the Core with the verified-Electrum
//! fast path on and creates the wallet before its startup runs (the
//! restore screen's route, `AppVm::request_import`); Private imports in
//! place, P2P only. The importing step shows the step list and the total
//! bar (`scan_steps`).

use super::file_dialog::{ALL_FILES, FileFilter, IN_DATA_FOLDER, NO_DIALOG};
use super::messages::{self, WalletSetup};
use super::onboarding_restore::Mode;
use super::onboarding_restore::{
    Month, RestoreLines, ScanContext, birthday_unix, first_scan_settled, idle_lines, month_count,
    month_labels, scan_lines, system_now,
};
use super::password_checklist::{self, PasswordChecklist};
use super::scan_steps::{FirstSync, StepRow};
use rl_core::Chain;
use rl_core::api::{
    CoreError, RestoreSource, RestoreWallet, SecretString, SyncProgress, WalletInfo,
    import_source_reads,
};
use std::fmt;
use std::path::PathBuf;
use zeroize::Zeroize;

use super::onboarding_create::name_error_for;

/// The form step (mirrors the screen's `step`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The form (step 0).
    Form,
    /// Importing (step 1): the progress block + Cancel.
    Importing,
    /// Done: the route has moved on (the screen never renders this).
    Done,
}

impl Step {
    /// The screen's `step` discriminant.
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            Step::Form => 0,
            Step::Importing => 1,
            Step::Done => 2,
        }
    }
}

/// The source the form is showing (the four selection rows, decision 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A `dumpwallet` file path.
    DumpFile,
    /// A WIF private key.
    Wif,
    /// An account xpub (watch-only).
    Xpub,
    /// P7-W3: a Raptoreum Core `wallet.dat` file (plain or encrypted, with
    /// its own password field).
    WalletDat,
}

impl Source {
    /// The row index (0 = dump file, 1 = WIF, 2 = xpub, 3 = Core wallet
    /// file).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            Source::DumpFile => 0,
            Source::Wif => 1,
            Source::Xpub => 2,
            Source::WalletDat => 3,
        }
    }

    /// From a row index (out-of-range falls back to the first row).
    #[must_use]
    pub const fn from_discriminant(d: i32) -> Self {
        match d {
            1 => Source::Wif,
            2 => Source::Xpub,
            3 => Source::WalletDat,
            _ => Source::DumpFile,
        }
    }
}

/// The import cancel's effect (P5-FX-004b, import parity with
/// `onboarding_restore::CancelOutcome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelImportOutcome {
    /// Nothing was importing — no-op.
    None,
    /// Cancelled before the vault existed: back on the form (the AppVm
    /// wipes the WIF field; the typed form state stays for the retry).
    PreVault,
    /// Cancelled once the vault existed: the wallet is KEPT (the owner D5) —
    /// the AppVm mirrors Core's unlock state, routes Home and raises the
    /// "Scan paused — Resume" banner.
    PostVault,
}

/// The `restore_wallet` result's effect (P5-FX-004b, import parity with
/// `onboarding_restore::RestoreOutcome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// A failure (or a stale one): the form owns the screen with the error.
    None,
    /// Success, in flight: the screen stays up through the FIRST SCAN —
    /// the real progress line + Cancel; the services screen comes after
    /// the scan settles.
    ScanRunning,
    /// A success landing after a cancel: the wallet exists (Core may
    /// finish the vault work) — the UI converges on it (Home + the paused
    /// banner; the cancel paused the scan, Resume continues it).
    PausedConverge,
}

/// The import request a valid submit produces (the AppVm fires
/// `Core::restore_wallet` with it).
pub struct ImportRequest {
    /// Wallet name (validated: non-empty, ≤ 32 chars, no `/`).
    pub name: String,
    /// Vault password.
    pub password: SecretString,
    /// Where the keys come from (exactly one of the three).
    pub source: RestoreSource,
    /// P6-X63b: Fast (the verified-Electrum fast path through a Core
    /// restart) or Private (in place, P2P only).
    pub fast: bool,
    /// P7-S3: the month the key was first used — the restore form's picker
    /// value (`None` = "I don't know" = full history) for WIF and xpub;
    /// `None` for a dump file (it brings its own dates).
    pub birthday: Option<i64>,
}

impl ImportRequest {
    /// Move into the frozen `RestoreWallet` request (api.rs). P7-S3: the
    /// picker's birthday rides along (the two-hour margin below the
    /// birthday is in the core already — P6-A2n; not added here); a dump's
    /// `None` leaves the importer's own file dates standing.
    pub fn into_wallet(self) -> RestoreWallet {
        RestoreWallet {
            name: self.name,
            password: self.password,
            source: self.source,
            birthday: self.birthday,
        }
    }
}

/// The import screen's view model (pure synchronous state — the same shape
/// as `onboarding_restore`).
pub struct OnboardingImportVm {
    step: Step,
    name: String,
    password: SecretString,
    name_error: String,
    password_error: String,
    confirm_error: String,
    /// P6-V20: the live password checklist.
    checklist: PasswordChecklist,
    /// The selected source row.
    source_sel: Source,
    /// P6-X63b: Private / Fast (Fast by default, as on the restore screen).
    mode: Mode,
    /// P7-S3: the month the picker covers THROUGH (the clock at form open
    /// — the restore form's rule, P5-A2-2-F1): every month from
    /// `Month::GENESIS` to `now`.
    now: Month,
    /// P7-S3: the picker selection: 0 = "I don't know" (full history),
    /// 1.. = a month (newest first). Kept while the source switches WIF ↔
    /// xpub, ignored for a dump (its file brings its own dates); a leave of
    /// the form resets it with the cleared fields.
    birthday_sel: i32,
    /// The importing step's step list, bar and time left (P6-X63b, P6-X118).
    first: FirstSync,
    /// Field error for the SELECTED source ("" = none).
    source_error: String,
    /// P6-X135: the source field's focus sequence — bumped when a source
    /// error lands from a RESULT (the submit's own rejection is driven by
    /// the screen's `submit()`); the screen focuses + scrolls the field on
    /// every bump.
    source_focus_seq: i32,
    /// Step-level error (import failure / cancel note).
    error: String,
    import_in_flight: bool,
    /// The wallet's first sync is on this screen (the result landed, the
    /// screen stays up with the real progress line + Cancel — P5-FX-004b
    /// item 2; cleared when the block scan begins (P6-X118) or a cancel
    /// leaves the screen).
    scan_in_progress: bool,
    /// The importing step's lines (P6-X60: the restore screen's line-set,
    /// mapped by `onboarding_restore::scan_lines` from `Sync` events);
    /// `None` outside the step.
    lines: Option<RestoreLines>,
    created: bool,
    /// The wallet's chain (from `AppVm::set_gui_settings`, P5-FX-021): drives
    /// the xpub field's placeholder — the HD path depends on the BIP44 coin
    /// type (mainnet `m/44'/200'/0'`, regtest `m/44'/1'/0'`).
    chain: Chain,
    /// Core's restore warnings from the last successful import (P5-FX-021:
    /// "2 P2SH scripts not restored (v0 has no P2SH)" …). Kept until the next
    /// submit so the services screen can show what the dump left behind.
    import_warnings: Vec<String>,
    /// P6-X145: the dump file's Open dialog is open (the button and the
    /// field stay disabled until the answer lands — the backup form's lock;
    /// its answer is dropped if the screen left meanwhile).
    dialog_open: bool,
    /// P6-X145: the screen left while the dialog was open: its answer will
    /// be dropped when it comes (the backup form's rule).
    dialog_dropped: bool,
    /// P6-X145: the dialog handed over a dump file: the screen moves the
    /// focus to the form's next field on every increment.
    dump_choice_seq: i32,
    /// P7-W3: the Core wallet file's OWN password field error ("" = none)
    /// — the file's row has its own error line, so a wrong password keeps
    /// the file row clean and lands red at this field instead.
    dat_password_error: String,
    /// P6-X148: the typed Core password meets the rule for a wallet's own
    /// password (an empty one doesn't).
    dat_rule_ok: bool,
    /// P6-X148: the typed Core password is too weak, said once its field has
    /// been left (not while it is being typed).
    dat_weak: bool,
    /// P6-X148: the user wants the Core password for the new wallet as well
    /// (until they switch it off).
    dat_keep_wanted: bool,
    /// P7-W3: the wallet file's password field focus sequence — bumped when
    /// a password refusal (wrong password / the locked file needs one)
    /// lands from a result; the screen focuses the field on every bump
    /// (the WIF field's `source-focus-seq` model, its own sequence).
    dat_pw_focus_seq: i32,
}

impl OnboardingImportVm {
    /// A fresh VM (form step, dump-file row, no errors).
    #[must_use]
    pub fn new() -> Self {
        Self::with_now(system_now())
    }

    /// A form whose picker covers `Month::GENESIS`…`now` (tests inject the
    /// clock here; production uses [`OnboardingImportVm::new`]).
    #[must_use]
    pub fn with_now(now: Month) -> Self {
        Self {
            step: Step::Form,
            name: String::new(),
            password: SecretString::new(String::new()),
            name_error: String::new(),
            password_error: String::new(),
            checklist: PasswordChecklist::default(),
            confirm_error: String::new(),
            source_sel: Source::DumpFile,
            mode: Mode::Fast,
            now,
            birthday_sel: 0,
            first: FirstSync::new(true),
            source_error: String::new(),
            source_focus_seq: 0,
            error: String::new(),
            import_in_flight: false,
            scan_in_progress: false,
            lines: None,
            created: false,
            // Production default: the config's default network. `set_gui_settings`
            // overrides this with the loaded gui.toml chain at bootstrap, before
            // any screen renders.
            chain: Chain::Mainnet,
            import_warnings: Vec::new(),
            dialog_open: false,
            dialog_dropped: false,
            dump_choice_seq: 0,
            dat_password_error: String::new(),
            dat_rule_ok: false,
            dat_weak: false,
            dat_keep_wanted: true,
            dat_pw_focus_seq: 0,
        }
    }

    // ── getters ────────────────────────────────────────────────────────────

    /// The current step.
    #[must_use]
    pub const fn step(&self) -> Step {
        self.step
    }

    /// The selected source row.
    #[must_use]
    pub const fn source_sel(&self) -> Source {
        self.source_sel
    }

    /// P7-S3: the picker selection (0 = "I don't know" = full history).
    #[must_use]
    pub const fn birthday_sel(&self) -> i32 {
        self.birthday_sel
    }

    /// P7-S3: the month the picker covers through (the clock at form open,
    /// P5-A2-2-F1).
    #[must_use]
    pub const fn now(&self) -> Month {
        self.now
    }

    /// P7-S3: the Unix seconds this form's submit sends as the birthday —
    /// the restore form's value for the same month (midnight of the day
    /// before that month's first day). `None` = full history: "I don't
    /// know", or a file source (a dump or a wallet.dat brings its own
    /// dates — the pick is ignored).
    #[must_use]
    pub fn birthday_unix(&self) -> Option<i64> {
        match self.source_sel {
            Source::DumpFile | Source::WalletDat => None,
            Source::Wif | Source::Xpub => birthday_unix(self.birthday_sel, self.now),
        }
    }

    /// P7-S3: the picker's labels (0 = "I don't know", then the newest
    /// month first through the genesis month) — the restore form's list.
    #[must_use]
    pub fn month_labels(&self) -> Vec<String> {
        month_labels(self.now)
    }

    /// P7-S3: the number of month rows (genesis month through `now`).
    #[must_use]
    pub fn month_count(&self) -> i32 {
        month_count(self.now)
    }

    /// P7-S3: the cost line under the picker for the "I don't know" pick —
    /// the restore form's hint (a Private-mode fact: empty while Fast is
    /// selected, P6-X136 item 3's rule).
    #[must_use]
    pub fn birthday_hint(&self) -> std::borrow::Cow<'static, str> {
        if self.birthday_sel == 0 && self.mode == Mode::Private {
            crate::i18n::tr(
                "Scans from the first block: about 118 MB of headers and roughly 40 minutes.",
            )
        } else {
            "".into()
        }
    }

    /// The name field error ("" = none).
    #[must_use]
    pub fn name_error(&self) -> &str {
        &self.name_error
    }

    /// The password field error ("" = none).
    #[must_use]
    pub fn password_error(&self) -> &str {
        &self.password_error
    }

    /// The confirm field error ("" = none).
    #[must_use]
    pub fn confirm_error(&self) -> &str {
        &self.confirm_error
    }

    /// The selected source's field error ("" = none).
    #[must_use]
    pub fn source_error(&self) -> &str {
        &self.source_error
    }

    /// P6-X135: the source field's focus sequence (the screen focuses +
    /// scrolls the field on every bump; bumped from a RESULT landing).
    #[must_use]
    pub const fn source_focus_seq(&self) -> i32 {
        self.source_focus_seq
    }

    /// The step-level error line ("" = none).
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }

    /// An import is in flight (the form disables while true).
    #[must_use]
    pub const fn import_in_flight(&self) -> bool {
        self.import_in_flight
    }

    /// The first scan is running (progress + Cancel stay visible).
    #[must_use]
    pub const fn scan_in_progress(&self) -> bool {
        self.scan_in_progress
    }

    /// The importing step's phase title ("Scanning blocks", …; "" outside
    /// the step) — the restore screen's title words (P6-X60).
    #[must_use]
    pub fn progress(&self) -> &str {
        self.lines.as_ref().map_or("", |l| l.title.as_str())
    }

    /// The bar's fill fraction, 0..=1 (P6-X60).
    #[must_use]
    pub fn bar_fraction(&self) -> f64 {
        self.lines.as_ref().map_or(0.0, |l| l.bar_fraction)
    }

    /// The bar is up (the target is known, or a header extension runs).
    #[must_use]
    pub fn bar_visible(&self) -> bool {
        self.lines.as_ref().is_some_and(|l| l.bar_visible)
    }

    /// "Block 1,000 of 120,000" / "Header 12,000 of 400,000".
    #[must_use]
    pub fn blocks_line(&self) -> &str {
        self.lines.as_ref().map_or("", |l| l.blocks.as_str())
    }

    /// The header download's time left ("" = hidden; P6-X118).
    #[must_use]
    pub fn eta_line(&self) -> String {
        if self.lines.is_some() {
            self.first.time_line()
        } else {
            String::new()
        }
    }

    /// "3 peers" / "1 peer".
    #[must_use]
    pub fn peers_line(&self) -> &str {
        self.lines.as_ref().map_or("", |l| l.peers.as_str())
    }

    /// P6-X63b: Private or Fast.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// P6-X63b: the importing step's rows (empty outside the step).
    #[must_use]
    pub fn step_rows(&self) -> Vec<StepRow> {
        if self.lines.is_some() {
            self.first.rows()
        } else {
            Vec::new()
        }
    }

    /// P6-X63b: the "using the peer-to-peer network instead" line.
    #[must_use]
    pub fn note_line(&self) -> &'static str {
        if self.lines.is_some() {
            self.first.note_line()
        } else {
            ""
        }
    }

    /// P6-X63b: this import's Fast pick reached no Electrum server and the
    /// P2P scan ran instead (the line's cause; it outlives the screen, so a
    /// check after the scan settled still reads it).
    #[must_use]
    pub const fn fell_back_unreachable(&self) -> bool {
        self.first.unreachable()
    }

    /// P6-X151: why this import's Fast pick runs on the peer-to-peer network
    /// after all ("" = it does not; it outlives the screen).
    #[must_use]
    pub const fn fallback_line(&self) -> &'static str {
        self.first.note_line()
    }

    /// P6-X151: Core's warning said why, while the screen is up.
    pub fn note_fallback(&mut self, line: &'static str) {
        if self.step == Step::Importing {
            self.first.note_reason(line);
        }
    }

    /// P6-X63b: the Private / Fast picker (0 = Private, 1 = Fast).
    pub fn mode_selected(&mut self, m: i32) {
        self.mode = match m {
            0 => Mode::Private,
            1 => Mode::Fast,
            _ => return,
        };
    }

    /// P6-X63b: the import runs P2P only after all (a Fast pick with no
    /// startup config to restart on): the step list is the Private one.
    pub fn scan_as_private(&mut self) {
        self.first = FirstSync::new(false);
    }

    /// Test seam: the clock of the time left (`None` = the real one).
    pub fn set_time_ms(&mut self, ms: Option<i64>) {
        self.first.set_time_ms(ms);
    }

    /// The import succeeded (the route has moved on).
    #[must_use]
    pub const fn created(&self) -> bool {
        self.created
    }

    /// The wallet's chain (`AppVm::set_gui_settings` sets it at bootstrap).
    #[must_use]
    pub const fn chain(&self) -> Chain {
        self.chain
    }

    /// The xpub field's placeholder, derived from the chain (P5-FX-021): the
    /// BIP44 HD path depends on the coin type — mainnet `m/44'/200'/0'`,
    /// regtest `m/44'/1'/0'` (Core `nExtCoinType`; `bip44_coin_type` in
    /// rl-primitives). Someone following the hint exports the matching account
    /// key — a wrong coin type would import an empty watch-only wallet.
    #[must_use]
    pub const fn xpub_hint(&self) -> &'static str {
        match self.chain {
            Chain::Mainnet => "m/44'/200'/0'",
            Chain::Regtest => "m/44'/1'/0'",
        }
    }

    /// Core's restore warnings from the last successful import (one line each,
    /// e.g. "2 P2SH scripts not restored (v0 has no P2SH)") — shown on the
    /// services screen after the import (P5-FX-021).
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.import_warnings
    }

    // ── transitions ────────────────────────────────────────────────────────

    /// A source row was picked (0/1/2/3): switches the field and clears
    /// its error (a different field is now in play).
    pub fn source_selected(&mut self, n: i32) {
        self.source_sel = Source::from_discriminant(n);
        self.source_error.clear();
        // P7-W3: the wallet file's password error belongs to the wallet
        // row alone — a switch clears it too (its field comes off with
        // the row).
        self.dat_password_error.clear();
        self.reset_dat_password();
    }

    /// P7-S3: a month row was picked (0 = "I don't know"). Bounded like the
    /// restore form's picker; switching the source keeps the pick (WIF ↔
    /// xpub) — `birthday_unix` ignores it for a dump.
    pub fn birthday_selected(&mut self, sel: i32) {
        let max = month_count(self.now);
        if sel < 0 || sel > max || sel == self.birthday_sel {
            return;
        }
        self.birthday_sel = sel;
    }

    /// The import form's dump-file Open dialog filters (P6-X145): text
    /// files first, then every file (a dump saved under any name stays
    /// choosable — the restore form's all-files filter).
    pub const IMPORT_DUMP_FILTERS: [FileFilter; 2] = [
        FileFilter {
            name: "Text files",
            extensions: &["txt"],
        },
        ALL_FILES,
    ];

    /// P7-W3: the Core wallet file's Open dialog filters: `wallet.dat` and
    /// the backups Core makes of it first (P6-X151: Core names an automatic
    /// backup `wallet.dat.2026-12-01-21-22`, so its last part is the date),
    /// then every file (the dump's all-files filter — a renamed file stays
    /// choosable).
    pub const IMPORT_WALLET_DAT_FILTERS: [FileFilter; 2] = [
        FileFilter {
            name: "Raptoreum Core wallet files",
            extensions: &["dat", "dat.*", "20??-??-??-??-??", "bak"],
        },
        ALL_FILES,
    ];

    /// P6-X145: the dump field's placeholder, set from Rust (not
    /// translated): `C:\path\to\dump.txt` on Windows, `/path/to/dump.txt`
    /// everywhere else (the old hard-coded Linux path showed on Windows).
    #[must_use]
    pub const fn dump_placeholder() -> &'static str {
        if cfg!(windows) {
            "C:\\path\\to\\dump.txt"
        } else {
            "/path/to/dump.txt"
        }
    }

    /// P7-W3: the Core wallet file's placeholder (the dump field's twin —
    /// the row is shared by the two file sources): `C:\path\to\wallet.dat`
    /// on Windows, `/path/to/wallet.dat` everywhere else.
    #[must_use]
    pub const fn dat_placeholder() -> &'static str {
        if cfg!(windows) {
            "C:\\path\\to\\wallet.dat"
        } else {
            "/path/to/wallet.dat"
        }
    }

    /// P6-X145: the dump file's Open dialog is open: the button (and the
    /// field) stay disabled until the answer lands (the backup form's
    /// lock; the app's own window lock is the dialog's parentage).
    #[must_use]
    pub const fn choose_busy(&self) -> bool {
        self.dialog_open
    }

    /// P6-X145: how many times the dialog handed over a dump file: the
    /// screen moves the focus to the form's next field on every increment.
    #[must_use]
    pub const fn dump_choice_seq(&self) -> i32 {
        self.dump_choice_seq
    }

    /// P7-W3: the Core wallet file's password field error ("" = none) —
    /// the wrong-password / needs-password refusals land there (the file
    /// row keeps its own error line clean).
    #[must_use]
    pub fn dat_password_error(&self) -> &str {
        &self.dat_password_error
    }

    /// P7-W3: the wallet file's password field focus sequence — bumped
    /// when a password refusal lands from a result; the screen focuses
    /// the field on every bump.
    #[must_use]
    pub const fn dat_pw_focus_seq(&self) -> i32 {
        self.dat_pw_focus_seq
    }

    /// P6-X145: the "Choose dump file…" press: the AppVm opens the system's
    /// Open dialog on this VM's behalf (its answer comes back through
    /// [`Self::import_file_chosen`]); the form locks while it is up.
    pub fn choose_dump_requested(&mut self) {
        self.dialog_open = true;
    }

    /// P6-X145: the screen was left while the dialog was open: its answer
    /// will be dropped when it comes (the backup form's rule).
    pub fn dialog_left_open(&mut self) {
        self.dialog_dropped = self.dialog_open;
    }

    /// P6-X145: the dump file's Open dialog answered (`Some(path)` /
    /// cancel; `available` = a dialog could open at all — the backup form's
    /// NO_DIALOG sentence otherwise). A file fills the field (which stays
    /// editable), clears its error and bumps the focus sequence (the screen
    /// moves the focus to the form's next field); a cancel changes nothing;
    /// a path inside the app's data folder is refused like the backup form
    /// refuses its Save target (`IN_DATA_FOLDER`) — the field
    /// keeps its text and gets that sentence. Returns the path to fill the
    /// field with (the caller writes it into the field's global).
    pub fn import_file_chosen(
        &mut self,
        chosen: Option<PathBuf>,
        available: bool,
        inside_data_folder: bool,
    ) -> Option<PathBuf> {
        self.dialog_open = false;
        if std::mem::take(&mut self.dialog_dropped) {
            return None; // the screen left: the answer is dropped
        }
        match chosen {
            Some(_) if inside_data_folder => {
                self.source_error = crate::i18n::tr(IN_DATA_FOLDER).into_owned();
                None
            }
            Some(p) => {
                self.source_error.clear();
                self.dump_choice_seq += 1;
                Some(p)
            }
            None if !available => {
                self.source_error = crate::i18n::tr(NO_DIALOG).into_owned();
                None
            }
            None => None, // a cancel changes nothing
        }
    }

    /// The wallet's chain arrived from `AppVm::set_gui_settings` (at
    /// bootstrap): re-derive the xpub placeholder for the new network.
    pub fn set_chain(&mut self, chain: Chain) {
        self.chain = chain;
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
        if name_error_for(name).is_none() {
            self.name_error.clear();
        }
        if self.checklist.ok() {
            self.password_error.clear();
        }
    }

    /// P6-X148: the Core password (or the wallet's name) was edited: may it
    /// be the new wallet's password too? A standing "too weak" goes as soon
    /// as it isn't any more.
    pub fn dat_password_edited(&mut self, password: &str, name: &str) {
        self.dat_rule_ok =
            !password.is_empty() && password_checklist::problem_message(password, name).is_none();
        if self.dat_rule_ok || password.is_empty() {
            self.dat_weak = false;
        }
        self.dat_password_error.clear();
    }

    /// P6-X148: the Core password's field was left: a weak one is said now.
    pub fn dat_password_left(&mut self, password: &str) {
        self.dat_weak = !password.is_empty() && !self.dat_rule_ok;
    }

    /// P6-X148: the switch under the Core password.
    pub fn dat_keep_changed(&mut self, keep: bool) {
        self.dat_keep_wanted = keep;
    }

    /// P6-X148: the new wallet gets the Core password.
    #[must_use]
    pub const fn dat_keep(&self) -> bool {
        matches!(self.source_sel, Source::WalletDat) && self.dat_keep_wanted && self.dat_rule_ok
    }

    /// P6-X148: the Core password may be kept (the switch can be used).
    #[must_use]
    pub const fn dat_rule_ok(&self) -> bool {
        self.dat_rule_ok
    }

    /// P6-X148: the "too weak" line shows.
    #[must_use]
    pub const fn dat_weak(&self) -> bool {
        self.dat_weak
    }

    /// P6-X148: the Core password's field was emptied by the app.
    pub fn reset_dat_password(&mut self) {
        self.dat_rule_ok = false;
        self.dat_weak = false;
        self.dat_keep_wanted = true;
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

    /// P6-X121: the source field was edited: its error goes.
    pub fn source_edited(&mut self) {
        self.source_error.clear();
    }

    /// P6-X135: a pasted key (or xpub) that Core's own parser cannot read
    /// is refused **before anything is cleared** — called by the AppVm
    /// where `import-requested` is wired, before `begin_import` and before
    /// the password is read out. An unreadable key sets the field's error
    /// (the same sentence a failed import shows for that kind) and the
    /// answer is `false`: the passwords and the key stay as typed. Empty
    /// fields (and the file rows — a dump or a wallet.dat is judged by
    /// Core) pass to `begin_import`, which says them.
    #[must_use]
    pub fn source_precheck(&mut self, wif: &str, xpub: &str) -> bool {
        let source = match self.source_sel {
            // The dump and the wallet.dat rows are judged by Core at the
            // import (the files themselves).
            Source::DumpFile | Source::WalletDat => return true,
            Source::Wif if wif.trim().is_empty() => return true,
            Source::Xpub if xpub.trim().is_empty() => return true,
            Source::Wif => RestoreSource::Wif(wif.trim().to_string()),
            Source::Xpub => RestoreSource::Xpub(xpub.trim().to_string()),
        };
        let reads = self.judge_source(source);
        if !reads {
            // The form scrolls the field into view and focuses it.
            self.source_focus_seq += 1;
        }
        reads
    }

    /// Reads `source` with Core's parser; an unreadable one sets the field's
    /// sentence. The copy of a private key is wiped.
    fn judge_source(&mut self, mut source: RestoreSource) -> bool {
        let reads = import_source_reads(&source, self.chain);
        if !reads {
            self.source_error = messages::unreadable_source_sentence(&source).into_owned();
        }
        if let RestoreSource::Wif(w) = &mut source {
            w.zeroize();
        }
        reads
    }

    /// P6-X135: the WIF / xpub field lost focus while not empty — judged
    /// like the submit pre-check (`kind` is the row index; a blur from a
    /// non-selected row — the row changed before it landed — is ignored).
    /// An empty field has nothing to say yet; the dump path is judged by
    /// Core at the import, like the file itself. No focus bump: the user is
    /// on the way to another field (a bump would pull them back for good).
    pub fn source_blurred(&mut self, kind: i32, text: &str) {
        let sel = Source::from_discriminant(kind);
        if self.source_sel != sel {
            return;
        }
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        let source = match sel {
            Source::Wif => RestoreSource::Wif(t.to_string()),
            Source::Xpub => RestoreSource::Xpub(t.to_string()),
            // The dump and the wallet.dat paths are judged by Core at the
            // import, like the files themselves.
            Source::DumpFile | Source::WalletDat => return,
        };
        self.judge_source(source);
    }

    /// The password field was cleared (leaving the screen, a result).
    pub fn clear_checklist(&mut self) {
        self.checklist.clear();
        // P6-X121: errors about the emptied fields go with them.
        self.name_error.clear();
        self.password_error.clear();
        self.confirm_error.clear();
        self.source_error.clear();
        // P7-W3: the wallet file's password error goes with the emptied
        // fields too (a fresh visit starts clean at both fields).
        self.dat_password_error.clear();
        self.reset_dat_password();
        // P7-S3: the month pick goes with the emptied fields — a fresh
        // visit starts at "I don't know".
        self.birthday_sel = 0;
    }

    /// Validate the form and capture the submit (mirrors
    /// `onboarding_restore::begin_restore`): the name, the vault password
    /// (twice) and the selected source's field. Returns the request when
    /// the form is ready; otherwise the field errors are set and `None`.
    ///
    /// The secrets are KEPT until the result returns (the AppVm needs the
    /// password for `restore_wallet`); they clear inside `apply_import`.
    ///
    /// P7-W3: the Core wallet file's own password rides along too (the
    /// wallet.dat's lock — not the new vault's, which is the form's
    /// password above): empty = `None` (a plain file), anything else is
    /// passed to Core byte for byte (no trimming — a password can be any
    /// text).
    #[allow(clippy::too_many_arguments)] // the request's parts, all borrowed
    pub fn begin_import(
        &mut self,
        name: &str,
        password: &str,
        confirm: &str,
        dump_path: &str,
        wif: &str,
        xpub: &str,
        dat_password: &str,
    ) -> Option<ImportRequest> {
        if self.step != Step::Form || self.import_in_flight {
            return None;
        }
        let name_err = name_error_for(name);
        self.name_error = name_err.map(ToOwned::to_owned).unwrap_or_default();
        if password.is_empty() {
            self.password_error = crate::i18n::tr("Choose a password").to_string();
        } else {
            // P6-V20: Core's rule (the button is disabled until it passes).
            self.password_error =
                password_checklist::problem_message(password, name).unwrap_or_default();
        }
        self.judge_confirm(password, confirm);
        // P6-X121: judged again on every submit (a form refused once for an empty
        // source stayed refused after the field was filled).
        self.source_error.clear();
        let source = match self.source_sel {
            Source::DumpFile if dump_path.trim().is_empty() => {
                self.source_error =
                    crate::i18n::tr("Enter the path to your dumpwallet file").to_string();
                None
            }
            Source::Wif if wif.trim().is_empty() => {
                self.source_error = crate::i18n::tr("Enter your WIF private key").to_string();
                None
            }
            Source::Xpub if xpub.trim().is_empty() => {
                self.source_error = crate::i18n::tr("Enter your account xpub").to_string();
                None
            }
            // P7-W3: the shared file row (the dump source's field) — an
            // empty path is refused with the wallet file's own sentence.
            Source::WalletDat if dump_path.trim().is_empty() => {
                self.source_error =
                    crate::i18n::tr("Enter the path to your wallet.dat file").to_string();
                None
            }
            Source::DumpFile => Some(RestoreSource::DumpFile(PathBuf::from(dump_path.trim()))),
            Source::Wif => Some(RestoreSource::Wif(wif.trim().to_string())),
            Source::Xpub => Some(RestoreSource::Xpub(xpub.trim().to_string())),
            // P7-W3: the file's OWN password — empty = `None` (a plain
            // file), never trimmed (byte for byte, the core's rule).
            Source::WalletDat => Some(RestoreSource::WalletDat {
                path: PathBuf::from(dump_path.trim()),
                password: if dat_password.is_empty() {
                    None
                } else {
                    Some(SecretString::new(dat_password.to_string()))
                },
            }),
        };
        let others_ok = self.name_error.is_empty()
            && self.password_error.is_empty()
            && self.confirm_error.is_empty();
        if others_ok && !self.source_error.is_empty() {
            // P6-X135: the sentence landed (the empty-field case, judged
            // again on every submit) — the form scrolls the field into view
            // and focuses it (the screen drives this from the global seq).
            // An earlier field in error keeps the focus (`submit()`).
            self.source_focus_seq += 1;
        }
        let ready = others_ok && self.source_error.is_empty() && source.is_some();
        let source = source?;
        if !ready {
            return None;
        }
        // Capture the secret; the VM keeps it until the result.
        self.name = name.to_string();
        self.password = SecretString::new(password.to_string());
        self.error.clear();
        // A fresh submit: the previous import's warnings no longer apply.
        self.import_warnings.clear();
        self.lines = Some(idle_lines());
        self.first = FirstSync::new(self.mode == Mode::Fast);
        self.step = Step::Importing;
        self.import_in_flight = true;
        Some(ImportRequest {
            name: self.name.clone(),
            password: self.password.clone(),
            source,
            fast: self.mode == Mode::Fast,
            birthday: self.birthday_unix(),
        })
    }

    /// A `Sync` event reached the app (AppVm forwards the flush): drives
    /// the importing step's lines with the real numbers while the import
    /// runs — the restore screen's mapping (P6-X60: headers, then a header
    /// extension). Returns `true` when the block scan begins, or has already
    /// settled (P6-X118: the screen routes on to services) — the restore
    /// screen's rule.
    pub fn sync_progress(&mut self, p: &SyncProgress) -> bool {
        self.sync_progress_in(p, &ScanContext::read())
    }

    /// [`Self::sync_progress`] with what Core is doing beside the numbers
    /// given (P6-X60; the seam for tests — the live path reads rl-core's
    /// slots). The screen is over when the block scan has begun (P6-X118),
    /// or (a wallet with nothing to scan) on [`first_scan_settled`].
    pub fn sync_progress_in(&mut self, p: &SyncProgress, ctx: &ScanContext) -> bool {
        if self.step != Step::Importing {
            return false;
        }
        self.first.update(p, ctx);
        let mut lines = scan_lines(p, ctx);
        (lines.bar_visible, lines.bar_fraction) = self.first.bar(&lines);
        self.lines = Some(lines);
        if self.scan_in_progress && (self.first.began() || first_scan_settled(p, ctx)) {
            self.scan_in_progress = false;
            self.step = Step::Done;
            self.lines = None;
            true
        } else {
            false
        }
    }

    /// Cancel fired (the Cancel button on the importing step).
    ///
    /// P5-FX-004b, Fable 004 item a — the owner D5: the scan PAUSES, it is
    /// not shut down (the caller routes through `LiveDriver::cancel_scan`,
    /// never the shutdown flag). Once the vault exists the wallet is KEPT
    /// (`PostVault`) — the AppVm mirrors Core's unlock state, routes Home
    /// and raises the "Scan paused — Resume" banner. Before the vault
    /// exists the form comes back (`PreVault`; the AppVm wipes the WIF
    /// field — the VM holds no WIF copy, P5-FX-014).
    pub fn cancel_import(&mut self) -> CancelImportOutcome {
        if self.step != Step::Importing {
            return CancelImportOutcome::None;
        }
        if self.created || self.scan_in_progress {
            // The vault exists: keep it (D5). The AppVm mirrors the unlock,
            // routes Home and shows the paused banner.
            self.scan_in_progress = false;
            self.step = Step::Form;
            self.lines = None;
            return CancelImportOutcome::PostVault;
        }
        self.step = Step::Form;
        self.import_in_flight = false;
        self.lines = None;
        // P5-FX-014 (Fable 014): the WIF field clears on cancel (the name /
        // path / xpub / password stay for the retry — only the secret key
        // material wipes; the AppVm wipes the LineEdit itself).
        self.error = crate::i18n::tr("Import cancelled — the WIF was cleared").to_string();
        CancelImportOutcome::PreVault
    }

    /// The `restore_wallet` result (P5-FX-004b, import parity with
    /// `onboarding_restore::apply_restore`): an `Ok` ALWAYS converges the
    /// UI on the wallet Core created — even when a cancel already returned
    /// the form (the old drop-on-stale left a live wallet behind).
    ///
    /// - in-flight `Ok` → [`ImportOutcome::ScanRunning`]: the screen stays
    ///   up through the first scan (progress line + Cancel; services come
    ///   after the scan settles);
    /// - stale `Ok` (a cancel already returned the form) →
    ///   [`ImportOutcome::PausedConverge`]: the AppVm mirrors the unlock,
    ///   routes Home and shows the paused banner;
    /// - `Err` → the form comes back with the error, fields intact
    ///   ([`ImportOutcome::None`]).
    ///
    /// Clears the password either way.
    pub fn apply_import(&mut self, res: Result<WalletInfo, CoreError>) -> ImportOutcome {
        let in_flight = self.import_in_flight;
        self.import_in_flight = false;
        self.password.clear();
        match res {
            Ok(info) => {
                // Keep Core's restore warnings (e.g. "2 P2SH scripts not
                // restored (v0 has no P2SH)") so the services screen shows
                // what the dump left behind (P5-FX-021); a clean dump is
                // empty.
                self.import_warnings = info.warnings;
                self.created = true;
                self.error.clear();
                if in_flight {
                    // The screen is still up: keep it until the block scan
                    // begins (P5-FX-004b item 2, P6-X118).
                    self.step = Step::Importing;
                    self.scan_in_progress = true;
                    self.first.wallet_exists();
                    if self.lines.is_none() {
                        self.lines = Some(idle_lines());
                    }
                    ImportOutcome::ScanRunning
                } else {
                    // A cancel already returned the form: the wallet
                    // arrived anyway — converge on it (Home + the paused
                    // banner; the cancel paused the scan).
                    self.step = Step::Form;
                    self.lines = None;
                    ImportOutcome::PausedConverge
                }
            }
            Err(e) => {
                self.step = Step::Form;
                self.lines = None;
                if self.source_sel == Source::WalletDat {
                    // P7-W3: the wallet file's refusals land at the form's
                    // OWN fields with the core's sentences (its typed text
                    // names public metadata only — never pasted input):
                    // the password refusals red at the password field
                    // (focus there; the file path stays), the file
                    // refusals red at the file row (focus there).
                    match messages::wallet_dat_rejection(&e) {
                        Some((messages::WalletDatRefusal::PasswordField, s)) => {
                            tracing::warn!(
                                kind = messages::kind(&e),
                                "import refused at the wallet file's password"
                            );
                            self.error.clear();
                            self.source_error.clear();
                            self.dat_password_error = s.into_owned();
                            self.dat_pw_focus_seq += 1;
                        }
                        Some((messages::WalletDatRefusal::FileRow, s)) => {
                            tracing::warn!(
                                kind = messages::kind(&e),
                                "import refused at the wallet file's row"
                            );
                            self.error.clear();
                            self.source_error = s.into_owned();
                            // A file-row refusal clears the password field's
                            // line (and vice versa above): only the field the
                            // new refusal names stays red (P7-W3 review).
                            self.dat_password_error.clear();
                            self.source_focus_seq += 1;
                        }
                        None => {
                            // Anything else keeps the form's red line.
                            self.error = messages::wallet_setup_failed(WalletSetup::Import, &e);
                        }
                    }
                    ImportOutcome::None
                } else {
                    match messages::import_source_rejection(&e) {
                        // P6-X135: the refusal is about the source (a key, an
                        // xpub, a file unreadable or not a dump): the same
                        // fixed sentence goes to the source's own field — red,
                        // scrolled to, focused — not the bar. (The passwords
                        // were cleared above on the send; that stays.)
                        // Kind-only log: an import error must never carry key
                        // text.
                        Some(s) => {
                            tracing::warn!(
                                kind = messages::kind(&e),
                                "import refused at the source"
                            );
                            self.error.clear();
                            self.source_error = s.into_owned();
                            self.source_focus_seq += 1;
                        }
                        None => {
                            // Anything else keeps the form's red line.
                            self.error = messages::wallet_setup_failed(WalletSetup::Import, &e);
                        }
                    }
                    ImportOutcome::None
                }
            }
        }
    }
}

impl Default for OnboardingImportVm {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OnboardingImportVm {
    /// Closed lane: the vault password is never printed (AGENTS rule 8).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnboardingImportVm")
            .field("step", &self.step)
            .field("name", &self.name)
            .field("source_sel", &self.source_sel)
            .field("birthday_sel", &self.birthday_sel)
            .field("password", &"<redacted>")
            .field("name_error", &self.name_error)
            .field("password_error", &self.password_error)
            .field("confirm_error", &self.confirm_error)
            .field("source_error", &self.source_error)
            // P7-W3: an error sentence, not a secret — the password itself
            // never lands here (the field stays empty on a refusal).
            .field("dat_password_error", &self.dat_password_error)
            .field("error", &self.error)
            .field("import_in_flight", &self.import_in_flight)
            .field("created", &self.created)
            .field("chain", &self.chain)
            .field("import_warnings", &self.import_warnings)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::scan_steps::StepState;
    use rl_core::api::SyncPhase;

    fn info(name: &str) -> WalletInfo {
        WalletInfo {
            name: name.to_string(),
            created_at: 1_700_000_000,
            words: None,
            xpub: Some("xpub-test".to_string()),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn begin_import_wif_source() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let req = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc123", "", "")
            .expect("ready");
        assert_eq!(req.name, "imp");
        assert_eq!(req.password.as_str(), "Gu7$hYp2!kMz");
        assert!(
            matches!(req.source, RestoreSource::Wif(w) if w == "Kabc123"),
            "the WIF field reaches Core as RestoreSource::Wif"
        );
        assert_eq!(vm.step(), Step::Importing);
        assert!(vm.import_in_flight());
        // P6-X60: the restore screen's placeholder line-set.
        assert_eq!(vm.progress(), "Starting");
        assert!(!vm.bar_visible());
        // The WIF is trimmed, not mangled.
        let mut v2 = OnboardingImportVm::new();
        v2.source_selected(1);
        let req = v2
            .begin_import(
                "i",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "",
                "  Kabc123  ",
                "",
                "",
            )
            .expect("trimmed");
        assert!(matches!(req.source, RestoreSource::Wif(w) if w == "Kabc123"));
    }

    #[test]
    fn begin_import_dump_source_carries_the_path() {
        let mut vm = OnboardingImportVm::new(); // default row = dump file
        let req = vm
            .begin_import(
                "imp",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "/tmp/dump.txt",
                "",
                "",
                "",
            )
            .expect("ready");
        assert!(
            matches!(req.source, RestoreSource::DumpFile(p) if p.as_path() == "/tmp/dump.txt"),
            "the path field reaches Core as RestoreSource::DumpFile"
        );
    }

    #[test]
    fn begin_import_xpub_source() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(2);
        let req = vm
            .begin_import(
                "watch",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "",
                "",
                "tpubABC",
                "",
            )
            .expect("ready");
        assert!(
            matches!(req.source, RestoreSource::Xpub(x) if x == "tpubABC"),
            "the xpub field reaches Core as RestoreSource::Xpub"
        );
    }

    // ── P7-W3: the Core wallet file (the fourth source) ────────────────────

    /// P7-W3: the wallet file's request carries the shared file row's path
    /// and the file's OWN password — empty = the file has none (`None`). A
    /// picked month is ignored (the file brings its own dates).
    #[test]
    fn begin_import_walletdat_carries_the_path_and_password() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        vm.birthday_selected(3); // picked: ignored for the wallet file
        let req = vm
            .begin_import(
                "imp",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "/tmp/wallet.dat",
                "",
                "",
                "C0re#pass",
            )
            .expect("ready");
        assert!(
            matches!(&req.source,
                RestoreSource::WalletDat { path, password }
                    if path.as_path() == "/tmp/wallet.dat"
                        && password.as_deref() == Some(&"C0re#pass".to_string())),
            "the file row's path and the password reach Core as RestoreSource::WalletDat"
        );
        assert_eq!(
            req.birthday, None,
            "the file brings its own dates (a picked month is ignored)"
        );
    }

    /// P7-W3: an empty "Raptoreum Core password" field means the file has
    /// no password — the request carries `None`.
    #[test]
    fn begin_import_walletdat_empty_password_is_none() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        let req = vm
            .begin_import(
                "imp",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "/tmp/wallet.dat",
                "",
                "",
                "",
            )
            .expect("ready");
        assert!(
            matches!(&req.source,
                RestoreSource::WalletDat { path, password }
                    if path.as_path() == "/tmp/wallet.dat" && password.is_none()),
            "an empty field is a plain file (password None)"
        );
    }

    /// P7-W3: an empty path is refused with the wallet file's own sentence
    /// (at the file row, like the dump's).
    #[test]
    fn begin_import_walletdat_empty_path_is_refused() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        assert!(
            vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "", "")
                .is_none(),
            "no path, no import"
        );
        assert_eq!(vm.source_error(), "Enter the path to your wallet.dat file");
        assert_eq!(vm.step(), Step::Form);
    }

    /// P7-W3: a wrong-password / needs-password refusal lands red at the
    /// password field (focus there; the file row's error line stays clean —
    /// the path stays), the form's red line clean too.
    #[test]
    fn apply_import_walletdat_password_refusal_lands_at_the_password_field() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        vm.begin_import(
            "imp",
            "Gu7$hYp2!kMz",
            "Gu7$hYp2!kMz",
            "/tmp/wallet.dat",
            "",
            "",
            "bad",
        )
        .expect("ready");
        let outcome = vm.apply_import(Err(CoreError::Other(
            "wallet.dat: wrong password for the master key".to_string(),
        )));
        assert_eq!(outcome, ImportOutcome::None);
        assert_eq!(vm.step(), Step::Form);
        assert!(
            !vm.dat_password_error().is_empty(),
            "the core's sentence lands at the password field"
        );
        assert_eq!(vm.dat_pw_focus_seq(), 1, "focus goes to the password field");
        assert_eq!(
            vm.source_error(),
            "",
            "the file row stays clean (the path stays)"
        );
        assert_eq!(vm.error(), "", "the form's red line stays clean");
    }

    /// P7-W3: a file refusal (not a wallet file, damaged, not supported,
    /// …) lands red at the file row with the core's sentence — the password
    /// field stays clean.
    #[test]
    fn apply_import_walletdat_file_refusal_lands_at_the_file_row() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        vm.begin_import(
            "imp",
            "Gu7$hYp2!kMz",
            "Gu7$hYp2!kMz",
            "/tmp/wallet.dat",
            "",
            "",
            "bad",
        )
        .expect("ready");
        let outcome = vm.apply_import(Err(CoreError::Other(
            "wallet.dat: the file could not be read (it is not a wallet file)".to_string(),
        )));
        assert_eq!(outcome, ImportOutcome::None);
        assert!(
            !vm.source_error().is_empty(),
            "the core's sentence lands at the file row"
        );
        assert_eq!(vm.source_focus_seq(), 1, "focus goes to the file row");
        assert_eq!(
            vm.dat_password_error(),
            "",
            "the password field stays clean"
        );
    }

    /// P7-W3 review: a wallet-file refusal clears the OTHER field's line —
    /// a file-row sentence clears the password field's line and vice versa,
    /// so only the field the new refusal names stays red.
    #[test]
    fn apply_import_walletdat_row_and_password_errors_clear_each_other() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        vm.begin_import(
            "imp",
            "Gu7$hYp2!kMz",
            "Gu7$hYp2!kMz",
            "/tmp/wallet.dat",
            "",
            "",
            "bad",
        )
        .expect("ready");

        // A file-row refusal lands red at the file row; the password field
        // is clean.
        vm.apply_import(Err(CoreError::Other(
            "wallet.dat: the file could not be read (it is not a wallet file)".to_string(),
        )));
        assert!(!vm.source_error().is_empty(), "the file row is red");
        assert_eq!(vm.dat_password_error(), "", "the password field is clean");

        // A password refusal lands red at the password field and CLEARS the
        // file row's line.
        vm.apply_import(Err(CoreError::Other(
            "wallet.dat: wrong password for the master key".to_string(),
        )));
        assert!(
            !vm.dat_password_error().is_empty(),
            "the password field is red"
        );
        assert_eq!(vm.source_error(), "", "the file row's line is cleared");

        // The other way round: a file-row refusal clears the password
        // field's line.
        vm.apply_import(Err(CoreError::Other(
            "wallet.dat: the file could not be read (it is not a wallet file)".to_string(),
        )));
        assert!(!vm.source_error().is_empty(), "the file row is red again");
        assert_eq!(vm.dat_password_error(), "", "the password field is cleared");
    }

    /// P7-W3: a wallet-file refusal that names neither field keeps the
    /// form's red line (the plain import sentence), like every other
    /// non-source failure today.
    #[test]
    fn apply_import_walletdat_other_refusal_keeps_the_form_line() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        vm.begin_import(
            "imp",
            "Gu7$hYp2!kMz",
            "Gu7$hYp2!kMz",
            "/tmp/wallet.dat",
            "",
            "",
            "",
        )
        .expect("ready");
        let outcome = vm.apply_import(Err(CoreError::Other(
            "restore: the wallet already exists".to_string(),
        )));
        assert_eq!(outcome, ImportOutcome::None);
        assert!(!vm.error().is_empty(), "the form's red line shows");
        assert_eq!(vm.source_error(), "");
        assert_eq!(vm.dat_password_error(), "");
    }

    /// P7-W3: switching the source clears the password field's error (the
    /// field itself leaves the form with the row).
    /// P6-X148: the Core password can be the new wallet's only when it meets
    /// the rule; the switch starts on; too weak is said once the field is
    /// left and goes as soon as it isn't.
    #[test]
    fn walletdat_the_core_password_is_kept_only_when_it_meets_the_rule() {
        const CORE_PW: &str = "Gu7$hYp2!kMz";
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        assert!(!vm.dat_keep(), "an empty field has nothing to keep");
        vm.dat_password_edited("short", "imp");
        assert!(!vm.dat_keep());
        assert!(!vm.dat_weak(), "not while it is being typed");
        vm.dat_password_left("short");
        assert!(vm.dat_weak());
        vm.dat_password_edited("shorter", "imp");
        assert!(vm.dat_weak(), "still too weak");
        vm.dat_password_edited(CORE_PW, "imp");
        assert!(!vm.dat_weak());
        assert!(vm.dat_rule_ok() && vm.dat_keep(), "kept by default");
        vm.dat_keep_changed(false);
        assert!(!vm.dat_keep(), "the user wants a new one");
        assert!(vm.dat_rule_ok(), "and can go back");
        vm.dat_keep_changed(true);
        assert!(vm.dat_keep());
        // The name counts in the rule: a password that is the name is weak.
        vm.dat_password_edited(CORE_PW, CORE_PW);
        assert!(!vm.dat_keep());
        vm.dat_password_edited(CORE_PW, "imp");
        assert!(vm.dat_keep());
        // Emptied: nothing to say, nothing to keep.
        vm.dat_password_edited("", "imp");
        vm.dat_password_left("");
        assert!(!vm.dat_keep() && !vm.dat_weak());
        // Another source never keeps it, and the choice starts afresh.
        vm.dat_password_edited(CORE_PW, "imp");
        vm.dat_keep_changed(false);
        vm.source_selected(0);
        assert!(!vm.dat_keep());
        vm.source_selected(3);
        assert!(!vm.dat_rule_ok());
        vm.dat_password_edited(CORE_PW, "imp");
        assert!(vm.dat_keep(), "on again for a fresh form");
    }

    #[test]
    fn walletdat_source_switch_clears_the_password_error() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(3);
        vm.begin_import(
            "imp",
            "Gu7$hYp2!kMz",
            "Gu7$hYp2!kMz",
            "/tmp/wallet.dat",
            "",
            "",
            "bad",
        )
        .expect("ready");
        vm.apply_import(Err(CoreError::Other(
            "wallet.dat: wrong password for the master key".to_string(),
        )));
        assert!(!vm.dat_password_error().is_empty());
        vm.source_selected(0);
        assert_eq!(vm.dat_password_error(), "", "a source switch clears it");
    }

    #[test]
    fn begin_import_request_becomes_the_frozen_wallet() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let wallet = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc123", "", "")
            .expect("ready")
            .into_wallet();
        assert_eq!(wallet.name, "imp");
        assert!(matches!(wallet.source, RestoreSource::Wif(_)));
        // P7-S3: the default ("I don't know") is still full history.
        assert_eq!(
            wallet.birthday, None,
            "default 'I don't know' = full history"
        );
    }

    /// P7-S3: a picked month reaches the request for WIF and xpub (the
    /// restore form's value for the same month), is kept while the source
    /// switches WIF ↔ xpub, is ignored for a dump (its file brings its own
    /// dates), and a leave of the form resets it with the cleared fields.
    #[test]
    fn begin_import_birthday_by_source_and_leave() {
        const PW: &str = "Gu7$hYp2!kMz";
        // Default: no pick → full history.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let req = vm
            .begin_import("imp", PW, PW, "", "Kabc123", "", "")
            .expect("ready");
        assert_eq!(req.birthday, None, "'I don't know' sends None");

        // A picked month reaches the WIF request — the restore form's value.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.birthday_selected(3);
        let req = vm
            .begin_import("imp", PW, PW, "", "Kabc123", "", "")
            .expect("ready");
        assert_eq!(
            req.birthday,
            Some(birthday_unix(3, vm.now()).expect("in range")),
            "the request carries the restore form's unix value"
        );
        // Same month on the restore form itself: byte-for-byte the same unix
        // time (the card's equivalence — not just the shared helper).
        let rvm = super::super::onboarding_restore::OnboardingRestoreVm::with_now(vm.now());
        let mut rvm = rvm;
        rvm.birthday_selected(3);
        assert_eq!(
            req.birthday,
            rvm.birthday_unix(),
            "import's request == the restore form's for the same month"
        );

        // Kept for the WIF ↔ xpub switch; ignored for a dump; kept when back.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.birthday_selected(3);
        vm.source_selected(2);
        let req = vm
            .begin_import("imp", PW, PW, "", "", "tpubABC", "")
            .expect("xpub ready");
        assert!(req.birthday.is_some(), "the xpub request keeps the pick");
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.birthday_selected(3);
        vm.source_selected(0);
        let req = vm
            .begin_import("imp", PW, PW, "/tmp/dump.txt", "", "", "")
            .expect("dump ready");
        assert_eq!(
            req.birthday, None,
            "a dump's own dates stand (pick ignored)"
        );

        // A leave of the form resets the pick (the cleared fields' rule).
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.birthday_selected(3);
        vm.clear_checklist();
        assert_eq!(
            vm.birthday_sel(),
            0,
            "a fresh visit starts at 'I don't know'"
        );
    }

    #[test]
    fn begin_import_validates_name_password_confirm() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "", "")
                .is_none(),
            "empty name"
        );
        assert!(!vm.name_error().is_empty());

        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("imp", "", "", "", "Kabc", "", "").is_none(),
            "empty password"
        );
        assert_eq!(vm.password_error(), "Choose a password");

        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("imp", "Gu7$hYp2!kMz", "pw-b", "", "Kabc", "", "")
                .is_none(),
            "mismatched confirm"
        );
        assert_eq!(vm.confirm_error(), "The passwords don't match");
        assert_eq!(vm.step(), Step::Form, "no request was fired");
    }

    #[test]
    fn begin_import_empty_selected_source_is_a_field_error() {
        // Each row's own empty-field message (decision 3's error paths).
        for (sel, dp, w, x, msg) in [
            (0_i32, "", "", "", "Enter the path to your dumpwallet file"),
            (1, "", "", "", "Enter your WIF private key"),
            (2, "", "", "", "Enter your account xpub"),
        ] {
            let mut vm = OnboardingImportVm::new();
            vm.source_selected(sel);
            assert!(
                vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", dp, w, x, "")
                    .is_none(),
                "source {sel} with an empty field"
            );
            assert_eq!(vm.source_error(), msg);
            assert_eq!(vm.step(), Step::Form);
        }
    }

    #[test]
    fn selecting_a_row_clears_the_previous_error() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "", "");
        assert_eq!(vm.source_error(), "Enter your WIF private key");
        vm.source_selected(2);
        assert_eq!(
            vm.source_error(),
            "",
            "switching rows resets the field error"
        );
        assert_eq!(vm.source_sel(), Source::Xpub);
    }

    #[test]
    fn double_submit_and_stale_result_converges_on_the_wallet() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "", "")
            .expect("first submit");
        assert!(
            vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "", "")
                .is_none(),
            "no second submit while in flight"
        );

        vm.cancel_import();
        assert_eq!(
            vm.apply_import(Ok(info("imp"))),
            ImportOutcome::PausedConverge,
            "P5-FX-004b: a result after cancel converges on the wallet"
        );
        assert!(vm.created(), "UI and Core agree a wallet exists");
        assert_eq!(vm.step(), Step::Form);
    }

    #[test]
    fn apply_import_success_and_failure() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(2);
        let _ = vm
            .begin_import(
                "watch",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "",
                "",
                "tpubABC",
                "",
            )
            .expect("submit");
        assert_eq!(
            vm.apply_import(Ok(info("watch"))),
            ImportOutcome::ScanRunning
        );
        assert!(vm.created());
        assert_eq!(
            vm.step(),
            Step::Importing,
            "the screen stays through the first scan"
        );
        assert!(vm.scan_in_progress());
        assert!(vm.error().is_empty());

        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "garbage", "", "")
            .expect("submit");
        assert_eq!(
            vm.apply_import(Err(CoreError::Other("bad WIF (base58check)".into()))),
            ImportOutcome::None
        );
        assert_eq!(vm.step(), Step::Form);
        assert_eq!(
            vm.error(),
            "Couldn't import the wallet. Check what you entered and try again"
        );
        assert!(vm.progress().is_empty());
    }

    #[test]
    fn cancel_returns_to_form_and_keeps_state() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "", "")
            .expect("submit");
        vm.sync_progress(&scan_mid());
        assert_eq!(vm.progress(), "Scanning blocks");
        assert_eq!(vm.cancel_import(), CancelImportOutcome::PreVault);
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.import_in_flight());
        assert!(vm.progress().is_empty() && vm.blocks_line().is_empty());
        // P5-FX-014: the WIF clears on cancel (the AppVm wipes the field;
        // the VM itself holds no WIF copy).
        assert_eq!(vm.error(), "Import cancelled — the WIF was cleared");
        assert!(!vm.created());
        // Cancel at the form is a no-op.
        assert_eq!(vm.cancel_import(), CancelImportOutcome::None);
    }

    /// A scripted mid-scan `SyncProgress` (P5-FX-020c numbers).
    fn scan_mid() -> SyncProgress {
        SyncProgress {
            phase: SyncPhase::Scanning,
            height: 1_000,
            target_height: 120_000,
            peers: 3,
            eta_secs: Some(3_000),
            last_error: None,
            next_retry_secs: None,
            uncovered_below: None,
        }
    }

    #[test]
    fn sync_progress_drives_the_line_and_settles_to_services() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "", "")
            .expect("submit");
        let mut p = scan_mid();
        assert!(!vm.sync_progress(&p), "mid-scan does not settle");
        assert_eq!(vm.blocks_line(), "Block 1,000 of 120,000", "real numbers");

        let info = info("imp");
        assert_eq!(vm.apply_import(Ok(info)), ImportOutcome::ScanRunning);
        assert!(vm.scan_in_progress());
        assert!(!vm.sync_progress(&p), "still below the target");

        p.phase = SyncPhase::SteadyState;
        p.height = p.target_height;
        assert!(vm.sync_progress(&p), "reached the target — settled");
        assert_eq!(vm.step(), Step::Done, "services come after the scan");
        assert!(vm.progress().is_empty());
        assert!(!vm.sync_progress(&p), "the screen has moved on");
    }

    #[test]
    fn sync_progress_ignored_outside_importing() {
        let mut vm = OnboardingImportVm::new();
        assert!(!vm.sync_progress(&scan_mid()));
        assert!(vm.progress().is_empty(), "no progress line at the form");
    }

    /// P6-X135: a pasted key the parser cannot read is refused BEFORE
    /// anything is cleared (the AppVm calls this where `import-requested`
    /// is wired, before `begin_import` and before the password is read
    /// out): the field says it there — the same fixed sentence a failed
    /// import shows — nothing is sent, and the passwords and the key stay
    /// as typed.
    #[test]
    fn x135_a_wrong_key_is_caught_before_anything_is_cleared() {
        // The WIF row.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(!vm.source_precheck("Kabc123", ""));
        assert_eq!(
            vm.source_error(),
            "That private key can't be read. Paste it again, complete and without changes"
        );
        assert_eq!(vm.step(), Step::Form, "nothing is sent");
        assert!(!vm.import_in_flight());
        assert!(
            vm.password.as_str().is_empty(),
            "the password stays as typed"
        );
        // The xpub row: the account xpub gets its own sentence.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(2);
        assert!(!vm.source_precheck("", "tpubABC"));
        assert_eq!(
            vm.source_error(),
            "That extended key can't be read. Paste it again, complete and without changes"
        );
        assert_eq!(vm.step(), Step::Form, "nothing is sent");
        assert!(!vm.import_in_flight());
        // Empty fields are not judged here — begin_import says them.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(vm.source_precheck("", ""));
        assert!(vm.source_error().is_empty());
        // The dump-file row passes to Core (the file itself is judged there).
        let mut vm = OnboardingImportVm::new();
        assert!(vm.source_precheck("", ""));
        assert!(vm.source_error().is_empty());
    }

    /// P6-X135: a good WIF (throwaway, generated in the test) passes the
    /// pre-check and goes on to be sent.
    #[test]
    fn x135_a_good_wif_passes_the_precheck() {
        let mut vm = OnboardingImportVm::new(); // the production default chain
        vm.source_selected(1);
        // A valid mainnet WIF for a throwaway key (the all-0x07 key the
        // rl-core vector uses; test data, not a secret).
        let wif = "KwTNVQ9B4wXUfnTF6e1EQkTHJwbzeFGYyK7NdopxuJjQYvQkAxtA";
        assert!(vm.source_precheck(wif, ""), "a readable key passes");
        assert!(vm.source_error().is_empty());
        let req = vm
            .begin_import("i", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", wif, "", "")
            .expect("ready");
        assert!(matches!(req.source, RestoreSource::Wif(_)));
    }

    /// P6-X135: a Core refusal about the source lands in the source's own
    /// field (red, scrolled to, focused — the seq bump); a refusal about
    /// something else stays in the bar's red line.
    #[test]
    fn x135_a_core_refusal_is_routed_to_the_source_field() {
        // A key Core cannot read: the field gets the same fixed sentence.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.begin_import("i", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc123", "", "")
            .expect("ready");
        assert!(vm.import_in_flight());
        let out = vm.apply_import(Err(CoreError::Other(
            "WIF at line 0: base58 check failed".to_string(),
        )));
        assert_eq!(out, ImportOutcome::None);
        assert_eq!(
            vm.source_error(),
            "That private key can't be read. Paste it again, complete and without changes"
        );
        assert!(vm.error().is_empty(), "the bar line stays quiet");
        assert_eq!(
            vm.source_focus_seq(),
            1,
            "the form scrolls to the field and focuses it"
        );
        // A file Core cannot read as a dump: the same routing.
        let mut vm = OnboardingImportVm::new();
        vm.begin_import(
            "i",
            "Gu7$hYp2!kMz",
            "Gu7$hYp2!kMz",
            "/tmp/dump.txt",
            "",
            "",
            "",
        )
        .expect("ready");
        let out = vm.apply_import(Err(CoreError::Io(
            "failed to read dump file /tmp/dump.txt: No such file".to_string(),
        )));
        assert_eq!(out, ImportOutcome::None);
        assert_eq!(
            vm.source_error(),
            "That file can't be read as a Raptoreum Core dump. Choose the file that dumpwallet wrote"
        );
        assert!(vm.error().is_empty());
        // Anything else (not about the source) stays in the bar.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.begin_import("i", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc123", "", "")
            .expect("ready");
        let out = vm.apply_import(Err(CoreError::AlreadyRunning));
        assert_eq!(out, ImportOutcome::None);
        assert!(vm.source_error().is_empty());
        assert!(!vm.error().is_empty());
        assert_eq!(vm.source_focus_seq(), 0);
    }

    /// P6-X135: the WIF / xpub field blurred while not empty is judged
    /// like the submit pre-check (P6-X121-f1's blur path); an empty blur
    /// says nothing; a blur from a non-selected row (the row changed
    /// before it landed) is ignored.
    #[test]
    fn x135_blurring_a_key_field_judges_it() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        vm.source_blurred(1, "   ");
        assert!(
            vm.source_error().is_empty(),
            "an empty field says nothing yet"
        );
        vm.source_blurred(1, "Kabc123");
        assert_eq!(
            vm.source_error(),
            "That private key can't be read. Paste it again, complete and without changes"
        );
        // The row switched to xpub before the WIF blur landed: the
        // selection cleared the field's error, and the stale blur changes
        // nothing (it is from the row that is no longer selected).
        vm.source_selected(2);
        assert!(vm.source_error().is_empty());
        vm.source_blurred(1, "Kabc123");
        assert!(
            vm.source_error().is_empty(),
            "the stale blur changes nothing"
        );
        // An edited field clears its error (P6-X121).
        vm.source_edited();
        assert!(vm.source_error().is_empty());
        // The xpub field, while not empty.
        vm.source_blurred(2, "tpubABC");
        assert_eq!(
            vm.source_error(),
            "That extended key can't be read. Paste it again, complete and without changes"
        );
        // A blur never takes the focus back: the user is on the way out.
        assert_eq!(vm.source_focus_seq(), 0);
    }

    /// P6-X135: the focus goes to the source field only when it is the first
    /// field in error.
    #[test]
    fn x135_an_earlier_field_in_error_keeps_the_focus() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "", "")
                .is_none()
        );
        assert!(!vm.name_error().is_empty() && !vm.source_error().is_empty());
        assert_eq!(vm.source_focus_seq(), 0, "the name field is first");
        assert!(
            vm.begin_import("i", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "", "")
                .is_none()
        );
        assert_eq!(vm.source_focus_seq(), 1);
    }

    /// An importing VM whose import result has landed (the first scan
    /// runs).
    fn x60_importing() -> OnboardingImportVm {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "", "")
            .expect("submit");
        assert_eq!(vm.apply_import(Ok(info("imp"))), ImportOutcome::ScanRunning);
        vm
    }

    fn x60_sync(phase: SyncPhase, height: u32, target: u32) -> SyncProgress {
        SyncProgress {
            phase,
            height,
            target_height: target,
            ..scan_mid()
        }
    }

    /// P6-X60: the import screen shows the phase and the real numbers with
    /// the restore screen's line-set — headers, then a header extension below
    /// the store's base (a key import, an old birthday). Before, the line was
    /// one "Importing… <phase>" string and never reached the screen. P6-X118:
    /// the scan's lines are Home's; a scan line from before the scan runs
    /// shows no scan estimate here.
    #[test]
    fn x60_import_lines_follow_headers_then_the_extension() {
        let mut vm = x60_importing();
        let none = ScanContext::default();
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 0, 0), &none));
        assert_eq!(vm.progress(), "Downloading headers");
        assert!(!vm.bar_visible(), "no bar before the target is known");
        assert_eq!(
            vm.blocks_line(),
            "",
            "the done height is 0 — the line is not shown (P6-X135)"
        );
        assert_eq!(vm.eta_line(), "");
        assert_eq!(
            vm.step(),
            Step::Importing,
            "a 0 of 0 headers line is not a finished scan"
        );

        let ext = ScanContext {
            extension: Some((12_000, 400_000)),
            ..ScanContext::default()
        };
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 1_500_000, 1_500_000), &ext));
        assert_eq!(vm.progress(), "Downloading older headers");
        assert!(vm.bar_visible());
        assert!((vm.bar_fraction() - 0.03).abs() < 1e-9);
        assert_eq!(vm.blocks_line(), "Header 12,000 of 400,000");
        assert_eq!(vm.eta_line(), "");
        assert_eq!(vm.peers_line(), "3 peers");

        assert!(!vm.sync_progress_in(&scan_mid(), &none));
        assert_eq!(vm.blocks_line(), "Block 1,000 of 120,000");
        assert_eq!(vm.eta_line(), "", "Core's scan estimate is Home's");
    }

    /// P6-X118: the header download's time left, from a clock.
    #[test]
    fn x118_import_shows_the_time_left_of_the_headers() {
        let mut vm = x60_importing();
        for i in 0..=30_u64 {
            vm.set_time_ms(Some(i64::try_from(i).expect("small") * 2_000));
            let ext = ScanContext {
                extension: Some((i * 10_000, 1_000_000)),
                ..ScanContext::default()
            };
            vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 1_500_000, 1_500_000), &ext);
        }
        assert!(
            vm.eta_line().starts_with("About 2 min left, ready "),
            "{}",
            vm.eta_line()
        );
        let _ = vm.cancel_import();
        assert_eq!(vm.eta_line(), "", "gone with the step");
    }

    /// P6-X60: the bar follows the phase — down while the target is
    /// unknown, the header bar (P6-X118) during the headers and a header
    /// extension, and gone once the screen leaves.
    #[test]
    fn x60_bar_state_follows_the_phase() {
        let mut vm = x60_importing();
        let none = ScanContext::default();
        assert!(!vm.bar_visible(), "the placeholder has no bar");
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 0, 0), &none);
        assert!(!vm.bar_visible());
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 30_000, 120_000), &none);
        assert!(vm.bar_visible());
        assert_eq!(vm.bar_fraction(), 0.0, "counted from the first height seen");
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 75_000, 120_000), &none);
        assert!((vm.bar_fraction() - 0.05).abs() < 1e-9);
        let ext = ScanContext {
            extension: Some((1, 4)),
            ..ScanContext::default()
        };
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 0, 0), &ext);
        assert!(vm.bar_visible(), "the extension has the rest of the bar");
        assert!((vm.bar_fraction() - (0.05 + 0.95 * 0.25)).abs() < 1e-9);
        assert!(vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 120_000, 120_000), &none));
        assert!(!vm.bar_visible(), "the screen has left");
        assert_eq!(vm.bar_fraction(), 0.0);
    }

    /// P6-X118 (owner decision 11-29): the screen is over when the block scan
    /// begins, not when it settles: what follows (the growth rescan's pass, a
    /// withheld check) is Home's to say. The end is reported once.
    #[test]
    fn x118_the_import_screen_ends_when_the_scan_begins() {
        let mut vm = OnboardingImportVm::new();
        vm.mode_selected(0);
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "", "")
            .expect("submit");
        let none = ScanContext::default();
        // Before the vault exists nothing ends the screen.
        for height in [1_000, 2_000, 3_000] {
            assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, height, 120_000), &none));
        }
        assert_eq!(vm.apply_import(Ok(info("imp"))), ImportOutcome::ScanRunning);
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 0, 120_000), &none));
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1_000, 120_000), &none));
        assert_eq!(vm.step(), Step::Importing);
        assert!(vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 5_000, 120_000), &none));
        assert_eq!(vm.step(), Step::Done);
        assert!(!vm.scan_in_progress());
        assert!(vm.progress().is_empty() && vm.step_rows().is_empty());
        for height in [9_000, 120_000] {
            assert!(
                !vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, height, 120_000), &none),
                "once"
            );
        }
    }

    #[test]
    fn debug_output_never_carries_the_password() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import(
                "imp",
                "Hunter2-Secret!q",
                "Hunter2-Secret!q",
                "",
                "Kabc",
                "",
                "",
            )
            .expect("submit");
        let s = format!("{vm:?}");
        assert!(!s.contains("Hunter2-Secret!q"), "redacted: {s}");
        assert!(s.contains("<redacted>"));
    }

    // ── P5-FX-021: the xpub hint per chain + Core's restore warnings ────────

    /// The xpub placeholder names the coin type the wallet actually uses
    /// (mainnet `m/44'/200'/0'`, regtest `m/44'/1'/0'`) — a wrong path would
    /// import an empty watch-only wallet.
    #[test]
    fn xpub_hint_per_chain() {
        let mut vm = OnboardingImportVm::new();
        vm.set_chain(Chain::Mainnet);
        assert_eq!(vm.xpub_hint(), "m/44'/200'/0'");
        vm.set_chain(Chain::Regtest);
        assert_eq!(vm.xpub_hint(), "m/44'/1'/0'");
        // The production default is mainnet (config.rs); set_gui_settings
        // overrides it at bootstrap.
        assert_eq!(OnboardingImportVm::new().xpub_hint(), "m/44'/200'/0'");
    }

    fn info_with_warnings(name: &str, warnings: &[&str]) -> WalletInfo {
        WalletInfo {
            name: name.to_string(),
            created_at: 1_700_000_000,
            words: None,
            xpub: Some("xpub-test".to_string()),
            warnings: warnings.iter().map(ToString::to_string).collect(),
        }
    }

    /// A dump that holds P2SH/multisig funds returns Core's warnings; the VM
    /// keeps them (one line each) so the services screen can tell the user what
    /// the import left behind.
    #[test]
    fn apply_import_captures_the_restore_warnings() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(0);
        let _ = vm
            .begin_import(
                "imp",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "/tmp/dump.txt",
                "",
                "",
                "",
            )
            .expect("submit");
        assert_eq!(
            vm.apply_import(Ok(info_with_warnings(
                "imp",
                &[
                    "account 1 missing from the dump",
                    "2 P2SH scripts not restored (v0 has no P2SH)",
                ]
            ))),
            ImportOutcome::ScanRunning
        );
        assert!(vm.created());
        let w = vm.warnings();
        assert_eq!(
            w,
            &[
                "account 1 missing from the dump",
                "2 P2SH scripts not restored (v0 has no P2SH)"
            ][..],
            "both lines are kept, in order"
        );

        // A clean import keeps no warnings.
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(0);
        let _ = vm
            .begin_import(
                "clean",
                "Gu7$hYp2!kMz",
                "Gu7$hYp2!kMz",
                "/tmp/dump.txt",
                "",
                "",
                "",
            )
            .expect("submit");
        assert_eq!(
            vm.apply_import(Ok(info("clean"))),
            ImportOutcome::ScanRunning
        );
        assert!(vm.warnings().is_empty(), "a clean dump has no warnings");
    }

    // ── P6-X63b: the Private / Fast choice, the steps and the total bar ──

    /// P6-X63b (the owner, 11-27): Fast is the default; the request carries the
    /// pick, and Private (picked through `mode_selected`) imports in place.
    #[test]
    fn x63b_fast_is_the_default_and_the_request_carries_the_pick() {
        let mut vm = OnboardingImportVm::new();
        assert_eq!(vm.mode(), Mode::Fast, "Fast is preselected");
        vm.source_selected(1);
        let req = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "", "")
            .expect("submit");
        assert!(req.fast, "a Fast import asks for the fast path");
        let mut vm = OnboardingImportVm::new();
        vm.mode_selected(0);
        assert_eq!(vm.mode(), Mode::Private);
        vm.mode_selected(7); // out of range: ignored
        assert_eq!(vm.mode(), Mode::Private);
        vm.source_selected(1);
        let req = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "", "")
            .expect("submit");
        assert!(!req.fast, "a Private import stays P2P only");
    }

    fn x63b_rows(vm: &OnboardingImportVm) -> Vec<(&'static str, StepState)> {
        vm.step_rows()
            .iter()
            .map(|r| (r.kind.name(), r.state))
            .collect()
    }

    fn x63b_now(vm: &OnboardingImportVm) -> Option<&'static str> {
        vm.step_rows()
            .iter()
            .find(|r| r.state == StepState::Now)
            .map(|r| r.kind.name())
    }

    /// P6-X63b: a Fast import's steps follow the phases (connect, headers,
    /// the Electrum exchange), and the one bar is the running step's. P6-X118:
    /// the scan above what the servers proved ends the screen.
    #[test]
    fn x63b_fast_import_steps_follow_the_phases() {
        use rl_core::spv::FastRestoreStatus;
        let mut vm = x60_importing();
        assert_eq!(x63b_rows(&vm).len(), 3, "the Fast list, up to the scan");
        assert_eq!(x63b_now(&vm), Some("Connect to the network"));
        let none = ScanContext::default();
        let asking = ScanContext {
            fast: Some(FastRestoreStatus::Asking),
            ..ScanContext::default()
        };
        let done = ScanContext {
            fast: Some(FastRestoreStatus::Done),
            ..ScanContext::default()
        };
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Idle, 0, 0), &none));
        assert_eq!(x63b_now(&vm), Some("Connect to the network"));
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 60_000, 120_000), &none));
        assert_eq!(x63b_now(&vm), Some("Download block headers"));
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &asking));
        assert_eq!(x63b_now(&vm), Some("Ask the Electrum servers"));
        assert_eq!(vm.progress(), "Asking the Electrum servers");
        assert!(
            !vm.bar_visible(),
            "no scan numbers while the servers answer"
        );
        let counted = ScanContext {
            payments: Some((1, 4)),
            ..asking
        };
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &counted));
        assert!(vm.bar_visible());
        assert!((vm.bar_fraction() - 0.25).abs() < 1e-9, "the payments");
        // The line sent again when the servers are done: still this screen.
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &done));
        assert_eq!(
            x63b_rows(&vm),
            [
                ("Connect to the network", StepState::Done),
                ("Download block headers", StepState::Done),
                ("Ask the Electrum servers", StepState::Now),
            ]
        );
        assert_eq!(vm.note_line(), "", "the servers answered: no fallback line");
        assert!(vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 119_000, 120_000), &done));
        assert!(vm.step_rows().is_empty(), "the rows leave with the step");
    }

    /// P6-X63b: Private lists no Electrum step; P6-X118: nor the scan.
    #[test]
    fn x63b_private_import_steps() {
        let mut vm = OnboardingImportVm::new();
        vm.mode_selected(0);
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "", "")
            .expect("submit");
        assert_eq!(vm.apply_import(Ok(info("imp"))), ImportOutcome::ScanRunning);
        let names: Vec<_> = x63b_rows(&vm).iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["Connect to the network", "Download block headers"]);
    }

    /// P6-X63b: Fast with no reachable server falls back to the P2P scan:
    /// the plain line shows and the list becomes the Private one; a Fast pick
    /// run as Private never shows the line.
    #[test]
    fn x63b_fast_unreachable_shows_the_fallback_line() {
        use rl_core::spv::FastRestoreStatus;
        let mut vm = x60_importing();
        let none = ScanContext::default();
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 120_000, 120_000), &none);
        let unreachable = ScanContext {
            fast: Some(FastRestoreStatus::Unreachable),
            ..ScanContext::default()
        };
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &unreachable));
        assert_eq!(
            vm.note_line(),
            "Couldn't reach the Electrum servers. Using the peer-to-peer network instead (slower, more private)."
        );
        assert_eq!(x63b_rows(&vm).len(), 2, "the Private list");
        assert_eq!(x63b_now(&vm), Some("Download block headers"));
        assert!(vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 4_001, 120_000), &unreachable));
        assert!(vm.fell_back_unreachable(), "it outlives the screen");
        // A Fast pick that runs Private after all (no startup config).
        let mut p = x60_importing();
        p.scan_as_private();
        p.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &unreachable);
        assert_eq!(p.note_line(), "");
        assert_eq!(x63b_rows(&p).len(), 2);
    }

    /// P6-X151 (the owner's test, 12-01): the first filter shows what Core
    /// writes — `wallet.dat`, its dated backups, a named wallet's — and not
    /// everything (the dialogs match `*.` and each entry, with `*` and `?`).
    #[test]
    fn x151_the_wallet_file_filter_shows_cores_own_names() {
        fn like(pattern: &[u8], name: &[u8]) -> bool {
            match (pattern.first(), name.first()) {
                (None, None) => true,
                (Some(b'*'), _) => {
                    like(&pattern[1..], name) || (!name.is_empty() && like(pattern, &name[1..]))
                }
                (Some(b'?'), Some(_)) => like(&pattern[1..], &name[1..]),
                (Some(p), Some(n)) => p.eq_ignore_ascii_case(n) && like(&pattern[1..], &name[1..]),
                _ => false,
            }
        }
        let shown = |name: &str| {
            OnboardingImportVm::IMPORT_WALLET_DAT_FILTERS[0]
                .extensions
                .iter()
                .any(|e| like(format!("*.{e}").as_bytes(), name.as_bytes()))
        };
        for name in [
            "wallet.dat",
            "Wallet.DAT",
            "wallet.dat.2026-12-01-21-22",
            "nodes.dat.2026-03-05-01-11",
            "rewards.2026-03-05-01-11",
            "wallet.bak",
            "wallet.dat.old",
        ] {
            assert!(shown(name), "{name}");
        }
        for name in ["notes.txt", "wallet", "photo.2026.jpg", "wallet.dat2"] {
            assert!(!shown(name), "{name}");
        }
    }
}
