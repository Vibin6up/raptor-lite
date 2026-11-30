//! The Settings view model (P5-B3-1, PLAN §7.2): the settings root screen
//! (the fixed-list currency picker, explorer links, the light/dark/system
//! theme, and the outbound-services section — P5-B3-1b: the same three
//! toggles as onboarding, driven by onboarding's shared
//! [`OnboardingServicesVm`]; the save round-trips through
//! `Core::set_settings`) and the network & peers screen (the
//! read-only `PeerSummary`, SOCKS5 with validation, Electrum on/off + the
//! server list).
//!
//! Pure state — no Slint platform of its own: the screens bind the `Settings`
//! and `SettingsNetwork` globals (`ui/screens/settings.slint`,
//! `ui/screens/settings-network.slint`) and [`sync_to_global`] /
//! [`sync_network_to_global`] write them (the app VM's sync path calls
//! those). Formatting and validation live here so every string is unit
//! testable without the test backend.
//!
//! Persistence (decision 1): SOCKS5 and Electrum save to `gui.toml`
//! (`GuiConfig::save`) and then `CoreHandle::restart` runs with the new
//! `CoreConfig`; the network screen shows "Reconnecting…" from the `Sync`
//! events until the first one arrives after the restart (Fable 043). The
//! currency persists per-wallet through `Core::set_settings` (read-modify
//! write on `ServicesSettings::fiat_currency`); the services toggles do
//! the same through the shared VM's read-modify-write save (P5-B3-1b);
//! explorer links and the theme live in `gui.toml` only — the theme
//! applies at once (the `Theme` global's `dark` flag mirrors
//! `theme.is_dark()`), no restart.

use rl_core::api::{CoreConfig, CoreError, PeerSummary, Settings};
use slint::{ComponentHandle, Model, SharedString};

use crate::config::{ConfigError, DEFAULT_SOCKS5, GuiConfig, Language, Scheme, Theme, TimeFormat};
use crate::events::UiFlush;
use crate::vm::format;
use crate::vm::onboarding_services::OnboardingServicesVm;
use crate::vm::router::Screen;
use crate::vm::time_settings::TimeSettingsVm;
use crate::{App, Settings as SettingsGlobal, SettingsNetwork as SettingsNetworkGlobal};

/// The fixed currency list (decision 2): each candidate must be one of
/// these AND match `^[a-z]{3}$` before `set_settings` sees it.
pub const CURRENCIES: [&str; 10] = [
    "usd", "eur", "gbp", "jpy", "cad", "aud", "chf", "cny", "inr", "brl",
];

/// `^[a-z]{3}$` (decision 2: the shape check the currency candidates all
/// pass through — the list membership is checked by the caller).
#[must_use]
pub fn currency_is_valid(candidate: &str) -> bool {
    candidate.len() == 3 && candidate.bytes().all(|b: u8| b.is_ascii_lowercase())
}

/// Validate one Electrum server entry (decision 1: the server list the user
/// edits). An optional lowercase scheme prefix (`tcp://`) is allowed; the
/// remainder is `host:port` with a port in 1..=65535.
#[must_use]
pub fn electrum_server_is_valid(entry: &str) -> bool {
    let mut e = entry.trim();
    if e.is_empty() || e.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    if let Some(idx) = e.find("://")
        && e[..idx].bytes().all(|b| b.is_ascii_lowercase())
        && !e[..idx].is_empty()
    {
        e = &e[idx + 3..];
    }
    host_port_is_valid(e)
}

/// Validate a SOCKS5 proxy URL (decision 1; covers every connection — the
/// services traffic honours it from P4F-8, the P2P side from P4F-12):
/// Validate a SOCKS5 proxy URL (Fable 005, the owner's D4): ONE validator —
/// the GUI delegates to `rl_core::validate_socks5_url`, the very check
/// Core's parser applies before a restart: `socks5://host:port` and
/// `socks5h://host:port` (an alias of `socks5://`) both mean the proxy
/// resolves names, port in 1..=65535. An EMPTY string is valid too (it
/// disables the proxy — the field's "leave empty" placeholder).
#[must_use]
pub fn socks5_is_valid(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty() || rl_core::validate_socks5_url(trimmed).is_ok()
}

/// `host:port` with a non-empty host (no spaces/colons/slashes) and a
/// numeric port in 1..=65535 — the Electrum entry check (the SOCKS5 entry
/// goes through `rl_core::validate_socks5_url` — Fable 005).
fn host_port_is_valid(s: &str) -> bool {
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => return false,
    };
    !host.is_empty()
        && !host.bytes().any(|b| matches!(b, b' ' | b':' | b'/' | b'#'))
        && !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && matches!(port.parse::<u16>(), Ok(p) if (1..=65535).contains(&p))
}

/// The auto-lock minutes the user can pick (P5-B3-2 decision 3): 1 to 60.
pub const AUTO_LOCK_MIN: u32 = 1;

/// The SOCKS5 field's error line (P6-V15: no "or leave empty" — the switch
/// turns the proxy off).
pub const SOCKS5_ERROR: &str = "expected socks5://host:port (port 1–65535)";

/// A usable proxy address for the switch (P6-V15): non-empty and accepted by
/// `rl_core::validate_socks5_url` (an empty box is not a proxy).
#[must_use]
pub fn socks5_address_is_valid(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && rl_core::validate_socks5_url(trimmed).is_ok()
}

/// The auto-lock ceiling in minutes (P5-B3-2 decision 3).
pub const AUTO_LOCK_MAX: u32 = 60;

/// The error line for an out-of-range auto-lock value (`None` = valid).
#[must_use]
pub fn auto_lock_range_error(m: u32) -> Option<&'static str> {
    if (AUTO_LOCK_MIN..=AUTO_LOCK_MAX).contains(&m) {
        None
    } else {
        Some("Enter between 1 and 60 minutes")
    }
}

/// The read-only peers line (decision 1: count + /16 subnets), the same
/// words as Home's pill (P6-X38): `"{connected}/{limit} Peers - {n} Subnets"`.
#[must_use]
pub fn peers_line(p: PeerSummary) -> String {
    crate::vm::format::peers_text(p)
}

/// A failed settings save (the error path the screen surfaces).
#[derive(Debug, PartialEq, Eq)]
pub enum SettingsSaveError {
    /// A validation refused the value (nothing was written, nothing
    /// restarted) — `message` names the offending value.
    Invalid(String),
    /// Writing `gui.toml` failed (the in-memory state was NOT changed —
    /// the file is the source of truth for what a restart would use).
    Io(String),
}

impl std::fmt::Display for SettingsSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsSaveError::Invalid(m) => write!(f, "{m}"),
            SettingsSaveError::Io(m) => write!(f, "cannot save settings: {m}"),
        }
    }
}

impl From<ConfigError> for SettingsSaveError {
    fn from(e: ConfigError) -> Self {
        SettingsSaveError::Io(e.to_string())
    }
}

impl std::error::Error for SettingsSaveError {}

