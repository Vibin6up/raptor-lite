//! The onboarding outbound-services screen's view-model (P5-A2-3,
//! PLAN §7.2/§6.10).
//!
//! One toggle per outbound service with a one-line privacy note (the copy
//! lives in the screen; this VM holds the state). Defaults come from
//! [`ServicesSettings`] (PLAN §6.10: price ON, update check ON, IPFS
//! previews ASK — the consent sheet itself is P5-A4-2).
//!
//! The screen comes AFTER create / restore / import (decision 2): before a
//! wallet exists `Core::settings` and `Core::set_settings` return
//! `NoWallet` (Fable 046) — the VM surfaces that as an error line with a
//! pointer back, and the AppVm retries the load on every pump while the
//! screen is showing, so a wallet that arrives later (imported while the
//! app is open) lights the screen up without a reload click.
//!
//! Save is a read-modify-write: the loaded [`Settings`] is the base; only
//! the three service fields change (`fiat_currency`, `ipfs_gateway`,
//! `fee_rate_sats_per_vb` and `paranoid` pass through untouched — no other
//! UI edits them in v0).

use super::messages;
use rl_core::api::{CoreError, IpfsPreviews, ServicesSettings, Settings};
use std::fmt;

/// How far the load of the wallet's settings has gotten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadState {
    /// A load is pending (fresh entry to the screen).
    Loading,
    /// Settings loaded (the toggles show the wallet's values).
    Loaded,
    /// The load failed — `error` says why (typically `NoWallet`).
    Error,
}

impl LoadState {
    /// The screen's `load-state` discriminant.
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            LoadState::Loading => 0,
            LoadState::Loaded => 1,
            LoadState::Error => 2,
        }
    }
}

/// The IPFS preview row (0 = ask, 1 = on, 2 = off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpfsSel {
    /// Ask on first preview (default — the consent sheet, P5-A4-2).
    Ask,
    /// Always fetch.
    On,
    /// Never fetch.
    Off,
}

impl IpfsSel {
    /// The row index (0 = ask, 1 = on, 2 = off).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        match self {
            IpfsSel::Ask => 0,
            IpfsSel::On => 1,
            IpfsSel::Off => 2,
        }
    }

    /// From a row index (out-of-range falls back to the first row).
    #[must_use]
    pub const fn from_discriminant(d: i32) -> Self {
        match d {
            1 => IpfsSel::On,
            2 => IpfsSel::Off,
            _ => IpfsSel::Ask,
        }
    }

    /// The persisted value ([`IpfsPreviews`]).
    #[must_use]
    pub const fn into_persisted(self) -> IpfsPreviews {
        match self {
            IpfsSel::Ask => IpfsPreviews::Ask,
            IpfsSel::On => IpfsPreviews::On,
            IpfsSel::Off => IpfsPreviews::Off,
        }
    }

    /// From the persisted value.
    #[must_use]
    pub const fn from_persisted(p: IpfsPreviews) -> Self {
        match p {
            IpfsPreviews::Ask => IpfsSel::Ask,
            IpfsPreviews::On => IpfsSel::On,
            IpfsPreviews::Off => IpfsSel::Off,
        }
    }
}

/// The outbound-services screen's view model.
pub struct OnboardingServicesVm {
    load_state: LoadState,
    load_in_flight: bool,
    /// The loaded settings — the base for the read-modify-write save.
    base: Option<Settings>,
    /// P6-X39 (review C3): the currency a Settings chip saved during this
    /// visit (see [`Self::note_currency_saved`]); `None` on onboarding.
    saved_currency: Option<String>,
    /// "Show RTM prices" (CoinGecko).
    fiat_price: bool,
    /// "Check for updates" (GitHub Releases).
    update_check: bool,
    /// "IPFS asset previews" policy row.
    ipfs_sel: IpfsSel,
    /// The error line (load/save failure, or `NoWallet`).
    error: String,
    save_in_flight: bool,
    /// A save succeeded ("Done" now just routes home).
    saved: bool,
}

impl OnboardingServicesVm {
    /// A fresh VM: loading state, defaults per
    /// `ServicesSettings::default()` shown until the wallet's values land.
    #[must_use]
    pub fn new() -> Self {
        Self {
            load_state: LoadState::Loading,
            load_in_flight: false,
            base: None,
            saved_currency: None,
            fiat_price: true,
            update_check: true,
            ipfs_sel: IpfsSel::Ask,
            error: String::new(),
            save_in_flight: false,
            saved: false,
        }
    }

