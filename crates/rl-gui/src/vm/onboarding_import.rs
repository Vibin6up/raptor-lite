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
//! the request to the AppVm, which fires `restore_wallet`; progress
//! ("Importing… \<phase\>") comes from `Sync` events (`sync_phase`), and
//! cancel stops the scan through the driver's stop flag (P5-A0-3). A
//! successful import routes on to the services screen (decision 2:
//! services comes after create/restore/import — `set_settings` returns
//! `NoWallet` before a wallet exists, Fable 046).

use rl_core::Chain;
use rl_core::api::{CoreError, RestoreSource, RestoreWallet, SecretString, SyncPhase, WalletInfo};
use std::fmt;
use std::path::PathBuf;

use super::onboarding_create::name_error_for;

/// The form step (mirrors the screen's `step`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The form (step 0).
    Form,
    /// Importing (step 1): "Importing… \<phase\>" + Cancel.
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

/// The import request a valid submit produces (the AppVm fires
/// `Core::restore_wallet` with it).
pub struct ImportRequest {
    /// Wallet name (validated: non-empty, ≤ 32 chars, no `/`).
    pub name: String,
    /// Vault password.
    pub password: SecretString,
    /// Where the keys come from (exactly one of the three).
    pub source: RestoreSource,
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
    /// The selected source row.
    source_sel: Source,
    /// Field error for the SELECTED source ("" = none).
    source_error: String,
    /// Step-level error (import failure / cancel note).
    error: String,
    import_in_flight: bool,
    /// The "Importing… \\<phase\>" line (from `Sync` events).
    progress: String,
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
            confirm_error: String::new(),
            source_sel: Source::DumpFile,
            source_error: String::new(),
            error: String::new(),
            import_in_flight: false,
            progress: String::new(),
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

    /// The "Importing… \\<phase\>" line.
    #[must_use]
    pub fn progress(&self) -> &str {
        &self.progress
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
            self.password_error.clear();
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
        self.progress = "Importing… starting".to_string();
        self.step = Step::Importing;
        self.import_in_flight = true;
        Some(ImportRequest {
            name: self.name.clone(),
            password: self.password.clone(),
            source,
        })
    }

    /// A `Sync` event reached the app (AppVm forwards the flush): drives
    /// the "Importing… \<phase\>" line while an import is in flight.
    pub fn sync_phase(&mut self, phase: SyncPhase) {
        if self.step != Step::Importing {
            return;
        }
        let label = match phase {
            SyncPhase::Idle => "starting",
            SyncPhase::Headers => "syncing headers",
            SyncPhase::Scanning => "scanning for your history",
            SyncPhase::SteadyState => "finishing up",
        };
        self.progress = format!("Importing… {label}");
    }

    /// Cancel: stop the scan (the caller also sets the driver's stop flag,
    /// P5-A0-3) and return to the form — everything typed is kept.
    pub fn cancel_import(&mut self) -> bool {
        if self.step != Step::Importing {
            return false;
        }
        self.step = Step::Form;
        self.import_in_flight = false;
        self.progress.clear();
        // P5-FX-014 (Fable 014): the WIF field clears on cancel (the name /
        // path / xpub / password stay for the retry — only the secret key
        // material wipes).
        self.error = "import cancelled — the WIF was cleared".to_string();
        true
    }