/// The settings view model: both screens' state in one (the card owns the
/// settings module, so the shared state — including the network screen's —
/// lives here; `src/vm/settings_network.rs` keeps its stub until P5-B3-1b
/// brings the services VM).
#[derive(Debug)]
pub struct SettingsVm {
    /// The `gui.toml` side of the settings (P5-A1-1 config surface);
    /// `None` until `main` hands the loaded config over (node-less UI
    /// tests construct one with a temp data dir).
    gui: Option<GuiConfig>,
    /// The latest `PeerSummary` (read-only display — decision 1).
    peers: Option<PeerSummary>,
    /// The SOCKS5 field text (the user's input; prefilled, kept while the
    /// switch is off — P6-V15).
    socks5_input: String,
    /// The "Use a SOCKS5 proxy" switch (P6-V15, finding 022; pending until
    /// saved).
    socks5_enabled: bool,
    /// "Show peers on Home" (P6-V15, finding 024; persists at once).
    show_peers_on_home: bool,
    /// Settings > Time (P6-V44): the hour format and the manual zone
    /// (persist at once, like the peers switch).
    time: TimeSettingsVm,
    /// Settings > Decimal places (P6-X37): the decimals browsed RTM amounts
    /// show, 0..=8 (default 2; persists at once, like the time format).
    rtm_decimals: u8,
    /// The SOCKS5 validation error ("" = valid or empty).
    socks5_error: String,
    /// Electrum on/off (pending until saved).
    electrum_enabled: bool,
    /// The Electrum server field text (comma-separated entries).
    electrum_servers_input: String,
    /// The Electrum validation error ("" = every entry valid).
    electrum_error: String,
    /// A `CoreHandle::restart` is in flight: the screen shows
    /// "Reconnecting…" until the next `Sync` event (decision 1, Fable 043).
    restarting: bool,
    /// The `CoreConfig` handed to `CoreHandle::restart` (the test seam:
    /// node-less tests assert the network save built the right config).
    restart_config: Option<CoreConfig>,
    /// The selected currency (default "usd" — `ServicesSettings::default`).
    currency: String,
    /// The last rejected currency ("" = none; the picker shows it).
    currency_error: String,
    /// A currency persist is in flight: `(attempted, previous)` — on error
    /// the previous value is restored.
    currency_pending: Option<(String, String)>,
    /// Explorer links on/off (persists to `gui.toml` on change; default on).
    explorer_links: bool,
    /// The selected theme (applies at once — `Theme.dark` mirrors
    /// `theme.is_dark()` on every sync).
    theme: Theme,
    /// The colour scheme (P6-THEMES: applies at once, like the theme).
    scheme: Scheme,
    /// The interface language (P6-L0: applies at once — `crate::i18n` and
    /// the bundled `@tr` tables follow; `gui.toml` persists the choice).
    language: Language,
    /// The language list's search line.
    language_search: String,
    /// The auto-lock minutes (P5-B3-2 decision 3: seeded from `gui.toml`,
    /// 1–60; a valid edit persists at once and feeds the lock limit).
    auto_lock_minutes: u32,
    /// The auto-lock field text (the user's input, live-validated like the
    /// SOCKS5 entry).
    auto_lock_input: String,
    /// The auto-lock validation error ("" = valid or empty).
    auto_lock_error: String,
    /// The outbound-services section (P5-B3-1b): onboarding's shared
    /// [`OnboardingServicesVm`] — the same three toggles as the onboarding
    /// services screen, the same read-modify-write save.
    services: OnboardingServicesVm,
}

impl Default for SettingsVm {
    fn default() -> Self {
        Self {
            gui: None,
            peers: None,
            socks5_input: String::new(),
            socks5_enabled: false,
            show_peers_on_home: true,
            time: TimeSettingsVm::new(),
            rtm_decimals: format::DEFAULT_RTM_DECIMALS,
            socks5_error: String::new(),
            electrum_enabled: false,
            electrum_servers_input: String::new(),
            electrum_error: String::new(),
            restarting: false,
            restart_config: None,
            currency: "usd".into(),
            currency_error: String::new(),
            currency_pending: None,
            explorer_links: true, // finding 019: on by default
            theme: Theme::Light,
            scheme: Scheme::Blue,
            language: Language::English,
            language_search: String::new(),
            auto_lock_minutes: 10,
            auto_lock_input: "10".to_owned(),
            auto_lock_error: String::new(),
            services: OnboardingServicesVm::new(),
        }
    }
}