    // ── getters ────────────────────────────────────────────────────────────

    /// How far the load has gotten.
    #[must_use]
    pub const fn load_state(&self) -> LoadState {
        self.load_state
    }

    /// A load is in flight (the AppVm won't fire a second one).
    #[must_use]
    pub const fn load_in_flight(&self) -> bool {
        self.load_in_flight
    }

    /// "Show RTM prices".
    #[must_use]
    pub const fn fiat_price(&self) -> bool {
        self.fiat_price
    }

    /// "Check for updates".
    #[must_use]
    pub const fn update_check(&self) -> bool {
        self.update_check
    }

    /// The IPFS preview row.
    #[must_use]
    pub const fn ipfs_sel(&self) -> IpfsSel {
        self.ipfs_sel
    }

    /// The error line ("" = none).
    #[must_use]
    pub fn error(&self) -> &str {
        &self.error
    }

    /// A save is in flight.
    #[must_use]
    pub const fn save_in_flight(&self) -> bool {
        self.save_in_flight
    }

    /// A save succeeded (Done routes home).
    #[must_use]
    pub const fn saved(&self) -> bool {
        self.saved
    }

    // ── load ───────────────────────────────────────────────────────────────

    /// Fire a load of the wallet's settings (the AppVm sends the `Core::settings`
    /// call when this returns `true`). No-op while one is in flight or after
    /// a successful load.
    pub fn begin_load(&mut self) -> bool {
        if self.load_in_flight || self.load_state == LoadState::Loaded {
            return false;
        }
        self.load_in_flight = true;
        true
    }

    /// The `Core::settings` result. `NoWallet` (Fable 046 — no wallet yet)
    /// is the expected pre-onboarding outcome: an error line pointing back,
    /// and the AppVm retries on the next pump.
    pub fn apply_load(&mut self, res: Result<Settings, CoreError>) {
        self.load_in_flight = false;
        match res {
            Ok(mut s) => {
                // P6-X39 (review C3): a currency saved while this load was
                // on its way is newer than what the load read.
                if let Some(code) = &self.saved_currency {
                    s.services.fiat_currency.clone_from(code);
                }
                self.base = Some(s.clone());
                self.fiat_price = s.services.fiat_price;
                self.update_check = s.services.update_check;
                self.ipfs_sel = IpfsSel::from_persisted(s.services.ipfs_previews);
                self.error.clear();
                self.load_state = LoadState::Loaded;
            }
            Err(e) => {
                self.error = if matches!(e, CoreError::NoWallet) {
                    crate::i18n::tr("no wallet yet — create, restore or import one first")
                        .into_owned()
                } else {
                    messages::settings_load_failed(&e).into_owned()
                };
                self.load_state = LoadState::Error;
            }
        }
    }

    /// P6-X39 (review C3): the Settings screen's currency chip saved `code`
    /// during this visit: the loaded snapshot follows it. A load still on its
    /// way gets it on landing.
    pub fn note_currency_saved(&mut self, code: &str) {
        self.saved_currency = Some(code.to_owned());
        if let Some(base) = self.base.as_mut() {
            base.services.fiat_currency = code.to_owned();
        }
    }

    // ── toggles ────────────────────────────────────────────────────────────

    /// The price toggle was flipped.
    pub fn set_fiat_price(&mut self, v: bool) {
        self.fiat_price = v;
    }

    /// The update-check toggle was flipped.
    pub fn set_update_check(&mut self, v: bool) {
        self.update_check = v;
    }

    /// An IPFS row was picked (0/1/2).
    pub fn set_ipfs(&mut self, n: i32) {
        self.ipfs_sel = IpfsSel::from_discriminant(n);
    }

    // ── save ───────────────────────────────────────────────────────────────

    /// Build the save payload (read-modify-write over the loaded base) and
    /// arm the in-flight flag; `None` when there is nothing to save (no
    /// wallet loaded — `error` shows the `NoWallet` line unless a more
    /// specific load error is already there) or a save is already in
    /// flight / done.
    pub fn begin_save(&mut self) -> Option<Settings> {
        if self.save_in_flight || self.saved {
            return None;
        }
        let Some(base) = self.base.as_ref() else {
            if self.error.is_empty() {
                self.error = crate::i18n::tr("no wallet yet — create, restore or import one first")
                    .into_owned();
            }
            return None;
        };
        self.save_in_flight = true;
        Some(Settings {
            fee_rate_sats_per_vb: base.fee_rate_sats_per_vb,
            paranoid: base.paranoid,
            services: ServicesSettings {
                fiat_price: self.fiat_price,
                fiat_currency: base.services.fiat_currency.clone(),
                update_check: self.update_check,
                ipfs_previews: self.ipfs_sel.into_persisted(),
                ipfs_gateway: base.services.ipfs_gateway.clone(),
            },
        })
    }

