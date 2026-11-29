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

use super::messages::{self, WalletSetup};
use super::onboarding_restore::Mode;
use super::onboarding_restore::{
    RestoreLines, ScanContext, first_scan_settled, idle_lines, scan_lines,
};
use super::password_checklist::{self, PasswordChecklist};
use super::scan_steps::{ScanSteps, StepRow};
use rl_core::Chain;
use rl_core::api::{
    CoreError, RestoreSource, RestoreWallet, SecretString, SyncProgress, WalletInfo,
};
use std::fmt;
use std::path::PathBuf;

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

/// The source the form is showing (the three selection rows, decision 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A `dumpwallet` file path.
    DumpFile,
    /// A WIF private key.
    Wif,
    /// An account xpub (watch-only).
    Xpub,
}

impl Source {
    /// The row index (0 = dump file, 1 = WIF, 2 = xpub).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            Source::DumpFile => 0,
            Source::Wif => 1,
            Source::Xpub => 2,
        }
    }

    /// From a row index (out-of-range falls back to the first row).
    #[must_use]
    pub const fn from_discriminant(d: i32) -> Self {
        match d {
            1 => Source::Wif,
            2 => Source::Xpub,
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
}

impl ImportRequest {
    /// Move into the frozen `RestoreWallet` request (api.rs). Full-history
    /// birthday — v0's import carries no user date (the `rl-cli` mapping).
    pub fn into_wallet(self) -> RestoreWallet {
        RestoreWallet {
            name: self.name,
            password: self.password,
            source: self.source,
            birthday: None,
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
    /// P6-X63b: the importing step's step list and total bar.
    steps: ScanSteps,
    /// Field error for the SELECTED source ("" = none).
    source_error: String,
    /// Step-level error (import failure / cancel note).
    error: String,
    import_in_flight: bool,
    /// The first scan is running (the result landed, the screen stays up
    /// with the real progress line + Cancel — P5-FX-004b item 2; cleared
    /// when the scan settles or a cancel leaves the screen).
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
}

impl OnboardingImportVm {
    /// A fresh VM (form step, dump-file row, no errors).
    #[must_use]
    pub fn new() -> Self {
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
            steps: ScanSteps::new(true),
            source_error: String::new(),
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

    /// The ETA line ("in 50 min"; "" while Core has no rate).
    #[must_use]
    pub fn eta_line(&self) -> &str {
        self.lines.as_ref().map_or("", |l| l.eta.as_str())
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
            self.steps.rows()
        } else {
            Vec::new()
        }
    }

    /// P6-X63b: the total bar's fill, 0..=1.
    #[must_use]
    pub fn total_fraction(&self) -> f64 {
        if self.lines.is_some() {
            self.steps.total()
        } else {
            0.0
        }
    }

    /// P6-X63b: the "using the peer-to-peer network instead" line.
    #[must_use]
    pub fn note_line(&self) -> &'static str {
        if self.lines.is_some() {
            self.steps.note_line()
        } else {
            ""
        }
    }

    /// P6-X63b: this import's Fast pick reached no Electrum server and the
    /// P2P scan ran instead (the line's cause; it outlives the screen, so a
    /// check after the scan settled still reads it).
    #[must_use]
    pub const fn fell_back_unreachable(&self) -> bool {
        self.steps.unreachable()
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
        self.steps = ScanSteps::new(false);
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

    /// A source row was picked (0/1/2): switches the field and clears its
    /// error (a different field is now in play).
    pub fn source_selected(&mut self, n: i32) {
        self.source_sel = Source::from_discriminant(n);
        self.source_error.clear();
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
    }

    /// The password field was cleared (leaving the screen, a result).
    pub fn clear_checklist(&mut self) {
        self.checklist.clear();
    }

    /// Validate the form and capture the submit (mirrors
    /// `onboarding_restore::begin_restore`): the name, the vault password
    /// (twice) and the selected source's field. Returns the request when
    /// the form is ready; otherwise the field errors are set and `None`.
    ///
    /// The secrets are KEPT until the result returns (the AppVm needs the
    /// password for `restore_wallet`); they clear inside `apply_import`.
    pub fn begin_import(
        &mut self,
        name: &str,
        password: &str,
        confirm: &str,
        dump_path: &str,
        wif: &str,
        xpub: &str,
    ) -> Option<ImportRequest> {
        if self.step != Step::Form || self.import_in_flight {
            return None;
        }
        let name_err = name_error_for(name);
        self.name_error = name_err.map(ToOwned::to_owned).unwrap_or_default();
        if password.is_empty() {
            self.password_error = "choose a password".to_string();
        } else {
            // P6-V20: Core's rule (the button is disabled until it passes).
            self.password_error =
                password_checklist::problem_message(password, name).unwrap_or_default();
        }
        if password != confirm {
            self.confirm_error = "the passwords don't match".to_string();
        } else {
            self.confirm_error.clear();
        }
        let source = match self.source_sel {
            Source::DumpFile if dump_path.trim().is_empty() => {
                self.source_error = "enter the path to your dumpwallet file".to_string();
                None
            }
            Source::Wif if wif.trim().is_empty() => {
                self.source_error = "enter your WIF private key".to_string();
                None
            }
            Source::Xpub if xpub.trim().is_empty() => {
                self.source_error = "enter your account xpub".to_string();
                None
            }
            Source::DumpFile => Some(RestoreSource::DumpFile(PathBuf::from(dump_path.trim()))),
            Source::Wif => Some(RestoreSource::Wif(wif.trim().to_string())),
            Source::Xpub => Some(RestoreSource::Xpub(xpub.trim().to_string())),
        };
        let ready = self.name_error.is_empty()
            && self.password_error.is_empty()
            && self.confirm_error.is_empty()
            && self.source_error.is_empty()
            && source.is_some();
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
        self.steps = ScanSteps::new(self.mode == Mode::Fast);
        self.step = Step::Importing;
        self.import_in_flight = true;
        Some(ImportRequest {
            name: self.name.clone(),
            password: self.password.clone(),
            source,
            fast: self.mode == Mode::Fast,
        })
    }

    /// A `Sync` event reached the app (AppVm forwards the flush): drives
    /// the importing step's lines with the real numbers while the import
    /// (or its first scan) runs — the restore screen's mapping (P6-X60:
    /// headers, a header extension, then scanning X of Y with the ETA).
    /// Returns `true` when the FIRST SCAN SETTLED (the screen routes on to
    /// services; P5-FX-004b item 2) — the settle gate is the restore
    /// screen's, `onboarding_restore::first_scan_settled`.
    pub fn sync_progress(&mut self, p: &SyncProgress) -> bool {
        self.sync_progress_in(p, &ScanContext::read())
    }

    /// [`Self::sync_progress`] with what Core is doing beside the numbers
    /// given (P6-X60; the seam for tests — the live path reads rl-core's
    /// slots). Never settles during a growth rescan pass, a step or a
    /// header extension.
    pub fn sync_progress_in(&mut self, p: &SyncProgress, ctx: &ScanContext) -> bool {
        if self.step != Step::Importing {
            return false;
        }
        self.lines = Some(scan_lines(p, ctx));
        self.steps.update(p, ctx);
        if self.scan_in_progress && first_scan_settled(p, ctx) {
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
        self.error = "import cancelled — the WIF was cleared".to_string();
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
                    // The screen is still up: keep it through the first
                    // scan (P5-FX-004b item 2).
                    self.step = Step::Importing;
                    self.scan_in_progress = true;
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
                // Kind-only log: an import error must never carry key text.
                self.error = messages::wallet_setup_failed(WalletSetup::Import, &e);
                ImportOutcome::None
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
            .field("password", &"<redacted>")
            .field("name_error", &self.name_error)
            .field("password_error", &self.password_error)
            .field("confirm_error", &self.confirm_error)
            .field("source_error", &self.source_error)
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
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc123", "")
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
            .begin_import("i", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "  Kabc123  ", "")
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
            .begin_import("watch", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "tpubABC")
            .expect("ready");
        assert!(
            matches!(req.source, RestoreSource::Xpub(x) if x == "tpubABC"),
            "the xpub field reaches Core as RestoreSource::Xpub"
        );
    }

    #[test]
    fn begin_import_request_becomes_the_frozen_wallet() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let wallet = vm
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc123", "")
            .expect("ready")
            .into_wallet();
        assert_eq!(wallet.name, "imp");
        assert!(matches!(wallet.source, RestoreSource::Wif(_)));
        assert_eq!(wallet.birthday, None, "v0 import = full history");
    }

    #[test]
    fn begin_import_validates_name_password_confirm() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "")
                .is_none(),
            "empty name"
        );
        assert!(!vm.name_error().is_empty());

        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("imp", "", "", "", "Kabc", "").is_none(),
            "empty password"
        );
        assert_eq!(vm.password_error(), "choose a password");

        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        assert!(
            vm.begin_import("imp", "Gu7$hYp2!kMz", "pw-b", "", "Kabc", "")
                .is_none(),
            "mismatched confirm"
        );
        assert_eq!(vm.confirm_error(), "the passwords don't match");
        assert_eq!(vm.step(), Step::Form, "no request was fired");
    }

    #[test]
    fn begin_import_empty_selected_source_is_a_field_error() {
        // Each row's own empty-field message (decision 3's error paths).
        for (sel, dp, w, x, msg) in [
            (0_i32, "", "", "", "enter the path to your dumpwallet file"),
            (1, "", "", "", "enter your WIF private key"),
            (2, "", "", "", "enter your account xpub"),
        ] {
            let mut vm = OnboardingImportVm::new();
            vm.source_selected(sel);
            assert!(
                vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", dp, w, x)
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
        let _ = vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "");
        assert_eq!(vm.source_error(), "enter your WIF private key");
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
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "")
            .expect("first submit");
        assert!(
            vm.begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "")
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
            .begin_import("watch", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "", "tpubABC")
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
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "garbage", "")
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
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "")
            .expect("submit");
        vm.sync_progress(&scan_mid());
        assert_eq!(vm.progress(), "Scanning blocks");
        assert_eq!(vm.cancel_import(), CancelImportOutcome::PreVault);
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.import_in_flight());
        assert!(vm.progress().is_empty() && vm.blocks_line().is_empty());
        // P5-FX-014: the WIF clears on cancel (the AppVm wipes the field;
        // the VM itself holds no WIF copy).
        assert_eq!(vm.error(), "import cancelled — the WIF was cleared");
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
            .begin_import("imp", "Gu7$hYp2!kMz", "Gu7$hYp2!kMz", "", "Kabc", "")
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

    /// An importing VM whose import result has landed (the first scan
    /// runs).
    fn x60_importing() -> OnboardingImportVm {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "")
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

    /// P6-X60: the import screen shows the phase and the real numbers the
    /// whole way, with the restore screen's line-set — headers, a header
    /// extension below the store's base (a key import, an old birthday),
    /// then scanning X of Y with the ETA. Before, the line was one
    /// "Importing… <phase>" string and never reached the screen.
    #[test]
    fn x60_import_lines_follow_headers_extension_then_scanning() {
        let mut vm = x60_importing();
        let none = ScanContext::default();
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 0, 0), &none));
        assert_eq!(vm.progress(), "Downloading headers");
        assert!(!vm.bar_visible(), "no bar before the target is known");
        assert_eq!(vm.blocks_line(), "Block 0");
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
        assert_eq!(vm.eta_line(), "", "no scan ETA during the extension");

        assert!(!vm.sync_progress_in(&scan_mid(), &none));
        assert_eq!(vm.progress(), "Scanning blocks");
        assert_eq!(vm.blocks_line(), "Block 1,000 of 120,000");
        assert_eq!(vm.eta_line(), "in 50 min");
        assert_eq!(vm.peers_line(), "3 peers");
    }

    /// P6-X60: the bar follows the phase — down while the target is
    /// unknown, height/target while scanning, fetched/total during a
    /// header extension, and gone once the screen leaves.
    #[test]
    fn x60_bar_state_follows_the_phase() {
        let mut vm = x60_importing();
        let none = ScanContext::default();
        assert!(!vm.bar_visible(), "the placeholder has no bar");
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 0, 0), &none);
        assert!(!vm.bar_visible());
        vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 30_000, 120_000), &none);
        assert!(vm.bar_visible());
        assert!((vm.bar_fraction() - 0.25).abs() < 1e-9);
        let ext = ScanContext {
            extension: Some((1, 4)),
            ..ScanContext::default()
        };
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 0, 0), &ext);
        assert!(vm.bar_visible(), "the extension has its own bar");
        assert!((vm.bar_fraction() - 0.25).abs() < 1e-9);
        assert!(vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 120_000, 120_000), &none));
        assert!(!vm.bar_visible(), "the screen has left");
        assert_eq!(vm.bar_fraction(), 0.0);
    }

    /// P6-X60 (the owner: "we don't want them to get messed up from a
    /// secondary scan they don't know is going on"). The scan's window
    /// grew mid-pass, so Core rescans the range: while the pass slot says
    /// pass 2 the line says so and nothing settles, even at the target;
    /// the import finishes only on the line after the rescan ends. A step
    /// (a withheld check) holds the settle the same way.
    #[test]
    fn x60_import_finishes_only_after_the_growth_rescan() {
        let mut vm = x60_importing();
        let pass2 = ScanContext {
            pass: Some(2),
            ..ScanContext::default()
        };
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 0, 120_000), &pass2));
        assert_eq!(
            vm.progress(),
            "Pass 2: checking again for spent coins and new addresses"
        );
        assert_eq!(
            vm.blocks_line(),
            "Block 0 of 120,000",
            "the second pass's own X of Y"
        );
        assert!(
            !vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 120_000, 120_000), &pass2),
            "at the target, but the rescan still runs"
        );
        assert_eq!(vm.step(), Step::Importing);
        let step = ScanContext {
            step: Some("checking 3 withheld transactions".to_string()),
            ..ScanContext::default()
        };
        assert!(!vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 120_000, 120_000), &step));
        assert_eq!(vm.progress(), "Checking 3 withheld transactions");
        assert!(vm.sync_progress_in(
            &x60_sync(SyncPhase::Scanning, 120_000, 120_000),
            &ScanContext::default()
        ));
        assert_eq!(vm.step(), Step::Done, "services come after the rescan");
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
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "")
            .expect("submit");
        assert!(req.fast, "a Fast import asks for the fast path");
        let mut vm = OnboardingImportVm::new();
        vm.mode_selected(0);
        assert_eq!(vm.mode(), Mode::Private);
        vm.mode_selected(7); // out of range: ignored
        assert_eq!(vm.mode(), Mode::Private);
        vm.source_selected(1);
        let req = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "")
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
    /// the Electrum exchange, the scan, the finish), the step bar is the
    /// existing bar with its "X of Y", and the total bar never drops.
    #[test]
    fn x63b_fast_import_steps_follow_the_phases_and_the_total_never_drops() {
        use rl_core::spv::FastRestoreStatus;
        let mut vm = x60_importing();
        assert_eq!(x63b_rows(&vm).len(), 5, "the Fast list");
        assert_eq!(x63b_now(&vm), Some("Connect to the network"));
        let mut last = vm.total_fraction();
        let mut feed = |vm: &mut OnboardingImportVm, p: SyncProgress, ctx: ScanContext| {
            let settled = vm.sync_progress_in(&p, &ctx);
            assert!(
                vm.total_fraction() >= last || settled,
                "the total dropped: {} < {last}",
                vm.total_fraction()
            );
            last = vm.total_fraction();
            settled
        };
        let none = ScanContext::default();
        let asking = ScanContext {
            fast: Some(FastRestoreStatus::Asking),
            ..ScanContext::default()
        };
        let done = ScanContext {
            fast: Some(FastRestoreStatus::Done),
            ..ScanContext::default()
        };
        feed(&mut vm, x60_sync(SyncPhase::Idle, 0, 0), none.clone());
        assert_eq!(x63b_now(&vm), Some("Connect to the network"));
        feed(&mut vm, x60_sync(SyncPhase::Headers, 60_000, 120_000), none);
        assert_eq!(x63b_now(&vm), Some("Download block headers"));
        feed(&mut vm, x60_sync(SyncPhase::Scanning, 1, 120_000), asking);
        assert_eq!(x63b_now(&vm), Some("Ask the Electrum servers"));
        assert_eq!(vm.progress(), "Asking the Electrum servers");
        assert!(
            !vm.bar_visible(),
            "no scan numbers while the servers answer"
        );
        feed(
            &mut vm,
            x60_sync(SyncPhase::Scanning, 119_000, 120_000),
            done.clone(),
        );
        assert_eq!(x63b_now(&vm), Some("Scan blocks for this wallet"));
        assert_eq!(
            vm.blocks_line(),
            "Block 119,000 of 120,000",
            "the step's X of Y"
        );
        assert!(vm.bar_visible());
        // A new block's header round mid-scan: still the scan, total holds.
        feed(
            &mut vm,
            x60_sync(SyncPhase::Headers, 120_000, 120_001),
            done.clone(),
        );
        assert_eq!(x63b_now(&vm), Some("Scan blocks for this wallet"));
        assert_eq!(
            x63b_rows(&vm)[..3],
            [
                ("Connect to the network", StepState::Done),
                ("Download block headers", StepState::Done),
                ("Ask the Electrum servers", StepState::Done),
            ]
        );
        assert_eq!(vm.note_line(), "", "the servers answered: no fallback line");
        let settled = feed(
            &mut vm,
            x60_sync(SyncPhase::Scanning, 120_001, 120_001),
            done,
        );
        assert!(settled, "the first scan settles");
        assert!(vm.step_rows().is_empty(), "the rows leave with the step");
    }

    /// P6-X63b: Private lists no Electrum step and its scan carries the bar;
    /// the total never drops through a pass-2 rescan.
    #[test]
    fn x63b_private_import_steps_and_total() {
        let mut vm = OnboardingImportVm::new();
        vm.mode_selected(0);
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "Kp4!zW9#mQ2x", "Kp4!zW9#mQ2x", "", "Kabc", "")
            .expect("submit");
        assert_eq!(vm.apply_import(Ok(info("imp"))), ImportOutcome::ScanRunning);
        let names: Vec<_> = x63b_rows(&vm).iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "Connect to the network",
                "Download block headers",
                "Scan blocks for this wallet",
                "Finish up"
            ]
        );
        let none = ScanContext::default();
        vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 0, 100_000), &none);
        vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 50_000, 100_000), &none);
        assert_eq!(x63b_now(&vm), Some("Scan blocks for this wallet"));
        let mid = vm.total_fraction();
        assert!(
            (mid - 0.60).abs() < 1e-9,
            "headers done + half the scan: {mid}"
        );
        let pass2 = ScanContext {
            pass: Some(2),
            ..ScanContext::default()
        };
        vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 10, 100_000), &pass2);
        assert!(
            vm.total_fraction() >= mid,
            "pass 2 never moves the total back"
        );
    }

    /// P6-X63b: Fast with no reachable server falls back to the P2P scan:
    /// the plain line shows, the list becomes the Private one, the total
    /// holds; a Fast pick run as Private never shows the line.
    #[test]
    fn x63b_fast_unreachable_shows_the_fallback_line() {
        use rl_core::spv::FastRestoreStatus;
        let mut vm = x60_importing();
        let none = ScanContext::default();
        vm.sync_progress_in(&x60_sync(SyncPhase::Headers, 120_000, 120_000), &none);
        let before = vm.total_fraction();
        let unreachable = ScanContext {
            fast: Some(FastRestoreStatus::Unreachable),
            ..ScanContext::default()
        };
        vm.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &unreachable);
        assert_eq!(
            vm.note_line(),
            "Couldn't reach the Electrum servers. Using the peer-to-peer network instead (slower, more private)."
        );
        assert_eq!(x63b_rows(&vm).len(), 4, "the Private list");
        assert_eq!(x63b_now(&vm), Some("Scan blocks for this wallet"));
        assert!(vm.total_fraction() >= before);
        // A Fast pick that runs Private after all (no startup config).
        let mut p = x60_importing();
        p.scan_as_private();
        p.sync_progress_in(&x60_sync(SyncPhase::Scanning, 1, 120_000), &unreachable);
        assert_eq!(p.note_line(), "");
        assert_eq!(x63b_rows(&p).len(), 4);
    }
}