impl SettingsVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::Settings;

    /// The title the screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh model (defaults; no `gui.toml` loaded yet).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    // ── input ────────────────────────────────────────────────────────────

    /// `main` handed over the loaded `gui.toml` (the screen seeds its
    /// fields from it; later saves write it back).
    pub fn apply_gui_config(&mut self, cfg: GuiConfig) {
        // P6-V15 (finding 022): the box shows the stored address; with the
        // switch off an empty or invalid one shows the prefill instead (the
        // box is disabled then, so it could not be fixed in place).
        self.socks5_enabled = cfg.socks5_enabled;
        self.socks5_input = match cfg.socks5.as_deref() {
            Some(s) if cfg.socks5_enabled || socks5_address_is_valid(s) => s.to_owned(),
            _ if cfg.socks5_enabled => String::new(),
            _ => DEFAULT_SOCKS5.to_owned(),
        };
        self.socks5_error.clear();
        self.show_peers_on_home = cfg.show_peers_on_home;
        self.electrum_enabled = cfg.electrum_enabled;
        self.electrum_servers_input = cfg.electrum_servers.join(", ");
        self.explorer_links = cfg.explorer_links;
        self.theme = cfg.theme;
        self.scheme = cfg.scheme;
        self.language = cfg.language;
        self.auto_lock_minutes = cfg.auto_lock_minutes;
        self.auto_lock_input = cfg.auto_lock_minutes.to_string();
        self.auto_lock_error.clear();
        // P6-V44: the time settings take effect for every time text now.
        self.time
            .apply_gui_config(&cfg, crate::vm::home::unix_now());
        // P6-X37: every browsed amount follows the saved decimals now.
        self.rtm_decimals = cfg.rtm_decimals;
        format::set_rtm_decimals(cfg.rtm_decimals);
        self.gui = Some(cfg);
    }

    /// Settings > Decimal places (P6-X37): the decimals in force.
    #[must_use]
    pub fn rtm_decimals(&self) -> u8 {
        self.rtm_decimals
    }

    /// A Decimal places chip: persists at once (no restart); the in-memory
    /// value and every browsed amount move only on a successful write.
    pub fn set_rtm_decimals(&mut self, places: u8) -> Result<(), SettingsSaveError> {
        let places = format::valid_rtm_decimals(i64::from(places));
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        let prev = gui.rtm_decimals;
        gui.rtm_decimals = places;
        if let Err(e) = gui.save() {
            gui.rtm_decimals = prev;
            return Err(e.into());
        }
        self.rtm_decimals = places;
        format::set_rtm_decimals(places);
        Ok(())
    }

    /// Settings > Time (P6-V44).
    #[must_use]
    pub fn time(&self) -> &TimeSettingsVm {
        &self.time
    }

    /// A Time format chip: persists at once (no restart); the in-memory
    /// value moves only on a successful write.
    pub fn set_time_format(&mut self, format: TimeFormat) -> Result<(), SettingsSaveError> {
        self.time.set_format(self.gui.as_mut(), format)
    }

    /// The "Manually adjust time zone" switch (persists at once).
    pub fn set_time_zone_manual(&mut self, on: bool, now: i64) -> Result<(), SettingsSaveError> {
        self.time.set_manual(self.gui.as_mut(), on, now)
    }

    /// A zone picked in the drop-down (`index` into its filtered list).
    pub fn pick_time_zone(&mut self, index: i32) -> Result<(), SettingsSaveError> {
        self.time.pick(self.gui.as_mut(), index)
    }

    /// The drop-down's search line edited.
    pub fn set_time_zone_search(&mut self, text: &str) {
        self.time.set_search(text);
    }

    /// The loaded `gui.toml` (None = not seeded yet).
    #[must_use]
    pub fn gui(&self) -> Option<&GuiConfig> {
        self.gui.as_ref()
    }

    /// The latest peer summary (None = no `PeersChanged` / snapshot yet).
    #[must_use]
    pub fn peers(&self) -> Option<PeerSummary> {
        self.peers
    }

    /// Apply one pump flush: the latest `PeerSummary`, and the first
    /// `Sync` event after a restart clears "Reconnecting…" (decision 1).
    pub fn apply_flush(&mut self, flush: &UiFlush) {
        if let Some(p) = flush.peers {
            self.peers = Some(p);
        }
        if self.restarting && flush.sync.is_some() {
            self.restarting = false;
        }
    }

    /// The SOCKS5 field edited (live validation — the error shows under
    /// the field as the user types).
    pub fn set_socks5(&mut self, text: &str) {
        self.socks5_input = text.to_owned();
        if socks5_address_is_valid(text) {
            self.socks5_error.clear();
        } else {
            self.socks5_error = SOCKS5_ERROR.to_owned();
        }
    }

    /// The "Use a SOCKS5 proxy" switch flipped (P6-V15, finding 022).
    /// Turning it on with an address that fails validation is refused: the
    /// switch stays off and the error line shows (returns `false`). Turning
    /// it off with a bad address puts the last saved address (or the
    /// prefill) back, so the disabled box always holds a usable value.
    pub fn set_socks5_enabled(&mut self, on: bool) -> bool {
        if on {
            if socks5_address_is_valid(&self.socks5_input) {
                self.socks5_enabled = true;
                self.socks5_error.clear();
                true
            } else {
                self.socks5_enabled = false;
                self.socks5_error = SOCKS5_ERROR.to_owned();
                false
            }
        } else {
            self.socks5_enabled = false;
            if !socks5_address_is_valid(&self.socks5_input) {
                self.socks5_input = self
                    .gui
                    .as_ref()
                    .and_then(|g| g.socks5.clone())
                    .filter(|s| socks5_address_is_valid(s))
                    .unwrap_or_else(|| DEFAULT_SOCKS5.to_owned());
            }
            self.socks5_error.clear();
            true
        }
    }

    /// "Show peers on Home" flipped (P6-V15, finding 024): persists to
    /// `gui.toml` at once (no restart). The in-memory value changes only on
    /// a successful write (the switch reverts; the `Err` is toasted). The
    /// caller pushes the result to the Home view model.
    pub fn set_show_peers_on_home(&mut self, on: bool) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        let prev = gui.show_peers_on_home;
        gui.show_peers_on_home = on;
        if let Err(e) = gui.save() {
            gui.show_peers_on_home = prev;
            return Err(e.into());
        }
        self.show_peers_on_home = on;
        Ok(())
    }

    /// Electrum on/off toggled.
    pub fn set_electrum_enabled(&mut self, on: bool) {
        self.electrum_enabled = on;
    }

    /// The Electrum server field edited (live validation: comma-separated
    /// `host:port` entries; an empty field is fine — the curated list is
    /// just empty).
    pub fn set_electrum_servers(&mut self, text: &str) {
        self.electrum_servers_input = text.to_owned();
        if let Some(bad) = self
            .electrum_servers()
            .iter()
            .find(|s| !electrum_server_is_valid(s))
        {
            self.electrum_error =
                crate::i18n::tr_args("\"{}\" is not a valid host:port server entry", &[bad]);
        } else {
            self.electrum_error.clear();
        }
    }

    /// A currency candidate (decision 2: the list membership AND
    /// `^[a-z]{3}$` must both hold before `set_settings` would see it).
    /// Returns the previous value when accepted (the persist failure
    /// reverts to it), `None` when refused (the error names the value).
    #[must_use]
    pub fn propose_currency(&mut self, code: &str) -> Option<String> {
        if CURRENCIES.contains(&code) && currency_is_valid(code) {
            let prev = self.currency.clone();
            self.currency = code.to_owned();
            self.currency_error.clear();
            Some(prev)
        } else {
            self.currency_error = crate::i18n::tr_args(
                "\"{}\" is not a supported currency (the list is fixed)",
                &[code],
            );
            None
        }
    }

    /// A currency persist is in flight (the app VM records it before
    /// issuing `Core::set_settings`); [`Self::settle_currency`] resolves it.
    pub fn mark_currency_pending(&mut self, prev: String) {
        self.currency_pending = Some((self.currency.clone(), prev));
    }

    /// The `Core::set_settings` result landed: `Ok` keeps the new value;
    /// `Err` reverts to the previous one and returns the toast message.
    #[must_use]
    pub fn settle_currency(&mut self, res: &Result<(), CoreError>) -> Option<String> {
        let failed = res.is_err();
        if let Some((new, prev)) = self.currency_pending.take() {
            if failed {
                self.currency = prev;
            } else {
                // P6-X39 (review C3): "Save services" must not write the
                // currency this visit loaded before the pick.
                self.services.note_currency_saved(&new);
            }
        }
        if failed {
            Some("could not save the currency — kept the previous value".to_owned())
        } else {
            None
        }
    }

    /// Explorer links toggled (persists to `gui.toml` at once — no
    /// restart: the app VM pushes the saved value to the tx detail, finding
    /// 019). The in-memory value changes only on a successful write (the
    /// toggle reverts; the `Err` is surfaced as a toast).
    pub fn set_explorer_links(&mut self, on: bool) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.explorer_links = on;
        gui.save()?;
        self.explorer_links = on;
        Ok(())
    }

    /// The one-time explorer notice was accepted (finding 019): persist
    /// `explorer_notice_seen = true` so it never shows again.
    pub fn set_explorer_notice_seen(&mut self) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.explorer_notice_seen = true;
        gui.save()?;
        Ok(())
    }

    /// The theme choice (decision 2: applied at once — `Theme.dark`
    /// follows `theme.is_dark()`; `gui.toml` persists the choice).
    pub fn set_theme(&mut self, theme: Theme) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.theme = theme;
        gui.save()?;
        self.theme = theme;
        Ok(())
    }

    /// The colour scheme choice (P6-THEMES: applied at once — `Theme.scheme` follows
    /// `scheme.index()`; `gui.toml` persists the choice).
    pub fn set_scheme(&mut self, scheme: Scheme) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.scheme = scheme;
        gui.save()?;
        self.scheme = scheme;
        Ok(())
    }

    /// The language list's search line (filters by the shown name or code).
    pub fn set_language_search(&mut self, text: &str) {
        text.clone_into(&mut self.language_search);
    }

    /// The languages the list shows: all, or those the search line matches.
    #[must_use]
    pub fn language_options(&self) -> Vec<Language> {
        let want = self.language_search.trim().to_lowercase();
        Language::ALL
            .into_iter()
            .filter(|l| {
                l.label().to_lowercase().contains(&want)
                    || l.english_name().to_lowercase().contains(&want)
                    || l.as_str() == want
            })
            .collect()
    }

    /// A row of [`Self::language_options`] was picked; the search line empties.
    pub fn pick_language(&mut self, index: i32) -> Result<(), SettingsSaveError> {
        let picked = usize::try_from(index)
            .ok()
            .and_then(|i| self.language_options().get(i).copied());
        self.language_search.clear();
        picked.map_or(Ok(()), |l| self.set_language(l))
    }

    /// The interface-language choice (P6-L0: applied at once — `crate::i18n`
    /// parses the language's `.po` table on first use and
    /// `slint::select_bundled_translation` re-renders every `@tr` text at
    /// once; `gui.toml` persists the choice). English needs no table.
    pub fn set_language(&mut self, language: Language) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.language = language;
        gui.save()?;
        self.language = language;
        crate::i18n::select(language.as_str());
        Ok(())
    }

    /// The auto-lock field edited (P5-B3-2 decision 3, live validation like
    /// the SOCKS5 entry: the error shows under the field as the user types).
    pub fn set_auto_lock(&mut self, text: &str) {
        self.auto_lock_input = text.to_owned();
        let trimmed = text.trim();
        self.auto_lock_error = match trimmed.parse::<u32>() {
            Ok(n) => auto_lock_range_error(n).unwrap_or_default().to_owned(),
            Err(_) if trimmed.is_empty() => String::new(),
            Err(_) => crate::i18n::tr("Enter a number of minutes").into_owned(),
        };
    }

    /// A `gui.toml` is loaded. The live app always loads one at startup
    /// (`GuiConfig::load` yields defaults for a missing file), so this is
    /// `false` only in tests that skip `apply_gui_config` (the router
    /// tests): there an edit validates and shows but persists nothing, and
    /// no "saving failed" toast fires on a screen entry.
    #[must_use]
    pub fn gui_is_loaded(&self) -> bool {
        self.gui.is_some()
    }

    /// A valid auto-lock edit persisted (decision 3: `gui.toml` AND the
    /// lock limit). The in-memory value moves only on a successful write
    /// (the app VM reverts the field on `Err` and toasts it).
    pub fn set_auto_lock_minutes(&mut self, minutes: u32) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.auto_lock_minutes = minutes;
        gui.save()?;
        self.auto_lock_minutes = minutes;
        Ok(())
    }

    /// A `gui.toml` write FAILED: the field reverts to the last saved value
    /// (the sync writes it back) and the error line goes (the toast carries
    /// the failure).
    pub fn revert_auto_lock(&mut self) {
        self.auto_lock_input = self.auto_lock_minutes.to_string();
        self.auto_lock_error.clear();
    }

    // ── Services section (P5-B3-1b: onboarding's shared VM) ────────────

    /// The shared outbound-services VM: onboarding's
    /// [`OnboardingServicesVm`] drives the settings' services section
    /// (the screen binds to it; the toggles round-trip through
    /// `Core::set_settings` — the same VM code as onboarding, not a copy).
    #[must_use]
    pub fn services(&self) -> &OnboardingServicesVm {
        &self.services
    }

    /// A navigation entered the settings screen (the app VM fires it): a
    /// FRESH services VM — each visit re-reads the wallet's current values
    /// (the currency chips' read-modify-write can have moved
    /// `fiat_currency` out from under a stale base since the last visit).
    pub fn reset_services(&mut self) {
        self.services = OnboardingServicesVm::new();
    }

    /// Fire the load of the wallet's settings for the section: `true` when
    /// the app VM must send the `Core::settings` call (no-op while one is
    /// in flight or after a successful load — the shared VM's own guard).
    #[must_use]
    pub fn begin_services_load(&mut self) -> bool {
        self.services.begin_load()
    }

    /// The `Core::settings` result for the section.
    pub fn apply_services_load(&mut self, res: Result<Settings, CoreError>) {
        self.services.apply_load(res);
    }

    /// "Show RTM prices" was flipped (delegated to the shared VM).
    pub fn set_services_fiat_price(&mut self, v: bool) {
        self.services.set_fiat_price(v);
    }

    /// "Check for updates" was flipped (delegated to the shared VM).
    pub fn set_services_update_check(&mut self, v: bool) {
        self.services.set_update_check(v);
    }

    /// An IPFS preview row was picked (0 = ask, 1 = on, 2 = off).
    pub fn set_services_ipfs(&mut self, n: i32) {
        self.services.set_ipfs(n);
    }

    /// The Save button fired: `Some(payload)` = the app VM must send the
    /// `Core::set_settings` call (read-modify-write over the loaded base —
    /// only the three service fields change); `None` = nothing to save (no
    /// wallet loaded — the error line shows).
    #[must_use]
    pub fn begin_services_save(&mut self) -> Option<Settings> {
        self.services.begin_save()
    }

    /// The `Core::set_settings` result for the section: returns whether a
    /// save SUCCEEDED. On success the shared VM's one-shot `saved` flag
    /// (onboarding's Done-routes-home shape) would block the next
    /// round-trip, so the VM is reset and the app VM re-loads a fresh base
    /// — the section stays live for the next toggle within the visit.
    #[must_use]
    pub fn apply_services_save(&mut self, res: Result<(), CoreError>) -> bool {
        let ok = self.services.apply_save(res);
        if ok {
            self.reset_services();
        }
        ok
    }

    /// Save the network section (decision 1): validate the SOCKS5 entry
    /// and every Electrum server, stage the new values on the `GuiConfig`
    /// and build the new `CoreConfig`. Fable 005 (item 3): `gui.toml` is
    /// NOT written here — it is persisted only when the restart SUCCEEDS
    /// ([`Self::apply_restart_result`]), so a failed restart leaves the
    /// file untouched and a mistyped value can never block the next start.
    /// The caller then runs `CoreHandle::restart` with the returned
    /// config; "Reconnecting…" is set here and cleared by the next `Sync`
    /// flush.
    pub fn save_network(&mut self) -> Result<CoreConfig, SettingsSaveError> {
        // P6-V15: the address must be valid while the switch is on (empty is
        // not a proxy); while it is off the box keeps a valid value (see
        // `set_socks5_enabled`) and a bad one is simply not stored.
        if self.socks5_enabled && !socks5_address_is_valid(&self.socks5_input) {
            return Err(SettingsSaveError::Invalid(format!(
                "invalid SOCKS5 entry: \"{}\" (expected socks5://host:port)",
                self.socks5_input
            )));
        }
        if let Some(bad) = self
            .electrum_servers()
            .iter()
            .find(|s| !electrum_server_is_valid(s))
        {
            return Err(SettingsSaveError::Invalid(format!(
                "invalid Electrum server: \"{bad}\" (expected host:port)"
            )));
        }
        let servers = self.electrum_servers().to_vec();
        let Some(gui) = self.gui.as_mut() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        let socks5 = self.socks5_input.trim();
        if socks5_address_is_valid(socks5) {
            gui.socks5 = Some(socks5.to_owned());
        }
        gui.socks5_enabled = self.socks5_enabled;
        gui.electrum_enabled = self.electrum_enabled;
        gui.electrum_servers = servers;
        // Fable 005: staged only — `apply_restart_result` persists these
        // once the restart lands (a failed restart leaves gui.toml
        // untouched).
        let cfg = gui.to_core_config();
        self.restart_config = Some(cfg.clone());
        self.restarting = true;
        Ok(cfg)
    }

    /// The `CoreHandle::restart` result landed (decision 1): `Ok`
    /// PERSISTS the network values staged by [`Self::save_network`] to
    /// `gui.toml` NOW (Fable 005 item 3 — a failed restart leaves the file
    /// untouched) and keeps "Reconnecting…" up (the next `Sync` event
    /// clears it); `Err` drops it (the toast carries the message). A
    /// persist failure comes back so the caller can toast it.
    pub fn apply_restart_result(
        &mut self,
        res: &Result<(), CoreError>,
    ) -> Option<SettingsSaveError> {
        match res {
            Ok(()) => self.commit_network_save().err(),
            Err(_) => {
                self.restarting = false;
                None
            }
        }
    }

    /// Persist the network values staged by [`Self::save_network`] to
    /// `gui.toml` (Fable 005 item 3): the real app calls it only from
    /// [`Self::apply_restart_result`] on a successful restart; a save that
    /// never restarts (validation refusal) never reaches it.
    pub fn commit_network_save(&mut self) -> Result<(), SettingsSaveError> {
        let Some(gui) = self.gui.as_ref() else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        gui.save().map_err(Into::into)
    }

    /// No wallet to restart (node-less): drop "Reconnecting…" without a
    /// toast (the caller explains).
    pub fn cancel_restarting(&mut self) {
        self.restarting = false;
    }

    // ── reads for the screens ────────────────────────────────────────────

    /// The currency field value.
    #[must_use]
    pub fn currency(&self) -> &str {
        &self.currency
    }

    /// The rejected-currency message ("" = none).
    #[must_use]
    pub fn currency_error(&self) -> &str {
        &self.currency_error
    }

    /// The SOCKS5 field text.
    #[must_use]
    pub fn socks5(&self) -> &str {
        &self.socks5_input
    }

    /// The SOCKS5 error ("" = valid).
    #[must_use]
    pub fn socks5_error(&self) -> &str {
        &self.socks5_error
    }

    /// The "Use a SOCKS5 proxy" switch (P6-V15).
    #[must_use]
    pub fn socks5_enabled(&self) -> bool {
        self.socks5_enabled
    }

    /// "Show peers on Home" (P6-V15).
    #[must_use]
    pub fn show_peers_on_home(&self) -> bool {
        self.show_peers_on_home
    }

    /// Electrum on/off.
    #[must_use]
    pub fn electrum_enabled(&self) -> bool {
        self.electrum_enabled
    }

    /// The Electrum server field text.
    #[must_use]
    pub fn electrum_servers_text(&self) -> &str {
        &self.electrum_servers_input
    }

    /// The Electrum error ("" = valid).
    #[must_use]
    pub fn electrum_error(&self) -> &str {
        &self.electrum_error
    }

    /// The comma-separated server entries (trimmed; empties dropped).
    #[must_use]
    pub fn electrum_servers(&self) -> Vec<String> {
        self.electrum_servers_input
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Whether a restart is in flight ("Reconnecting…" is shown).
    #[must_use]
    pub fn restarting(&self) -> bool {
        self.restarting
    }

    /// The `CoreConfig` the last network save handed to `restart` (the
    /// node-less test seam; `None` = no save yet).
    #[must_use]
    pub fn restart_config(&self) -> Option<&CoreConfig> {
        self.restart_config.as_ref()
    }

    /// Explorer links on/off.
    #[must_use]
    pub fn explorer_links(&self) -> bool {
        self.explorer_links
    }

    /// The selected theme.
    #[must_use]
    pub fn theme(&self) -> Theme {
        self.theme
    }

    /// The selected colour scheme.
    #[must_use]
    pub fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// The interface language (P6-L0).
    #[must_use]
    pub fn language(&self) -> Language {
        self.language
    }

    /// The auto-lock minutes (the last value that reached `gui.toml`).
    #[must_use]
    pub fn auto_lock_minutes(&self) -> u32 {
        self.auto_lock_minutes
    }

    /// The auto-lock field text (P5-B3-2 decision 3).
    #[must_use]
    pub fn auto_lock_text(&self) -> &str {
        &self.auto_lock_input
    }

    /// The auto-lock validation error ("" = valid or empty).
    #[must_use]
    pub fn auto_lock_error(&self) -> &str {
        &self.auto_lock_error
    }

    /// The parsed + range-checked auto-lock value (`None` = the field does
    /// not hold a valid 1–60 minutes — nothing to save).
    #[must_use]
    pub fn auto_lock_value(&self) -> Option<u32> {
        let n = self.auto_lock_input.trim().parse::<u32>().ok()?;
        if auto_lock_range_error(n).is_none() {
            Some(n)
        } else {
            None
        }
    }
}