    /// Settings saves each change at once (onboarding saves once and
    /// leaves): what was saved is the base, and the next change saves again.
    pub fn keep_saved(&mut self, sent: &Settings) {
        self.saved = false;
        if let Some(base) = self.base.as_mut() {
            base.services.fiat_price = sent.services.fiat_price;
            base.services.update_check = sent.services.update_check;
            base.services.ipfs_previews = sent.services.ipfs_previews;
        }
    }

    /// A choice shown differs from the wallet's.
    #[must_use]
    pub fn unsaved(&self) -> bool {
        self.base.as_ref().is_some_and(|b| {
            b.services.fiat_price != self.fiat_price
                || b.services.update_check != self.update_check
                || b.services.ipfs_previews != self.ipfs_sel.into_persisted()
        })
    }

    /// Show the wallet's choices again (a save failed).
    pub fn revert(&mut self) {
        if let Some(b) = self.base.as_ref() {
            self.fiat_price = b.services.fiat_price;
            self.update_check = b.services.update_check;
            self.ipfs_sel = IpfsSel::from_persisted(b.services.ipfs_previews);
        }
    }

    /// The `Core::set_settings` result: success arms `saved` (Done routes
    /// home); a stale result (no save in flight) is dropped.
    pub fn apply_save(&mut self, res: Result<(), CoreError>) -> bool {
        if !self.save_in_flight {
            return false; // stale
        }
        self.save_in_flight = false;
        match res {
            Ok(()) => {
                self.error.clear();
                self.saved = true;
                true
            }
            Err(e) => {
                self.error = if matches!(e, CoreError::NoWallet) {
                    crate::i18n::tr("no wallet yet — create, restore or import one first")
                        .into_owned()
                } else {
                    messages::settings_save_failed(&e).into_owned()
                };
                false
            }
        }
    }
}

impl Default for OnboardingServicesVm {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OnboardingServicesVm {
    /// No secrets here (the settings carry no credentials) — but keep the
    /// shape explicit rather than a derived dump of `base`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnboardingServicesVm")
            .field("load_state", &self.load_state)
            .field("load_in_flight", &self.load_in_flight)
            .field("base", &self.base.as_ref().map(|s| &s.services))
            .field("fiat_price", &self.fiat_price)
            .field("update_check", &self.update_check)
            .field("ipfs_sel", &self.ipfs_sel)
            .field("error", &self.error)
            .field("save_in_flight", &self.save_in_flight)
            .field("saved", &self.saved)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(price: bool, update: bool, ipfs: IpfsPreviews, currency: &str) -> Settings {
        Settings {
            fee_rate_sats_per_vb: Some(7),
            paranoid: false,
            services: ServicesSettings {
                fiat_price: price,
                fiat_currency: currency.to_string(),
                update_check: update,
                ipfs_previews: ipfs,
                ipfs_gateway: "https://ipfs.io".into(),
            },
        }
    }

    #[test]
    fn fresh_vm_shows_plan_defaults_while_loading() {
        let vm = OnboardingServicesVm::new();
        assert_eq!(vm.load_state(), LoadState::Loading);
        assert!(vm.fiat_price(), "PLAN §6.10: price on by default");
        assert!(vm.update_check(), "PLAN §6.10: update check on by default");
        assert_eq!(
            vm.ipfs_sel(),
            IpfsSel::Ask,
            "PLAN §6.10: IPFS asks by default"
        );
        assert!(vm.error().is_empty());
    }

    #[test]
    fn begin_load_fires_once_and_retries_only_before_a_successful_load() {
        let mut vm = OnboardingServicesVm::new();
        assert!(vm.begin_load(), "initial fire");
        assert!(!vm.begin_load(), "no double fire while in flight");
        vm.apply_load(Err(CoreError::NoWallet));
        assert!(vm.begin_load(), "retry after an error");
        assert!(!vm.begin_load(), "still in flight");
        vm.apply_load(Ok(store(true, true, IpfsPreviews::Ask, "usd")));
        assert!(!vm.begin_load(), "no load once loaded");
    }