    /// The `restore_wallet` result: on success the wallet is created (and
    /// already unlocked in Core — the AppVm routes on to services); on
    /// failure the form comes back with the error, fields intact. Clears
    /// the secret either way. A result that lands after a cancel
    /// (`import_in_flight` already cleared) is dropped — the Core may
    /// finish the vault work, but the UI has returned to the form.
    pub fn apply_import(&mut self, res: Result<WalletInfo, CoreError>) -> bool {
        if !self.import_in_flight {
            return false; // stale (cancelled) — the form already owns the UI
        }
        self.import_in_flight = false;
        self.password.clear();
        match res {
            Ok(info) => {
                // Keep Core's restore warnings (e.g. "2 P2SH scripts not
                // restored (v0 has no P2SH)") so the services screen shows what
                // the dump left behind (P5-FX-021); a clean dump is empty.
                self.import_warnings = info.warnings;
                self.created = true;
                self.step = Step::Done;
                self.error.clear();
                self.progress.clear();
                true
            }
            Err(e) => {
                self.step = Step::Form;
                self.progress.clear();
                self.error = format!("import failed: {e}");
                false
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
            .begin_import("imp", "pw-a", "pw-a", "", "Kabc123", "")
            .expect("ready");
        assert_eq!(req.name, "imp");
        assert_eq!(req.password.as_str(), "pw-a");
        assert!(
            matches!(req.source, RestoreSource::Wif(w) if w == "Kabc123"),
            "the WIF field reaches Core as RestoreSource::Wif"
        );
        assert_eq!(vm.step(), Step::Importing);
        assert!(vm.import_in_flight());
        assert_eq!(vm.progress(), "Importing… starting");
        // The WIF is trimmed, not mangled.
        let mut v2 = OnboardingImportVm::new();
        v2.source_selected(1);
        let req = v2
            .begin_import("i", "p", "p", "", "  Kabc123  ", "")
            .expect("trimmed");
        assert!(matches!(req.source, RestoreSource::Wif(w) if w == "Kabc123"));
    }

    #[test]
    fn begin_import_dump_source_carries_the_path() {
        let mut vm = OnboardingImportVm::new(); // default row = dump file
        let req = vm
            .begin_import("imp", "pw-a", "pw-a", "/tmp/dump.txt", "", "")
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
            .begin_import("watch", "pw-a", "pw-a", "", "", "tpubABC")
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
            .begin_import("imp", "pw-a", "pw-a", "", "Kabc123", "")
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
            vm.begin_import("", "pw-a", "pw-a", "", "Kabc", "")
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
            vm.begin_import("imp", "pw-a", "pw-b", "", "Kabc", "")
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
                vm.begin_import("imp", "pw-a", "pw-a", dp, w, x).is_none(),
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
        let _ = vm.begin_import("imp", "pw-a", "pw-a", "", "", "");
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
    fn double_submit_and_stale_results_are_dropped() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "pw-a", "pw-a", "", "Kabc", "")
            .expect("first submit");
        assert!(
            vm.begin_import("imp", "pw-a", "pw-a", "", "Kabc", "")
                .is_none(),
            "no second submit while in flight"
        );

        vm.cancel_import();
        assert!(
            !vm.apply_import(Ok(info("imp"))),
            "a result after cancel is dropped"
        );
        assert!(!vm.created());
    }

    #[test]
    fn apply_import_success_and_failure() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(2);
        let _ = vm
            .begin_import("watch", "pw-a", "pw-a", "", "", "tpubABC")
            .expect("submit");
        assert!(vm.apply_import(Ok(info("watch"))));
        assert!(vm.created());
        assert_eq!(vm.step(), Step::Done);
        assert!(vm.error().is_empty());

        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "pw-a", "pw-a", "", "garbage", "")
            .expect("submit");
        assert!(!vm.apply_import(Err(CoreError::Other("bad WIF (base58check)".into()))));
        assert_eq!(vm.step(), Step::Form);
        assert_eq!(vm.error(), "import failed: bad WIF (base58check)");
        assert!(vm.progress().is_empty());
    }

    #[test]
    fn cancel_returns_to_form_and_keeps_state() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "pw-a", "pw-a", "", "Kabc", "")
            .expect("submit");
        vm.sync_phase(SyncPhase::Scanning);
        assert_eq!(vm.progress(), "Importing… scanning for your history");
        assert!(vm.cancel_import());
        assert_eq!(vm.step(), Step::Form);
        assert!(!vm.import_in_flight());
        // P5-FX-014: the WIF clears on cancel (the AppVm wipes the field;
        // the VM itself holds no WIF copy).
        assert_eq!(vm.error(), "import cancelled — the WIF was cleared");
        assert!(!vm.created());
        // Cancel at the form is a no-op.
        assert!(!vm.cancel_import());
    }

    #[test]
    fn sync_phase_ignored_outside_importing() {
        let mut vm = OnboardingImportVm::new();
        vm.sync_phase(SyncPhase::Headers);
        assert!(vm.progress().is_empty(), "no progress line at the form");
    }

    #[test]
    fn debug_output_never_carries_the_password() {
        let mut vm = OnboardingImportVm::new();
        vm.source_selected(1);
        let _ = vm
            .begin_import("imp", "hunter2-secret", "hunter2-secret", "", "Kabc", "")
            .expect("submit");
        let s = format!("{vm:?}");
        assert!(!s.contains("hunter2-secret"), "redacted: {s}");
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
            .begin_import("imp", "pw-a", "pw-a", "/tmp/dump.txt", "", "")
            .expect("submit");
        assert!(vm.apply_import(Ok(info_with_warnings(
            "imp",
            &[
                "account 1 missing from the dump",
                "2 P2SH scripts not restored (v0 has no P2SH)",
            ]
        ))));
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
            .begin_import("clean", "pw-a", "pw-a", "/tmp/dump.txt", "", "")
            .expect("submit");
        assert!(vm.apply_import(Ok(info("clean"))));
        assert!(vm.warnings().is_empty(), "a clean dump has no warnings");
    }
}