/// The currency picker's int value (the screen's chips bind to it): the
/// index into [`CURRENCIES`], 0 when the current value is not in the list
/// (a hand-edited file could hold anything — the picker just shows usd).
#[must_use]
pub fn currency_choice_index(code: &str) -> i32 {
    CURRENCIES
        .iter()
        .position(|c| *c == code)
        .map_or(0, |i| i32::try_from(i).unwrap_or(0))
}

/// The theme picker's int value (the screen's three rows bind to it):
/// 0 = light, 1 = dark, 2 = system.
#[must_use]
pub fn theme_choice_index(t: Theme) -> u8 {
    match t {
        Theme::Light => 0,
        Theme::Dark => 1,
        Theme::System => 2,
    }
}

/// The theme picker's int value back to a `Theme` (out-of-range → light,
/// the default — the UI never sends one).
#[must_use]
pub fn theme_from_choice(n: i32) -> Theme {
    match n {
        1 => Theme::Dark,
        2 => Theme::System,
        _ => Theme::Light,
    }
}

/// Write the `Settings` global from the VM (the app VM's sync path calls
/// this): the currency picker choice + error, explorer links, the theme
/// choice (and the `Theme` global's `dark` flag — decision 2: applied at
/// once) and the services section (P5-B3-1b: the shared VM's load state,
/// the three toggles, the error line and the save-in-flight flag).
pub fn sync_to_global(app: &App, vm: &SettingsVm) {
    let g = app.global::<SettingsGlobal>();
    g.set_currency_choice(currency_choice_index(vm.currency()));
    g.set_currency_error(SharedString::from(vm.currency_error()));
    g.set_explorer_links(vm.explorer_links());
    g.set_theme_choice(i32::from(theme_choice_index(vm.theme())));
    // Decision 2: the theme applies at once — no restart, no delay.
    app.global::<crate::Theme>().set_dark(vm.theme().is_dark());
    // P6-THEMES: the scheme applies at once too.
    g.set_scheme_choice(vm.scheme().index());
    app.global::<crate::Theme>().set_scheme(vm.scheme().index());
    // P6-L0: the interface language (each listed by its own name).
    g.set_language_text(SharedString::from(vm.language().label()));
    if vm.language_search.is_empty() && !g.get_language_search().is_empty() {
        g.set_language_search(SharedString::new());
    }
    let options = vm.language_options();
    let current = options.iter().position(|l| *l == vm.language());
    let rows: Vec<SharedString> = options.iter().map(|l| l.label().into()).collect();
    let shown = g.get_language_options();
    if !shown.iter().eq(rows.iter().cloned()) {
        g.set_language_options(slint::ModelRc::new(slint::VecModel::from(rows)));
    }
    g.set_language_current(current.map_or(-1, |i| i32::try_from(i).unwrap_or(-1)));
    // P6-V44: the Time section. The zone list (~600 lines) is rewritten
    // only when it moved.
    let t = vm.time();
    g.set_time_format_choice(i32::from(t.format().is_24h()));
    g.set_time_zone_manual(t.manual());
    g.set_time_zone_text(SharedString::from(
        t.button_text(crate::vm::home::unix_now()),
    ));
    // The search line is two-way bound and reports every keystroke; the VM
    // only ever CLEARS it (a pick, the switch), so only a clear is written
    // (never an echo under the cursor — P6-V01).
    if t.search().is_empty() && !g.get_time_zone_search().is_empty() {
        g.set_time_zone_search(SharedString::new());
    }
    if t.take_options_dirty() {
        let rows: Vec<SharedString> = t.options().into_iter().map(SharedString::from).collect();
        g.set_time_zone_options(slint::ModelRc::new(slint::VecModel::from(rows)));
    }
    g.set_time_zone_current(t.current_index());
    // P6-X37: Decimal places — the chip and its live example.
    g.set_rtm_decimals_choice(i32::from(vm.rtm_decimals()));
    g.set_rtm_decimals_example(SharedString::from(format::decimals_example(
        vm.rtm_decimals(),
    )));
    // Services section (P5-B3-1b).
    let s = vm.services();
    g.set_services_load_state(s.load_state().discriminant());
    g.set_services_fiat_price(s.fiat_price());
    g.set_services_update_check(s.update_check());
    g.set_services_ipfs_sel(s.ipfs_sel().discriminant());
    g.set_services_error(SharedString::from(s.error()));
    g.set_services_save_in_flight(s.save_in_flight());
}