    #[test]
    fn load_round_trip_reflects_the_store() {
        let mut vm = OnboardingServicesVm::new();
        assert!(vm.begin_load());
        vm.apply_load(Ok(store(false, true, IpfsPreviews::On, "eur")));
        assert_eq!(vm.load_state(), LoadState::Loaded);
        assert!(!vm.fiat_price());
        assert!(vm.update_check());
        assert_eq!(vm.ipfs_sel(), IpfsSel::On);
    }

    #[test]
    fn no_wallet_is_the_expected_pre_onboarding_error() {
        let mut vm = OnboardingServicesVm::new();
        vm.begin_load();
        vm.apply_load(Err(CoreError::NoWallet));
        assert_eq!(vm.load_state(), LoadState::Error);
        assert!(vm.error().contains("no wallet yet"), "{}", vm.error());
        assert!(
            vm.error().contains("import"),
            "points back at the three ways in"
        );
        // A retry is possible (the AppVm fires one per pump on this screen).
        assert!(vm.begin_load());
        vm.apply_load(Ok(store(true, true, IpfsPreviews::Ask, "usd")));
        assert_eq!(vm.load_state(), LoadState::Loaded);
        assert!(vm.error().is_empty());
    }

    #[test]
    fn generic_load_error_gets_the_plain_sentence() {
        let mut vm = OnboardingServicesVm::new();
        vm.begin_load();
        vm.apply_load(Err(CoreError::Other("store corrupt".into())));
        assert_eq!(vm.error(), "Couldn't load your settings. Trying again");
        assert!(!vm.error().contains("store corrupt"), "no raw Core text");
        assert_eq!(vm.load_state(), LoadState::Error);
    }

    #[test]
    fn toggles_round_trip_through_the_save_payload() {
        let mut vm = OnboardingServicesVm::new();
        vm.begin_load();
        vm.apply_load(Ok(store(true, true, IpfsPreviews::Ask, "usd")));
        vm.set_fiat_price(false);
        vm.set_update_check(false);
        vm.set_ipfs(2); // off
        let Some(payload) = vm.begin_save() else {
            panic!("save armed: {}", vm.error());
        };
        assert!(vm.save_in_flight());
        assert!(!payload.services.fiat_price);
        assert!(!payload.services.update_check);
        assert_eq!(payload.services.ipfs_previews, IpfsPreviews::Off);
        // Read-modify-write: the untouched fields pass through.
        assert_eq!(payload.services.fiat_currency, "usd");
        assert_eq!(payload.services.ipfs_gateway, "https://ipfs.io");
        assert_eq!(payload.fee_rate_sats_per_vb, Some(7));
        assert!(!payload.paranoid);
        assert!(vm.begin_save().is_none(), "no second save while in flight");
    }

    #[test]
    fn save_without_a_loaded_wallet_is_blocked() {
        let mut vm = OnboardingServicesVm::new();
        assert!(vm.begin_save().is_none());
        assert!(vm.error().contains("no wallet yet"), "{}", vm.error());
        // Even a load in flight is not a base to write over.
        vm.begin_load();
        assert!(vm.begin_save().is_none());
    }

    #[test]
    fn apply_save_success_marks_saved_and_drops_stale() {
        let mut vm = OnboardingServicesVm::new();
        assert!(!vm.apply_save(Ok(())), "stale save result dropped");
        assert!(!vm.saved());

        vm.begin_load();
        vm.apply_load(Ok(store(true, true, IpfsPreviews::Ask, "usd")));
        vm.set_fiat_price(false);
        let _ = vm.begin_save().expect("armed");
        assert!(vm.apply_save(Ok(())));
        assert!(vm.saved());
        assert!(!vm.save_in_flight());
        assert!(
            vm.begin_save().is_none(),
            "already saved — Done just routes"
        );
    }

    #[test]
    fn apply_save_no_wallet_error_keeps_the_toggles() {
        let mut vm = OnboardingServicesVm::new();
        vm.begin_load();
        vm.apply_load(Ok(store(true, true, IpfsPreviews::Ask, "usd")));
        vm.set_fiat_price(false);
        vm.begin_save().expect("armed");
        assert!(!vm.apply_save(Err(CoreError::NoWallet)));
        assert!(!vm.saved());
        assert!(vm.error().contains("no wallet yet"));
        assert!(!vm.fiat_price(), "the toggle keeps its value");
        assert!(vm.begin_save().is_some(), "retryable after the error");
    }
}