/// Write the `SettingsNetwork` global from the VM (the app VM's sync path
/// calls this): the read-only peers line, the SOCKS5 error, Electrum
/// (+ error) and the "Reconnecting…" state (decision 1).
///
/// P6-V01 (Fable 001): NOT the two field texts — the app VM writes those
/// only when the VM's text moved (`AppVm::sync_network`). The fields report
/// through the global's deferred `changed` handlers, so an unconditional
/// write here (a peers flush between a keystroke and its handler) would put
/// the VM's older text under the cursor of the two-way bound box.
pub fn sync_network_to_global(app: &App, vm: &SettingsVm) {
    let g = app.global::<SettingsNetworkGlobal>();
    g.set_peers_text(SharedString::from(match vm.peers() {
        Some(p) => peers_line(p),
        None => crate::i18n::tr("no peers reported yet").into_owned(),
    }));
    // P6-X47 (P6-X38 review C2): a screen reader hears Home's sentence
    // ("8 of 8 peers connected, 5 subnets"), not "8/8 Peers - 5 Subnets".
    g.set_peers_label(SharedString::from(match vm.peers() {
        Some(p) => crate::vm::format::peers_pill(Some(p), None).2,
        None => crate::i18n::tr("no peers reported yet").into_owned(),
    }));
    g.set_socks5_error(SharedString::from(crate::i18n::tr_dyn(vm.socks5_error())));
    // P6-V15: the two switches (the VM may have refused "on").
    g.set_socks5_enabled(vm.socks5_enabled());
    g.set_show_peers_on_home(vm.show_peers_on_home());
    g.set_electrum_enabled(vm.electrum_enabled());
    g.set_electrum_error(SharedString::from(vm.electrum_error()));
    g.set_restarting(vm.restarting());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigError;
    use crate::vm::onboarding_services::LoadState;
    use std::path::PathBuf;

    /// A temp data dir for `gui.toml` round trips (removed best-effort).
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rl-gui-settings-test-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn currency_shape_and_list() {
        assert!(currency_is_valid("usd"));
        assert!(!currency_is_valid("us"), "two letters");
        assert!(!currency_is_valid("usdx"), "four letters");
        assert!(!currency_is_valid("USD"), "uppercase is refused");
        assert!(!currency_is_valid("u5d"), "digits are refused");
        assert_eq!(CURRENCIES.len(), 10, "the fixed list is ten codes");
        assert!(CURRENCIES.iter().all(|c| currency_is_valid(c)));
        assert_eq!(currency_choice_index("jpy"), 3);
        assert_eq!(currency_choice_index("usd"), 0);
        assert_eq!(currency_choice_index("xx"), 0, "unknown → usd slot");
    }

    #[test]
    fn socks5_validation() {
        assert!(socks5_is_valid(""), "empty = direct, valid");
        assert!(socks5_is_valid("  "));
        assert!(socks5_is_valid("socks5://127.0.0.1:9050"));
        assert!(socks5_is_valid("socks5h://proxy.example.com:1080"));
        assert!(!socks5_is_valid("socks5://:9050"), "no empty host");
        assert!(!socks5_is_valid("socks5://host"), "no port");
        assert!(!socks5_is_valid("socks5://host:0"), "port 0");
        assert!(!socks5_is_valid("socks5://host:99999"), "port > 65535");
        assert!(!socks5_is_valid("socks5://host:abc"), "non-numeric port");
        assert!(!socks5_is_valid("http://host:9050"), "wrong scheme");
        // P5-FX-005 (D4): the field delegates to `rl_core::validate_socks5_url`
        // — the SAME parser Core applies at start — so a host with a SPACE
        // passes the field (the parser checks non-empty host + port only) and
        // is refused later, at name resolution (fail-closed; a failed restart
        // keeps the running session, Fable 005 item 1). The pre-D4 field-level
        // copy refused spaces here; that copy no longer exists.
        assert!(
            socks5_is_valid("socks5://ho st:9050"),
            "space in host: parses here, fails at resolution"
        );
    }

    #[test]
    fn electrum_server_validation() {
        assert!(electrum_server_is_valid("127.0.0.1:50001"));
        assert!(electrum_server_is_valid("tcp://127.0.0.1:50001"));
        assert!(electrum_server_is_valid("electrum.example.com:50002"));
        assert!(!electrum_server_is_valid(""), "empty entry");
        assert!(!electrum_server_is_valid("host"), "no port");
        assert!(!electrum_server_is_valid("host:99999"), "port > 65535");
        assert!(!electrum_server_is_valid("host:0"), "port 0");
        assert!(!electrum_server_is_valid("ho st:50001"), "space");
    }

    #[test]
    fn peers_line_shape() {
        assert_eq!(
            peers_line(PeerSummary {
                connected: 3,
                limit: 8,
                distinct_subnets: 2,
            }),
            "3/8 Peers - 2 Subnets"
        );
        // P6-X38: "Peers" stays plural, one subnet is singular.
        assert_eq!(
            peers_line(PeerSummary {
                connected: 1,
                limit: 8,
                distinct_subnets: 1,
            }),
            "1/8 Peers - 1 Subnet"
        );
    }

    #[test]
    fn currency_round_trips_through_the_vm() {
        let mut vm = SettingsVm::new();
        assert_eq!(vm.currency(), "usd", "the default is usd");
        let prev = vm.propose_currency("eur").expect("eur is in the list");
        assert_eq!(prev, "usd");
        assert_eq!(vm.currency(), "eur");
        let prev = vm.propose_currency("usd").expect("back again");
        assert_eq!(prev, "eur");
        assert_eq!(vm.currency(), "usd");
        // A list-miss is refused: the value stays, the error names it.
        assert!(vm.propose_currency("xyp").is_none(), "not in the list");
        assert_eq!(vm.currency(), "usd");
        assert!(vm.currency_error().contains("xyp"));
        assert!(vm.propose_currency("EUR").is_none(), "uppercase is refused");
        assert_eq!(vm.currency(), "usd");
    }

    #[test]
    fn currency_persist_failure_reverts() {
        let mut vm = SettingsVm::new();
        let prev = vm.propose_currency("jpy").expect("accepted");
        vm.mark_currency_pending(prev);
        assert_eq!(vm.currency(), "jpy");
        assert!(
            vm.settle_currency(&Ok(())).is_none(),
            "a success keeps the new value"
        );
        assert_eq!(vm.currency(), "jpy");
        let prev = vm.propose_currency("brl").expect("accepted");
        vm.mark_currency_pending(prev);
        assert!(
            vm.settle_currency(&Err(CoreError::NotStarted)).is_some(),
            "a failure yields the toast message"
        );
        assert_eq!(vm.currency(), "jpy", "reverted to the previous value");
    }

    #[test]
    fn save_network_rejects_bad_entries_before_writing() {
        let dir = temp_dir("bad");
        let mut cfg = GuiConfig::defaults(dir.clone());
        cfg.socks5 = Some("socks5://127.0.0.1:9050".into());
        cfg.socks5_enabled = true;
        cfg.save().expect("seed the file");
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(cfg);
        // Bad SOCKS5: nothing written, nothing recorded.
        vm.set_socks5("socks5://host:99999");
        let err = vm.save_network().unwrap_err();
        assert!(matches!(err, SettingsSaveError::Invalid(_)));
        assert!(
            vm.restart_config().is_none(),
            "no restart config on refusal"
        );
        assert!(!vm.restarting());
        // Bad Electrum entry: same shape.
        vm.set_socks5("socks5://127.0.0.1:9050");
        vm.set_electrum_enabled(true);
        vm.set_electrum_servers("127.0.0.1:50001, bad entry");
        let err = vm.save_network().unwrap_err();
        assert!(matches!(err, SettingsSaveError::Invalid(_)));
        let reloaded = GuiConfig::load(&dir).expect("file unchanged");
        assert_eq!(reloaded.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
        assert!(!reloaded.electrum_enabled, "the file was not touched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V15 (finding 022): the switch refuses to turn on over an invalid
    /// address (never a proxy that cannot work, never a silent direct
    /// connection); turning it off reverts a bad box to the saved address.
    #[test]
    fn socks5_switch_refuses_an_invalid_address_and_off_reverts_it() {
        let dir = temp_dir("switch");
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(GuiConfig::defaults(dir.clone()));
        assert!(!vm.socks5_enabled());
        vm.set_socks5("socks5://host:99999");
        assert!(!vm.set_socks5_enabled(true), "refused");
        assert!(!vm.socks5_enabled(), "the switch stays off");
        assert!(vm.save_network().is_ok(), "off: the box is not validated");
        assert!(vm.restart_config().expect("saved").socks5.is_none());
        vm.set_socks5("");
        assert!(!vm.set_socks5_enabled(true), "empty is refused too");
        vm.set_socks5("socks5://127.0.0.1:9150");
        assert!(vm.set_socks5_enabled(true));
        vm.set_socks5("bad");
        assert!(vm.set_socks5_enabled(false));
        assert!(!vm.socks5_enabled());
        assert_eq!(
            vm.socks5(),
            "socks5://127.0.0.1:9050",
            "back to the saved address"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_network_writes_guiconfig_and_builds_coreconfig() {
        let dir = temp_dir("good");
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(GuiConfig::defaults(dir.clone()));
        vm.set_socks5("socks5://proxy:1080");
        assert!(
            vm.set_socks5_enabled(true),
            "a valid address: the switch turns on"
        );
        vm.set_electrum_enabled(true);
        vm.set_electrum_servers("tcp://a.example:50001, b.example:50002");
        let cfg = vm.save_network().expect("save ok");
        assert!(
            vm.restarting(),
            "Reconnecting… is up while the restart runs"
        );
        assert_eq!(
            cfg.socks5.as_deref(),
            Some("socks5://proxy:1080"),
            "the restart config carries the new proxy"
        );
        assert!(cfg.electrum_enabled);
        assert_eq!(
            cfg.electrum_servers,
            vec!["tcp://a.example:50001", "b.example:50002"]
        );
        assert_eq!(cfg.peer_limit, 8, "the rest of the config is untouched");
        assert!(!cfg.paranoid, "paranoid stays off (not a GUI setting)");
        // Fable 005 (item 3): while the restart is pending `gui.toml` is
        // UNTOUCHED — the staged values are persisted only when the result
        // is `Ok` (below), so a failed restart can never leave a file that
        // blocks the next start.
        let held = GuiConfig::load(&dir).expect("held read");
        assert!(
            !held.socks5_enabled,
            "no write while pending (the prefill, switch off)"
        );
        assert!(!held.electrum_enabled, "no write while pending");
        assert!(!dir.join("gui.toml").exists(), "no write while pending");
        // The recorded config is the same one (CoreConfig has no
        // PartialEq — compare field by field).
        let rec = vm.restart_config().expect("recorded");
        assert_eq!(rec.data_dir, cfg.data_dir);
        assert_eq!(rec.network, cfg.network);
        assert_eq!(rec.peer_limit, cfg.peer_limit);
        assert_eq!(rec.socks5, cfg.socks5);
        assert_eq!(rec.electrum_enabled, cfg.electrum_enabled);
        assert_eq!(rec.electrum_servers, cfg.electrum_servers);
        assert_eq!(rec.paranoid, cfg.paranoid);
        // An error result drops "Reconnecting…"; an Ok keeps it (the Sync
        // event clears it) AND persists the staged values (Fable 005, item
        // 3) — the file round trips only NOW.
        vm.apply_restart_result(&Ok(()));
        assert!(vm.restarting());
        let reloaded = GuiConfig::load(&dir).expect("reload");
        assert_eq!(reloaded.socks5.as_deref(), Some("socks5://proxy:1080"));
        assert!(reloaded.electrum_enabled);
        assert_eq!(reloaded.electrum_servers.len(), 2);
        vm.apply_flush(&UiFlush {
            sync: Some(rl_core::api::SyncProgress {
                phase: rl_core::api::SyncPhase::Headers,
                height: 1,
                target_height: 1,
                peers: 0,
                eta_secs: None,
                last_error: None,
                next_retry_secs: None,
                uncovered_below: None,
            }),
            ..Default::default()
        });
        assert!(!vm.restarting(), "the first Sync event clears it");
        vm.apply_restart_result(&Err(CoreError::NotStarted));
        assert!(!vm.restarting());
        vm.cancel_restarting();
        assert!(!vm.restarting());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scheme_round_trips_in_guiconfig() {
        let dir = temp_dir("scheme");
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(GuiConfig::defaults(dir.clone()));
        assert_eq!(vm.scheme(), Scheme::Blue, "Blue is the default (P6-X40)");
        for s in [Scheme::Classic, Scheme::Ink, Scheme::Blue] {
            vm.set_scheme(s).expect("save");
            assert_eq!(vm.scheme(), s);
            let reloaded = GuiConfig::load(&dir).expect("reload");
            assert_eq!(reloaded.scheme, s, "gui.toml keeps {}", s.as_str());
        }
        // Index and name round trip; out of range falls back to Classic (the Slint fallback).
        for s in Scheme::ALL {
            assert_eq!(Scheme::from_index(s.index()), s);
            assert_eq!(Scheme::from_name(s.as_str()), Some(s));
        }
        assert_eq!(Scheme::from_index(7), Scheme::Classic);
        assert_eq!(Scheme::from_name("purple"), None);
    }

    /// P6-X40 (the owner, 11-26): a first start (no gui.toml) opens light and Blue, and a
    /// gui.toml without a `scheme` key (written before P6-THEMES) also gets Blue.
    #[test]
    fn first_start_is_light_and_blue() {
        let dir = temp_dir("first-start");
        let cfg = GuiConfig::load(&dir).expect("no gui.toml loads the defaults");
        assert_eq!(cfg.theme, Theme::Light, "first start is light");
        assert_eq!(cfg.scheme, Scheme::Blue, "first start is Blue");
        let mut vm = SettingsVm::new();
        assert_eq!(vm.scheme(), Scheme::Blue, "a new SettingsVm starts on Blue");
        vm.apply_gui_config(cfg);
        assert_eq!(vm.scheme(), Scheme::Blue);
        std::fs::write(dir.join("gui.toml"), "theme = \"light\"\n").expect("write gui.toml");
        let old = GuiConfig::load(&dir).expect("a gui.toml without scheme loads");
        assert_eq!(old.scheme, Scheme::Blue, "a missing scheme key means Blue");
        assert_eq!(old.theme, Theme::Light);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_and_explorer_round_trip_in_guiconfig() {
        let dir = temp_dir("theme");
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(GuiConfig::defaults(dir.clone()));
        assert_eq!(vm.theme(), Theme::Light);
        assert!(!vm.theme().is_dark());
        vm.set_theme(Theme::Dark).expect("dark");
        assert!(vm.theme().is_dark(), "dark applies at once");
        assert_eq!(vm.theme(), Theme::Dark);
        vm.set_theme(Theme::System).expect("system");
        assert!(!vm.theme().is_dark(), "system resolves light today");
        vm.set_explorer_links(true).expect("on");
        assert!(vm.explorer_links());
        let reloaded = GuiConfig::load(&dir).expect("reload");
        assert_eq!(reloaded.theme, Theme::System);
        assert!(reloaded.explorer_links);
        // The theme parse round trips all three values.
        assert_eq!(Theme::Light.as_str(), "light");
        assert_eq!(Theme::Dark.as_str(), "dark");
        assert_eq!(Theme::System.as_str(), "system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_without_guiconfig_is_a_typed_error() {
        let mut vm = SettingsVm::new();
        vm.set_socks5("socks5://127.0.0.1:9050");
        assert!(matches!(
            vm.save_network(),
            Err(SettingsSaveError::Invalid(_))
        ));
        assert!(matches!(
            vm.set_explorer_links(true),
            Err(SettingsSaveError::Invalid(_))
        ));
        assert!(matches!(
            vm.set_theme(Theme::Dark),
            Err(SettingsSaveError::Invalid(_))
        ));
    }

    #[test]
    fn peers_update_on_flush() {
        let mut vm = SettingsVm::new();
        assert!(vm.peers().is_none());
        vm.apply_flush(&UiFlush {
            peers: Some(PeerSummary {
                connected: 5,
                limit: 8,
                distinct_subnets: 4,
            }),
            ..Default::default()
        });
        assert_eq!(
            peers_line(vm.peers().expect("peers")),
            "5/8 Peers - 4 Subnets"
        );
    }

    #[test]
    fn config_save_load_round_trip_keeps_every_key() {
        let dir = temp_dir("roundtrip");
        let mut cfg = GuiConfig::defaults(dir.clone());
        cfg.socks5 = Some("socks5://127.0.0.1:9050".into());
        cfg.electrum_enabled = true;
        cfg.electrum_servers = vec!["127.0.0.1:50001".into()];
        cfg.theme = Theme::System;
        cfg.auto_lock_minutes = 7;
        cfg.explorer_links = true;
        cfg.save().expect("save");
        let reloaded = GuiConfig::load(&dir).expect("load");
        assert_eq!(reloaded, cfg, "every key round trips");
        // A write failure is a typed error, not a panic: point the data
        // dir under a plain FILE (create_dir_all cannot pass through it).
        std::fs::write(dir.join("plain.txt"), "x").expect("plain file");
        let under_file = GuiConfig::defaults(dir.join("plain.txt/child"));
        assert!(matches!(under_file.save(), Err(ConfigError::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── services section (P5-B3-1b: onboarding's shared VM) ────────────

    use rl_core::api::{IpfsPreviews, ServicesSettings};

    /// P6-X39 (review C3): a currency chip saved during the visit reaches
    /// the "Save services" payload — whether the section's load landed
    /// before the pick or after it. A failed pick changes nothing.
    #[test]
    fn save_services_keeps_a_currency_picked_in_the_same_visit() {
        // Loaded (eur), then the chip saves jpy.
        let mut vm = SettingsVm::default();
        assert!(vm.begin_services_load());
        vm.apply_services_load(Ok(sample_settings()));
        let prev = vm.propose_currency("jpy").expect("accepted");
        vm.mark_currency_pending(prev);
        assert!(vm.settle_currency(&Ok(())).is_none());
        vm.set_services_update_check(false);
        let p = vm.begin_services_save().expect("a save is due");
        assert_eq!(p.services.fiat_currency, "jpy", "the picked currency");
        assert!(!p.services.update_check);

        // The chip's save lands while the section's load is on its way.
        let mut vm = SettingsVm::default();
        assert!(vm.begin_services_load());
        let prev = vm.propose_currency("jpy").expect("accepted");
        vm.mark_currency_pending(prev);
        assert!(vm.settle_currency(&Ok(())).is_none());
        vm.apply_services_load(Ok(sample_settings())); // read "eur" earlier
        let p = vm.begin_services_save().expect("a save is due");
        assert_eq!(p.services.fiat_currency, "jpy", "the pick wins the race");

        // A pick that failed to save leaves the loaded currency.
        let mut vm = SettingsVm::default();
        assert!(vm.begin_services_load());
        vm.apply_services_load(Ok(sample_settings()));
        let prev = vm.propose_currency("jpy").expect("accepted");
        vm.mark_currency_pending(prev);
        assert!(vm.settle_currency(&Err(CoreError::NotStarted)).is_some());
        let p = vm.begin_services_save().expect("a save is due");
        assert_eq!(p.services.fiat_currency, "eur", "nothing was picked");
    }

    /// A wallet settings snapshot for the section's round trips: non-default
    /// values in every passthrough field so a save that dropped them fails.
    fn sample_settings() -> Settings {
        Settings {
            fee_rate_sats_per_vb: Some(7),
            paranoid: true,
            services: ServicesSettings {
                fiat_price: true,
                fiat_currency: "eur".into(),
                update_check: true,
                ipfs_previews: IpfsPreviews::Ask,
                ipfs_gateway: "https://gw.example".into(),
            },
        }
    }

    #[test]
    fn services_section_round_trips_repeatedly() {
        let mut vm = SettingsVm::default();
        // Fresh visit: a load is due; it never double-fires.
        assert!(vm.begin_services_load(), "a fresh load is due");
        assert!(!vm.begin_services_load(), "no double load");
        vm.apply_services_load(Ok(sample_settings()));
        assert_eq!(vm.services().load_state(), LoadState::Loaded);
        assert!(vm.services().fiat_price());
        assert!(vm.services().update_check());

        // Round trip 1 (price off + update check off): the payload keeps
        // the fee rate, paranoia, currency and gateway untouched
        // (read-modify-write over the loaded base).
        vm.set_services_fiat_price(false);
        vm.set_services_update_check(false);
        let Some(p1) = vm.begin_services_save() else {
            panic!("a save is due");
        };
        assert!(!p1.services.fiat_price, "the flipped price lands");
        assert!(!p1.services.update_check, "the flipped update check lands");
        assert_eq!(p1.fee_rate_sats_per_vb, Some(7), "fee rate passes through");
        assert!(p1.paranoid, "paranoia passes through");
        assert_eq!(p1.services.fiat_currency, "eur", "currency passes through");
        assert_eq!(
            p1.services.ipfs_gateway, "https://gw.example",
            "the gateway passes through"
        );
        assert_eq!(
            p1.services.ipfs_previews,
            IpfsPreviews::Ask,
            "IPFS passes through"
        );

        // Success: the shared VM's one-shot `saved` flag would block the
        // next round-trip, so the section resets and re-loads a fresh base.
        assert!(vm.apply_services_save(Ok(())), "the save landed");
        assert_eq!(
            vm.services().load_state(),
            LoadState::Loading,
            "success resets for the next round-trip"
        );
        assert!(vm.begin_services_load(), "the reload is due");

        // The wallet now holds the saved values; round trip 2 works on the
        // fresh base (the IPFS row to off).
        let mut wallet = sample_settings();
        wallet.services.fiat_price = false;
        wallet.services.update_check = false;
        vm.apply_services_load(Ok(wallet));
        assert_eq!(vm.services().load_state(), LoadState::Loaded);
        assert!(
            !vm.services().fiat_price(),
            "the reload reads the saved value"
        );
        vm.set_services_ipfs(2);
        let Some(p2) = vm.begin_services_save() else {
            panic!("round trip 2 is due");
        };
        assert_eq!(p2.services.ipfs_previews, IpfsPreviews::Off);
        assert!(!p2.services.fiat_price, "round trip 2 keeps round trip 1");
        assert!(vm.apply_services_save(Ok(())), "round trip 2 lands");
    }

    #[test]
    fn services_save_failure_keeps_the_base() {
        let mut vm = SettingsVm::default();
        assert!(vm.begin_services_load(), "the fresh load is due");
        vm.apply_services_load(Ok(sample_settings()));
        vm.set_services_update_check(false);
        assert!(vm.begin_services_save().is_some(), "a save is due");
        // A failure: no reset — the error line shows, the base survives and
        // a retry is possible.
        assert!(
            !vm.apply_services_save(Err(CoreError::Other("boom".into()))),
            "the failure is reported"
        );
        assert!(!vm.services().error().is_empty(), "the error line shows");
        assert_eq!(
            vm.services().load_state(),
            LoadState::Loaded,
            "the base survives a failed save"
        );
        assert!(vm.begin_services_save().is_some(), "the retry save is due");
    }

    #[test]
    fn services_save_without_a_load_has_nothing_to_write() {
        let mut vm = SettingsVm::default();
        assert!(vm.begin_services_save().is_none(), "no base, no payload");
        assert!(
            !vm.services().error().is_empty(),
            "the error line points back at a wallet"
        );
        // The stale-result guard: a save result with nothing in flight is
        // dropped (onboarding's shape), and a success with no base cannot
        // fabricate a reset.
        assert!(!vm.apply_services_save(Ok(())), "stale result dropped");
    }

    #[test]
    fn auto_lock_range_edges() {
        assert_eq!(
            auto_lock_range_error(0),
            Some("Enter between 1 and 60 minutes")
        );
        assert_eq!(auto_lock_range_error(AUTO_LOCK_MIN), None);
        assert_eq!(auto_lock_range_error(AUTO_LOCK_MAX), None);
        assert_eq!(
            auto_lock_range_error(61),
            Some("Enter between 1 and 60 minutes")
        );
        assert_eq!(
            auto_lock_range_error(u32::MAX),
            Some("Enter between 1 and 60 minutes")
        );
    }

    #[test]
    fn auto_lock_edit_validates_live() {
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(GuiConfig::defaults(temp_dir("al-seed")));
        assert_eq!(vm.auto_lock_minutes(), 10);
        assert_eq!(vm.auto_lock_text(), "10", "seeded from gui.toml");

        // In range: no error, the value parses.
        vm.set_auto_lock("15");
        assert_eq!(vm.auto_lock_error(), "");
        assert_eq!(vm.auto_lock_value(), Some(15));

        // Zero is out of range: the error shows, nothing would save.
        vm.set_auto_lock("0");
        assert_eq!(vm.auto_lock_error(), "Enter between 1 and 60 minutes");
        assert_eq!(vm.auto_lock_value(), None);

        // Not a number.
        vm.set_auto_lock("abc");
        assert_eq!(vm.auto_lock_error(), "Enter a number of minutes");
        assert_eq!(vm.auto_lock_value(), None);

        // Empty clears the error (mid-typing).
        vm.set_auto_lock("");
        assert_eq!(vm.auto_lock_error(), "");
        assert_eq!(vm.auto_lock_value(), None);
    }

    #[test]
    fn auto_lock_save_writes_guiconfig_and_reverts_on_failure() {
        let dir = temp_dir("al-save");
        let mut vm = SettingsVm::new();
        vm.apply_gui_config(GuiConfig::defaults(dir.clone()));
        assert_eq!(vm.auto_lock_minutes(), 10);

        // A valid edit persists at once (decision 3).
        vm.set_auto_lock("15");
        vm.set_auto_lock_minutes(vm.auto_lock_value().expect("valid"))
            .expect("save ok");
        assert_eq!(vm.auto_lock_minutes(), 15);
        let reloaded = GuiConfig::load(&dir).expect("reload");
        assert_eq!(reloaded.auto_lock_minutes, 15, "gui.toml carries the value");

        // A failed write reverts the FIELD to the last saved value.
        vm.set_auto_lock("45");
        // Break the target so the next save FAILS: `gui.toml` becomes a
        // DIRECTORY, so the write is an IO error. (A corrupt FILE would not
        // do it — `save` replaces the file whole and never parses it first.)
        let _ = std::fs::remove_file(dir.join("gui.toml"));
        std::fs::create_dir(dir.join("gui.toml")).expect("gui.toml becomes a directory");
        assert!(vm.set_auto_lock_minutes(45).is_err());
        assert_eq!(
            vm.auto_lock_minutes(),
            15,
            "the in-memory value did not move"
        );
        vm.revert_auto_lock();
        assert_eq!(vm.auto_lock_text(), "15", "the field reverts");
        assert_eq!(vm.auto_lock_error(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fable 005 (D4): one validator — every string the GUI accepts,
    /// Core's parser accepts too (one table, both schemes), and the shared
    /// refusals line up (the GUI must never accept what Core would refuse
    /// at the restart pre-check).
    #[test]
    fn gui_and_core_socks5_validation_agree() {
        let accepted = [
            "socks5://127.0.0.1:9050",
            "socks5://tor:9050",
            "socks5h://127.0.0.1:9050",
            "socks5h://proxy.example:1080",
            "socks5://127.0.0.1:1",
            "socks5://127.0.0.1:65535",
        ];
        for s in accepted {
            assert!(super::socks5_is_valid(s), "the GUI accepts {s}");
            assert!(rl_core::validate_socks5_url(s).is_ok(), "Core accepts {s}");
        }
        let refused = [
            "socks5://127.0.0.1",
            "socks5://127.0.0.1:0",
            "socks5://127.0.0.1:99999",
            "socks5://:9050",
            "socks://127.0.0.1:9050",
        ];
        for s in refused {
            assert!(!super::socks5_is_valid(s), "the GUI refuses {s}");
            assert!(rl_core::validate_socks5_url(s).is_err(), "Core refuses {s}");
        }
    }
}
