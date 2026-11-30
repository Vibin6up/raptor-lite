//! `gui.toml` (PLAN §4.6 `<data>/gui.toml`, P5-A1-1): the GUI-side settings —
//! `network`, `peer_limit`, `socks5` + `socks5_enabled` (P6-V15: the address,
//! prefilled with Tor's default and kept while the switch is off; the switch
//! defaults off), `electrum { enabled, servers }` (servers prefilled with the
//! curated list), `theme`, `auto_lock_minutes` (default 10, PLAN §6.2),
//! `explorer_links` (default on, finding 019), `explorer_notice_seen`
//! (default false), `show_peers_on_home` (default on, P6-W27), `time_format`
//! (`"12h"` | `"24h"`, default `"12h"`), `time_zone_manual` (default off),
//! `time_zone` (an IANA name, unset by default — P6-V44), `rtm_decimals`
//! (0..=8, default 2; a missing or out-of-range value means 2 — P6-X37),
//! `connect`
//! (default unset — the normal seeds + address book, as on mainnet;
//! P5-A2-E) and `two_step_nudge` (P6-V21, default unasked; written only by
//! its own save).
//!
//! A missing file or a missing key means the default. A file that exists but
//! is not valid TOML, or a value that is not one of the accepted ones, is a
//! `ConfigError`: the user wrote that file, so failing loudly beats
//! silently running on the wrong network.
//!
//! The data dir itself is resolved by rl-core's one resolver (PLAN §4.6,
//! Fable 021 item 3): a non-empty `$RL_DATA_DIR`, else `%APPDATA%\RaptorLite`
//! on Windows, else `$XDG_DATA_HOME/raptorlite`, else
//! `~/.local/share/raptorlite`.

use std::io::Write;
use std::path::{Path, PathBuf};

use rl_core::Chain;
use rl_core::api::CoreConfig;

/// The SOCKS5 box's prefill (P6-V15, finding 022): the Tor service's standard
/// local port. Tor Browser's own proxy listens on 9150 (the screen's helper
/// line says so).
pub const DEFAULT_SOCKS5: &str = "socks5://127.0.0.1:9050";

/// The curated Electrum servers as owned strings (rl-core's one list,
/// [`rl_core::CURATED_ELECTRUM_SERVERS`], P6-V15 finding 023).
#[must_use]
pub fn curated_electrum_servers() -> Vec<String> {
    rl_core::CURATED_ELECTRUM_SERVERS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// The window theme (`gui.toml` `theme`; the `Theme` global's `dark` flag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    /// Light (the `Theme` global default).
    Light,
    /// Dark.
    Dark,
    /// Follow the OS preference (P5-B3-1): the choice round-trips in
    /// `gui.toml`; the resolution happens at the GUI boundary (the
    /// `Theme` global's `dark` flag), which currently falls back to
    /// light until OS-level detection lands post-v1.
    System,
}

impl Theme {
    /// The `gui.toml` value (`theme = "light" | "dark" | "system"`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::System => "system",
        }
    }

    /// Whether this choice applies the dark palette right now (decision 2:
    /// the theme is applied at once — `Dark` flips the `Theme` global's
    /// `dark` flag; `Light` and `System` clear it).
    #[must_use]
    pub fn is_dark(&self) -> bool {
        matches!(self, Theme::Dark)
    }
}

/// The colour scheme (`gui.toml` `scheme`; the `Theme` global's `scheme` index, P6-THEMES,
/// The owner, 11-19). Light and dark stay a separate choice ([`Theme`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    /// Raptoreum Classic: the raptoreum.com palette.
    Classic,
    /// Blue (Fable P6 palette A; the default since P6-X40, the owner, 11-26).
    Blue,
    /// Ink and Paper (Fable P6 palette B).
    Ink,
}

impl Scheme {
    /// Every scheme, in the Settings chip order (= its `Theme.scheme` index).
    pub const ALL: [Scheme; 3] = [Scheme::Classic, Scheme::Blue, Scheme::Ink];

    /// The `gui.toml` value (`scheme = "classic" | "blue" | "ink"`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Scheme::Classic => "classic",
            Scheme::Blue => "blue",
            Scheme::Ink => "ink",
        }
    }

    /// The name the Settings chips show.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Scheme::Classic => "Raptoreum Classic",
            Scheme::Blue => "Blue",
            Scheme::Ink => "Ink",
        }
    }

    /// The `Theme` global's `scheme` index (theme.slint picks the palette from it).
    #[must_use]
    pub fn index(&self) -> i32 {
        match self {
            Scheme::Classic => 0,
            Scheme::Blue => 1,
            Scheme::Ink => 2,
        }
    }

    /// A `gui.toml` value back to a scheme (`None` for anything else).
    #[must_use]
    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }

    /// A `Theme.scheme` index back to a scheme (out of range → Classic, the Slint fallback).
    #[must_use]
    pub fn from_index(i: i32) -> Self {
        Self::ALL
            .into_iter()
            .find(|x| x.index() == i)
            .unwrap_or(Scheme::Classic)
    }
}

/// The interface language (`gui.toml` `language`, P6-L0): the screen texts
/// show in it. English is the default and costs nothing — another choice
/// loads its `.po` table on first use (`crate::i18n`). `load` reads an
/// absent or unknown value as English: a display choice never stops the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    /// English (the source language; the default).
    English,
    /// Indonesian.
    Indonesian,
    /// Malay.
    Malay,
    /// Czech.
    Czech,
    /// Danish.
    Danish,
    /// German.
    German,
    /// Spanish.
    Spanish,
    /// Filipino.
    Filipino,
    /// French.
    French,
    /// Italian.
    Italian,
    /// Hungarian.
    Hungarian,
    /// Dutch.
    Dutch,
    /// Norwegian.
    Norwegian,
    /// Polish.
    Polish,
    /// Portuguese (Brazil).
    Portuguese,
    /// Romanian.
    Romanian,
    /// Finnish.
    Finnish,
    /// Swedish.
    Swedish,
    /// Vietnamese.
    Vietnamese,
    /// Turkish.
    Turkish,
    /// Greek.
    Greek,
    /// Russian.
    Russian,
    /// Ukrainian.
    Ukrainian,
    /// Chinese (Simplified).
    Chinese,
    /// Japanese.
    Japanese,
    /// Korean.
    Korean,
}

impl Language {
    /// Every language, in the picker order (= its `language-choice` index):
    /// English, then by the languages' own names.
    pub const ALL: [Language; 26] = [
        Language::English,
        Language::Indonesian,
        Language::Malay,
        Language::Czech,
        Language::Danish,
        Language::German,
        Language::Spanish,
        Language::Filipino,
        Language::French,
        Language::Italian,
        Language::Hungarian,
        Language::Dutch,
        Language::Norwegian,
        Language::Polish,
        Language::Portuguese,
        Language::Romanian,
        Language::Finnish,
        Language::Swedish,
        Language::Vietnamese,
        Language::Turkish,
        Language::Greek,
        Language::Russian,
        Language::Ukrainian,
        Language::Chinese,
        Language::Japanese,
        Language::Korean,
    ];

    /// The `gui.toml` value (`language = "en" | "de" | …`), also the folder
    /// under `lang/`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Language::English => "en",
            Language::Indonesian => "id",
            Language::Malay => "ms",
            Language::Czech => "cs",
            Language::Danish => "da",
            Language::German => "de",
            Language::Spanish => "es",
            Language::Filipino => "fil",
            Language::French => "fr",
            Language::Italian => "it",
            Language::Hungarian => "hu",
            Language::Dutch => "nl",
            Language::Norwegian => "nb",
            Language::Polish => "pl",
            Language::Portuguese => "pt",
            Language::Romanian => "ro",
            Language::Finnish => "fi",
            Language::Swedish => "sv",
            Language::Vietnamese => "vi",
            Language::Turkish => "tr",
            Language::Greek => "el",
            Language::Russian => "ru",
            Language::Ukrainian => "uk",
            Language::Chinese => "zh",
            Language::Japanese => "ja",
            Language::Korean => "ko",
        }
    }

    /// The name the picker shows — each language listed by its own name.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Language::English => "English",
            Language::Indonesian => "Bahasa Indonesia",
            Language::Malay => "Bahasa Melayu",
            Language::Czech => "Čeština",
            Language::Danish => "Dansk",
            Language::German => "Deutsch",
            Language::Spanish => "Español",
            Language::Filipino => "Filipino",
            Language::French => "Français",
            Language::Italian => "Italiano",
            Language::Hungarian => "Magyar",
            Language::Dutch => "Nederlands",
            Language::Norwegian => "Norsk bokmål",
            Language::Polish => "Polski",
            Language::Portuguese => "Português (Brasil)",
            Language::Romanian => "Română",
            Language::Finnish => "Suomi",
            Language::Swedish => "Svenska",
            Language::Vietnamese => "Tiếng Việt",
            Language::Turkish => "Türkçe",
            Language::Greek => "Ελληνικά",
            Language::Russian => "Русский",
            Language::Ukrainian => "Українська",
            Language::Chinese => "简体中文",
            Language::Japanese => "日本語",
            Language::Korean => "한국어",
        }
    }

    /// The English name: the list's search line takes it too.
    #[must_use]
    pub fn english_name(&self) -> &'static str {
        match self {
            Language::English => "English",
            Language::Indonesian => "Indonesian",
            Language::Malay => "Malay",
            Language::Czech => "Czech",
            Language::Danish => "Danish",
            Language::German => "German",
            Language::Spanish => "Spanish",
            Language::Filipino => "Filipino",
            Language::French => "French",
            Language::Italian => "Italian",
            Language::Hungarian => "Hungarian",
            Language::Dutch => "Dutch",
            Language::Norwegian => "Norwegian",
            Language::Polish => "Polish",
            Language::Portuguese => "Portuguese (Brazil)",
            Language::Romanian => "Romanian",
            Language::Finnish => "Finnish",
            Language::Swedish => "Swedish",
            Language::Vietnamese => "Vietnamese",
            Language::Turkish => "Turkish",
            Language::Greek => "Greek",
            Language::Russian => "Russian",
            Language::Ukrainian => "Ukrainian",
            Language::Chinese => "Chinese (Simplified)",
            Language::Japanese => "Japanese",
            Language::Korean => "Korean",
        }
    }

    /// The picker index.
    #[must_use]
    pub fn index(&self) -> i32 {
        Self::ALL
            .iter()
            .position(|x| x == self)
            .unwrap_or(0)
            .try_into()
            .unwrap_or(0)
    }

    /// A `gui.toml` value back to a language (`None` for anything else).
    #[must_use]
    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }

    /// A picker index back to a language (out of range → English, the
    /// Slint fallback).
    #[must_use]
    pub fn from_index(i: i32) -> Self {
        Self::ALL
            .into_iter()
            .find(|x| x.index() == i)
            .unwrap_or(Language::English)
    }
}

/// How times show their hour (`gui.toml` `time_format`, P6-V44, the owner
/// 11-24): 12-hour am/pm by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeFormat {
    /// `"2:30 PM"` (the default).
    H12,
    /// `"14:30"`.
    H24,
}

impl TimeFormat {
    /// The `gui.toml` value (`time_format = "12h" | "24h"`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            TimeFormat::H12 => "12h",
            TimeFormat::H24 => "24h",
        }
    }

    /// Whether times show 24-hour.
    #[must_use]
    pub fn is_24h(&self) -> bool {
        matches!(self, TimeFormat::H24)
    }
}

/// Everything `gui.toml` carries, with every key already defaulted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuiConfig {
    /// The data dir the file was loaded from (PLAN §4.6).
    pub data_dir: PathBuf,
    /// Which network to run on (default: mainnet, the CLI's default).
    pub network: Chain,
    /// Outbound peer slots (PLAN §5.3; default 8).
    pub peer_limit: u32,
    /// The SOCKS5 proxy address (`socks5://host:port`, PLAN §5.3), kept
    /// while the switch is off (P6-V15). Default: [`DEFAULT_SOCKS5`]; `None`
    /// = an empty box (`socks5 = ""`). It reaches Core only while
    /// [`Self::socks5_enabled`] is on.
    pub socks5: Option<String>,
    /// The "Use a SOCKS5 proxy" switch (P6-V15, default off). An older file
    /// with a `socks5` address and no `socks5_enabled` key loads as ON — a
    /// set address was an active proxy, and a user who had one must never
    /// silently connect directly after the update.
    pub socks5_enabled: bool,
    /// Whether the Electrum fast path is enabled (PLAN §5.11; default off).
    pub electrum_enabled: bool,
    /// The Electrum server list (default: the curated list, P6-V15). Empty
    /// with Electrum on means the curated list ([`Self::to_core_config`]).
    pub electrum_servers: Vec<String>,
    /// Window theme (default: light).
    pub theme: Theme,
    /// Colour scheme (default: Blue since P6-X40, the owner, 11-26; P6-THEMES).
    pub scheme: Scheme,
    /// The interface language (P6-L0; default English — absent or unknown
    /// values in `gui.toml` load as English, never an error).
    pub language: Language,
    /// Minutes of inactivity before the wallet auto-locks (PLAN §6.2;
    /// default 10).
    pub auto_lock_minutes: u32,
    /// Whether the tx detail's txid and addresses are explorer links
    /// (finding 019, the owner, 11-22: default on).
    pub explorer_links: bool,
    /// The one-time explorer notice was accepted (default false: the first
    /// click on an explorer link shows it).
    pub explorer_notice_seen: bool,
    /// Whether Home shows the peers pill under the sync pill (P6-V15,
    /// finding 024; default on since P6-W27: the peer count shows a first
    /// sync is working while the percentage jumps 0 -> 100).
    pub show_peers_on_home: bool,
    /// The hour format of every time shown (P6-V44; default 12-hour).
    pub time_format: TimeFormat,
    /// "Manually adjust time zone" (P6-V44; default off = the detected
    /// zone).
    pub time_zone_manual: bool,
    /// The manual zone's IANA name (P6-V44): used only while
    /// [`Self::time_zone_manual`] is on, kept while it is off. Always one
    /// the tzdb knows: `load` refuses a non-string and drops an unknown name
    /// (back to the detected zone, P6-X24).
    pub time_zone: Option<String>,
    /// The decimals a browsed RTM amount shows (P6-X37, the owner, 11-26;
    /// display only): 0..=8, default 2. `load` reads a missing, non-integer
    /// or out-of-range value as 2 — a display choice never stops the app.
    pub rtm_decimals: u8,
    /// Optional P2P endpoint list (`host:port`, PLAN §5.3). Empty means the
    /// normal seeds + address book (mainnet default behaviour); set it to
    /// point the live side at a specific node (the regtest harness ports).
    pub connect: Vec<(String, u16)>,
    /// P6-V21: the two-step unlock nudge's answer (`two_step_nudge`,
    /// default unasked). [`Self::save`] never writes it — only
    /// [`Self::save_two_step_nudge`] does — so a settings screen's older
    /// copy of this struct can never put it back.
    pub two_step_nudge: TwoStepNudge,
}

/// P6-V21 (finding 066 "First run"): what the user answered the two-step
/// unlock nudge. `gui.toml` key `two_step_nudge`: `"later"` or
/// `"dismissed"`; absent = [`TwoStepNudge::Unasked`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TwoStepNudge {
    /// Never answered: no Home line.
    #[default]
    Unasked,
    /// "Later": Home keeps the line "Two-step unlock is off. Set it up".
    Later,
    /// The line was dismissed: nothing more is shown.
    Dismissed,
}

impl TwoStepNudge {
    /// The value written to `gui.toml` (`None` = no key).
    #[must_use]
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            TwoStepNudge::Unasked => None,
            TwoStepNudge::Later => Some("later"),
            TwoStepNudge::Dismissed => Some("dismissed"),
        }
    }
}

/// Loading `gui.toml` failed (a missing file or key is NOT an error).
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The default data dir cannot be resolved (`$RL_DATA_DIR` unset or empty,
    /// and the platform base dir missing: `$APPDATA` on Windows,
    /// `$XDG_DATA_HOME` or `$HOME` elsewhere).
    NoBaseDir,
    /// The file exists but is not valid TOML.
    Parse(String),
    /// `network` is not `mainnet`/`main`/`regtest`.
    UnknownNetwork(String),
    /// A present value is not of its accepted kind/range.
    InvalidValue(String),
    /// Writing `<data_dir>/gui.toml` failed (P5-B3-1 `save`).
    Io(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::NoBaseDir => {
                #[cfg(windows)]
                let hint = crate::i18n::tr("set $RL_DATA_DIR or $APPDATA").into_owned();
                #[cfg(not(windows))]
                let hint =
                    crate::i18n::tr("set $RL_DATA_DIR, $XDG_DATA_HOME or $HOME").into_owned();
                write!(
                    f,
                    "{}",
                    crate::i18n::tr_args("cannot resolve the data dir: {}", &[&hint])
                )
            }
            ConfigError::Parse(m) => {
                write!(
                    f,
                    "{}",
                    crate::i18n::tr_args("gui.toml is not valid TOML: {}", &[m])
                )
            }
            ConfigError::UnknownNetwork(n) => {
                write!(
                    f,
                    "{}",
                    crate::i18n::tr_args(
                        "gui.toml: unknown network {} (want \"mainnet\", \"main\" or \"regtest\")",
                        &[&format!("{n:?}")]
                    )
                )
            }
            ConfigError::InvalidValue(m) => write!(f, "gui.toml: {m}"),
            ConfigError::Io(m) => {
                write!(
                    f,
                    "{}",
                    crate::i18n::tr_args("gui.toml: cannot write the file: {}", &[m])
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl GuiConfig {
    /// Every key at its default, for `data_dir` (PLAN §5.3 peer slots 8;
    /// §5.11 Electrum off; §6.2 auto-lock 10 min; explorer links on, the
    /// notice not yet seen — finding 019).
    pub fn defaults(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            network: Chain::Mainnet,
            peer_limit: 8,
            socks5: Some(DEFAULT_SOCKS5.to_string()),
            socks5_enabled: false,
            electrum_enabled: false,
            electrum_servers: curated_electrum_servers(),
            theme: Theme::Light,
            scheme: Scheme::Blue,
            language: Language::English,
            auto_lock_minutes: 10,
            explorer_links: true,
            explorer_notice_seen: false,
            show_peers_on_home: true,
            time_format: TimeFormat::H12,
            time_zone_manual: false,
            time_zone: None,
            rtm_decimals: crate::vm::format::DEFAULT_RTM_DECIMALS,
            connect: Vec::new(),
            two_step_nudge: TwoStepNudge::Unasked,
        }
    }

    /// Load `<data_dir>/gui.toml`: a missing file yields [`Self::defaults`];
    /// each missing key falls back to its default. A key that is PRESENT but
    /// of the wrong type is a [`ConfigError::InvalidValue`] (finding 046: a
    /// wrong-typed proxy must not silently mean "no proxy"), and a present
    /// integer `auto_lock_minutes` clamps to 1–60 (P6-V19a: 0 loads as 1,
    /// above 60 as 60). A `time_zone` string the tzdb does not know loads
    /// as the detected zone (`time_zone` `None`, manual off) with one stderr
    /// line, keeping every other setting (P6-X24). `rtm_decimals` is the one
    /// exception to the wrong-type rule (P6-X37): a missing, out-of-range or
    /// wrong-typed value (`rtm_decimals = "4"`) loads as the default 2
    /// without failing the load, and the next save of any setting writes 2.
    ///
    /// An empty `gui.toml` with a non-empty `gui.toml.bak` (the backup the
    /// atomic `save` keeps, P6-G05) loads the backup with one stderr line; a
    /// damaged backup is a [`ConfigError::Parse`]. Empty with no backup is
    /// the default (a fresh install); so is a missing file.
    pub fn load(data_dir: &Path) -> Result<Self, ConfigError> {
        let path = data_dir.join("gui.toml");
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::defaults(data_dir.to_path_buf()));
            }
            Err(e) => return Err(ConfigError::Parse(e.to_string())),
        };
        let mut cfg = Self::defaults(data_dir.to_path_buf());
        let text = if raw.trim().is_empty() {
            // An empty gui.toml is either a fresh install (no backup →
            // defaults) or a file whose contents were lost; the last
            // successfully saved copy sits in gui.toml.bak (the atomic
            // save, P6-G05), so recover it instead of starting on defaults.
            let Ok(backup) = std::fs::read_to_string(data_dir.join("gui.toml.bak")) else {
                return Ok(cfg);
            };
            if backup.trim().is_empty() {
                return Ok(cfg);
            }
            eprintln!("gui.toml is empty; loading the backup (gui.toml.bak)");
            backup
        } else {
            raw
        };
        let value: toml::Value =
            toml::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.network = parse_network(&value)?;
        cfg.peer_limit = parse_peer_limit(&value)?;
        // Present but not a string (e.g. `socks5 = 9050`): fail loudly
        // instead of silently dropping a proxy the user configured
        // (finding 046). `""` is an explicit no-proxy (an empty box).
        // Absent: the prefilled default address (the switch decides).
        if let Some(v) = value.get("socks5") {
            match v.as_str() {
                Some("") => cfg.socks5 = None,
                Some(s) => cfg.socks5 = Some(s.to_string()),
                None => {
                    return Err(ConfigError::InvalidValue(
                        crate::i18n::tr("socks5 must be a string (a \"socks5://host:port\" URL or \"\" for no proxy)").into_owned()
                    ));
                }
            }
        }
        // P6-V15 (finding 022): the switch. Absent ⇒ the old meaning — a
        // non-empty `socks5` address IS an active proxy (the migration that
        // must not go wrong); absent with no address ⇒ off. Present but not
        // a boolean is an error, never a default (finding 046).
        cfg.socks5_enabled = match value.get("socks5_enabled") {
            Some(v) => v.as_bool().ok_or_else(|| {
                ConfigError::InvalidValue(
                    crate::i18n::tr("socks5_enabled must be a boolean").into(),
                )
            })?,
            None => value
                .get("socks5")
                .and_then(toml::Value::as_str)
                .is_some_and(|s| !s.is_empty()),
        };
        // Fail closed: the switch on with no address can never mean a direct
        // connection.
        if cfg.socks5_enabled && cfg.socks5.as_deref().is_none_or(|s| s.trim().is_empty()) {
            return Err(ConfigError::InvalidValue(
                crate::i18n::tr("socks5_enabled is true but socks5 is empty (set a \"socks5://host:port\" address or turn the proxy off)").into_owned()
            ));
        }
        if let Some(electrum) = value.get("electrum") {
            if let Some(enabled) = electrum.get("enabled") {
                match enabled.as_bool() {
                    Some(b) => cfg.electrum_enabled = b,
                    // Present but not a boolean: an error, never a default.
                    None => {
                        return Err(ConfigError::InvalidValue(
                            crate::i18n::tr("electrum.enabled must be a boolean").into(),
                        ));
                    }
                }
            }
            if let Some(servers) = electrum.get("servers").and_then(toml::Value::as_array) {
                // A present list replaces the curated default (an empty one
                // stays empty: with Electrum on it means the curated list).
                cfg.electrum_servers.clear();
                for s in servers {
                    match s.as_str() {
                        Some(s) => cfg.electrum_servers.push(s.to_string()),
                        None => {
                            return Err(ConfigError::InvalidValue(
                                crate::i18n::tr("electrum.servers entries must be strings").into(),
                            ));
                        }
                    }
                }
            }
        }
        if let Some(theme) = value.get("theme").and_then(toml::Value::as_str) {
            cfg.theme = match theme {
                "light" => Theme::Light,
                "dark" => Theme::Dark,
                "system" => Theme::System,
                other => {
                    return Err(ConfigError::InvalidValue(crate::i18n::tr_args(
                        "theme must be \"light\", \"dark\" or \"system\" (got {})",
                        &[&format!("{other:?}")],
                    )));
                }
            };
        }
        if let Some(scheme) = value.get("scheme").and_then(toml::Value::as_str) {
            cfg.scheme = Scheme::from_name(scheme).ok_or_else(|| {
                ConfigError::InvalidValue(crate::i18n::tr_args(
                    "scheme must be \"classic\", \"blue\" or \"ink\" (got {})",
                    &[&format!("{scheme:?}")],
                ))
            })?;
        }
        // P6-L0: the interface language. Unlike the keys above, an ABSENT or
        // UNKNOWN value is a plain English, never an error — a display choice
        // must never stop the app from starting.
        if let Some(language) = value.get("language").and_then(toml::Value::as_str) {
            cfg.language = Language::from_name(language).unwrap_or(Language::English);
        }
        cfg.auto_lock_minutes = parse_auto_lock(&value)?;
        cfg.explorer_links = match value.get("explorer_links") {
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => {
                    return Err(ConfigError::InvalidValue(
                        crate::i18n::tr("explorer_links must be a boolean").into(),
                    ));
                }
            },
            // Finding 019 (DECIDED): links on by default when the key is absent.
            None => true,
        };
        cfg.explorer_notice_seen = match value.get("explorer_notice_seen") {
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => {
                    return Err(ConfigError::InvalidValue(
                        crate::i18n::tr("explorer_notice_seen must be a boolean").into(),
                    ));
                }
            },
            None => false,
        };
        cfg.show_peers_on_home = match value.get("show_peers_on_home") {
            Some(v) => v.as_bool().ok_or_else(|| {
                ConfigError::InvalidValue(
                    crate::i18n::tr("show_peers_on_home must be a boolean").into(),
                )
            })?,
            // P6-W27: on by default, so an absent key is on too.
            None => true,
        };
        // P6-V44: the time settings.
        cfg.time_format = match value.get("time_format") {
            Some(v) => match v.as_str() {
                Some("12h") => TimeFormat::H12,
                Some("24h") => TimeFormat::H24,
                _ => {
                    return Err(ConfigError::InvalidValue(crate::i18n::tr_args(
                        "time_format must be \"12h\" or \"24h\" (got {})",
                        &[&format!("{v}")],
                    )));
                }
            },
            None => TimeFormat::H12,
        };
        cfg.time_zone_manual = match value.get("time_zone_manual") {
            Some(v) => v.as_bool().ok_or_else(|| {
                ConfigError::InvalidValue(
                    crate::i18n::tr("time_zone_manual must be a boolean").into(),
                )
            })?,
            None => false,
        };
        cfg.time_zone = match value.get("time_zone") {
            // The tzdb's spelling (the lookup ignores ASCII case), so the
            // drop-down marks the saved row.
            Some(v) => match v.as_str() {
                Some(name) => match crate::vm::format::canonical_zone_id(name) {
                    Some(id) => Some(id),
                    // P6-X24 (delta a5F F2): a zone this build's tzdb does
                    // not know (renamed, or from a newer build) falls back
                    // to the detected zone for this one key, with one log
                    // line; every other setting still loads.
                    None => {
                        eprintln!("gui.toml: unknown time_zone; using the detected time zone");
                        cfg.time_zone_manual = false;
                        None
                    }
                },
                None => {
                    return Err(ConfigError::InvalidValue(crate::i18n::tr_args(
                        "time_zone must be an IANA time zone name such as \
                         \"America/New_York\" (got {})",
                        &[&format!("{v}")],
                    )));
                }
            },
            None => None,
        };
        // P6-X37: lenient on purpose (the owner's spec: a missing or
        // out-of-range value means 2).
        cfg.rtm_decimals = crate::vm::format::valid_rtm_decimals(
            value
                .get("rtm_decimals")
                .and_then(toml::Value::as_integer)
                .unwrap_or(i64::from(crate::vm::format::DEFAULT_RTM_DECIMALS)),
        );
        cfg.connect = parse_connect(&value)?;
        cfg.two_step_nudge = match value.get("two_step_nudge") {
            None => TwoStepNudge::Unasked,
            Some(v) => match v.as_str() {
                Some("later") => TwoStepNudge::Later,
                Some("dismissed") => TwoStepNudge::Dismissed,
                _ => {
                    return Err(ConfigError::InvalidValue(
                        crate::i18n::tr("two_step_nudge must be \"later\" or \"dismissed\"").into(),
                    ));
                }
            },
        };
        Ok(cfg)
    }

    /// The P2P endpoint list for [`rl_core::driver::LiveDriver::start`]
    /// (PLAN §5.3): an empty `connect` is `None` (the normal seeds + address
    /// book, as on mainnet); a non-empty list is passed through.
    pub fn connect_list(&self) -> Option<Vec<(String, u16)>> {
        if self.connect.is_empty() {
            None
        } else {
            Some(self.connect.clone())
        }
    }

    /// Resolve the default data dir (PLAN §4.6, the CLI's order) and load
    /// its `gui.toml`.
    pub fn load_default() -> Result<Self, ConfigError> {
        let dir = resolve_data_dir()?;
        Self::load(&dir)
    }

    /// Persist every key the settings screens own to `<data_dir>/gui.toml`
    /// (P5-B3-1: the settings screen's saves; P5-FX-006). Creates the data
    /// dir if needed.
    ///
    /// The write MERGES onto the existing file: it reads the file first and
    /// keeps every key the GUI does not own — most importantly `connect` —
    /// plus any key it does not recognise, then updates only the GUI-owned
    /// keys. So a `connect` set outside the GUI (the regtest harness, a
    /// hand-edited file) survives a theme pick, an explorer toggle or a
    /// network save instead of being dropped, which would send the next
    /// launch dialing seeds on mainnet or failing to start on regtest
    /// (Fable 006). With no existing file it writes a fresh one.
    ///
    /// `socks5` is always written (P6-V15: the address, `""` for an empty
    /// box) together with `socks5_enabled`. A file that exists but is not
    /// valid TOML is an error and is NOT overwritten. Comments in the file
    /// are lost (the round-trip goes through a `toml` table).
    ///
    /// The write is atomic (P6-G05): the new contents go to `gui.toml.tmp`
    /// (written and `sync_all`ed) and are then renamed over `gui.toml`, so a
    /// crash mid-save can never leave an empty file behind. Before the
    /// rename a non-empty existing `gui.toml` is copied to `gui.toml.bak`,
    /// and the backup is refreshed with the new contents after the rename,
    /// so it always holds the last successfully saved file; `load` recovers
    /// from it when `gui.toml` is empty.
    pub fn save(&self) -> Result<(), ConfigError> {
        std::fs::create_dir_all(&self.data_dir).map_err(|e| ConfigError::Io(e.to_string()))?;
        let path = self.data_dir.join("gui.toml");
        // Start from the existing table, if any, so `connect` and every key
        // the GUI does not own survive the rewrite. A missing file means a
        // fresh table; a malformed one errors before any write.
        let existing = match std::fs::read_to_string(&path) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(ConfigError::Io(e.to_string())),
        };
        let mut table: toml::Table = match existing.as_deref() {
            Some(raw) => toml::from_str(raw).map_err(|e| ConfigError::Parse(e.to_string()))?,
            None => toml::Table::new(),
        };
        table.insert(
            "network".into(),
            toml::Value::String(self.network.name().to_string()),
        );
        table.insert(
            "peer_limit".into(),
            toml::Value::Integer(self.peer_limit.into()),
        );
        // P6-V15: the address is kept while the switch is off; an empty box
        // is written as `""` (absence would load the prefilled default). The
        // switch is always written, so the old-file migration never applies
        // to a file this GUI saved.
        table.insert(
            "socks5".into(),
            toml::Value::String(self.socks5.clone().unwrap_or_default()),
        );
        table.insert(
            "socks5_enabled".into(),
            toml::Value::Boolean(self.socks5_enabled),
        );
        let mut electrum = toml::map::Map::new();
        electrum.insert(
            "enabled".into(),
            toml::Value::Boolean(self.electrum_enabled),
        );
        let servers: Vec<toml::Value> = self
            .electrum_servers
            .iter()
            .map(|s| toml::Value::String(s.clone()))
            .collect();
        electrum.insert("servers".into(), toml::Value::Array(servers));
        table.insert("electrum".into(), toml::Value::Table(electrum));
        table.insert(
            "theme".into(),
            toml::Value::String(self.theme.as_str().to_string()),
        );
        table.insert(
            "scheme".into(),
            toml::Value::String(self.scheme.as_str().to_string()),
        );
        table.insert(
            "language".into(),
            toml::Value::String(self.language.as_str().to_string()),
        );
        table.insert(
            "auto_lock_minutes".into(),
            toml::Value::Integer(self.auto_lock_minutes.into()),
        );
        table.insert(
            "explorer_links".into(),
            toml::Value::Boolean(self.explorer_links),
        );
        table.insert(
            "explorer_notice_seen".into(),
            toml::Value::Boolean(self.explorer_notice_seen),
        );
        table.insert(
            "show_peers_on_home".into(),
            toml::Value::Boolean(self.show_peers_on_home),
        );
        // P6-V44: the time settings; the manual zone is kept while the
        // switch is off (no zone picked yet = no key).
        table.insert(
            "time_format".into(),
            toml::Value::String(self.time_format.as_str().to_string()),
        );
        table.insert(
            "time_zone_manual".into(),
            toml::Value::Boolean(self.time_zone_manual),
        );
        match &self.time_zone {
            Some(z) => {
                table.insert("time_zone".into(), toml::Value::String(z.clone()));
            }
            None => {
                table.remove("time_zone");
            }
        }
        // P6-X37: the browsed amounts' decimals.
        table.insert(
            "rtm_decimals".into(),
            toml::Value::Integer(self.rtm_decimals.into()),
        );
        // P6-V21: `two_step_nudge` is not written here (the merge keeps the
        // file's value) — see `save_two_step_nudge`.
        self.write_table(existing.as_deref(), table)
    }

    /// P6-V21: persist only `two_step_nudge` (merged onto the existing file
    /// like [`Self::save`], written atomically the same way). Every other
    /// key stays exactly as the file has it, so this struct's other fields
    /// — possibly older than the file — are never written by this call.
    pub fn save_two_step_nudge(&self) -> Result<(), ConfigError> {
        std::fs::create_dir_all(&self.data_dir).map_err(|e| ConfigError::Io(e.to_string()))?;
        let path = self.data_dir.join("gui.toml");
        let existing = match std::fs::read_to_string(&path) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(ConfigError::Io(e.to_string())),
        };
        let mut table: toml::Table = match existing.as_deref() {
            Some(raw) => toml::from_str(raw).map_err(|e| ConfigError::Parse(e.to_string()))?,
            None => toml::Table::new(),
        };
        match self.two_step_nudge.as_str() {
            Some(v) => {
                table.insert("two_step_nudge".into(), toml::Value::String(v.to_owned()));
            }
            None => {
                table.remove("two_step_nudge");
            }
        }
        self.write_table(existing.as_deref(), table)
    }

    /// The atomic write shared by [`Self::save`] and
    /// [`Self::save_two_step_nudge`] (P6-G05): `table` goes to
    /// `gui.toml.tmp`, a non-empty `existing` file is backed up, the tmp
    /// file is renamed over `gui.toml` and the backup refreshed.
    fn write_table(&self, existing: Option<&str>, table: toml::Table) -> Result<(), ConfigError> {
        let path = self.data_dir.join("gui.toml");
        let raw = toml::to_string(&toml::Value::Table(table))
            .map_err(|e| ConfigError::Parse(e.to_string()))?;
        // Atomic write (P6-G05): the new contents go to gui.toml.tmp and
        // the live file is replaced by a rename, so a crash mid-write can
        // never leave an empty gui.toml behind (finding 046).
        let tmp = self.data_dir.join("gui.toml.tmp");
        let bak = self.data_dir.join("gui.toml.bak");
        let mut out = match std::fs::File::create(&tmp) {
            Ok(f) => f,
            Err(e) => return Err(ConfigError::Io(e.to_string())),
        };
        if let Err(e) = out.write_all(raw.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(ConfigError::Io(e.to_string()));
        }
        if let Err(e) = out.sync_all() {
            let _ = std::fs::remove_file(&tmp);
            return Err(ConfigError::Io(e.to_string()));
        }
        drop(out);
        // Back up the previous contents before the rename: a non-empty
        // gui.toml is worth preserving; a missing or empty file means a
        // fresh install and leaves no backup.
        match existing {
            Some(prev) if !prev.trim().is_empty() => {
                if let Err(e) = std::fs::copy(&path, &bak) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(ConfigError::Io(e.to_string()));
                }
            }
            _ => {}
        }
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            ConfigError::Io(e.to_string())
        })?;
        // Refresh the backup with the new contents so gui.toml.bak always
        // holds the last successfully saved file (a first save creates it,
        // which is what makes a truncated gui.toml recoverable).
        std::fs::copy(&path, &bak)
            .map(|_| ())
            .map_err(|e| ConfigError::Io(e.to_string()))
    }

    /// The [`CoreConfig`] this file describes (`paranoid` stays off —
    /// PLAN §5.5, not a GUI setting).
    pub fn to_core_config(&self) -> CoreConfig {
        CoreConfig {
            data_dir: self.data_dir.clone(),
            network: self.network,
            peer_limit: self.peer_limit,
            // P6-V15: the proxy only while the switch is on. On with no
            // address hands Core an empty one, which it refuses at start —
            // fail closed, never a direct fallback (load already rejects
            // that file).
            socks5: self
                .socks5_enabled
                .then(|| self.socks5.clone().unwrap_or_default()),
            electrum_enabled: self.electrum_enabled,
            // P6-V15 (finding 023): Electrum on with an empty list means the
            // curated servers — never "enabled with no server".
            electrum_servers: if self.electrum_enabled && self.electrum_servers.is_empty() {
                curated_electrum_servers()
            } else {
                self.electrum_servers.clone()
            },
            paranoid: false,
        }
    }
}

/// The default data dir (PLAN §4.6): rl-core's single shared resolver
/// ([`rl_core::data_dir::resolve_data_dir`]), so the GUI and the CLI agree
/// — a non-empty `$RL_DATA_DIR`, else `%APPDATA%\RaptorLite` on Windows,
/// else `$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`.
pub fn resolve_data_dir() -> Result<PathBuf, ConfigError> {
    rl_core::data_dir::resolve_data_dir().map_err(|_| ConfigError::NoBaseDir)
}

/// Whether the raw bytes of `<data_dir>/gui.toml` OR `gui.toml.bak` mention
/// a proxy — a case-insensitive `socks5` anywhere in either file (Fable
/// 052): the start-failure window tells the user whose damaged file set a
/// proxy that the default settings connect without it, and makes Quit the
/// default. Both files, because an empty `gui.toml` loads its backup, so the
/// load error may come from either (P6-G16-F1). Works on a file that does
/// not parse (lossy UTF-8 over the raw bytes); a missing file is "no
/// proxy"; any other read error fails closed (a proxy).
pub fn bad_config_mentions_proxy(data_dir: &Path) -> bool {
    ["gui.toml", "gui.toml.bak"]
        .iter()
        .any(|name| file_mentions_proxy(&data_dir.join(name)))
}

/// One file of [`bad_config_mentions_proxy`]: `socks5` in the raw bytes;
/// NotFound → false; any other read error → true (fail closed).
fn file_mentions_proxy(path: &Path) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .to_ascii_lowercase()
            .contains("socks5"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Quarantine a damaged `<data_dir>/gui.toml` (Fable 052, the start-failure
/// window's "Start with default settings"): rename it to
/// `gui.toml.bad-YYYYMMDD-HHMMSS` (UTC, `unix_secs`; the civil date via
/// `crate::vm::format::civil_from_days`) so the next load finds no file
/// (the default) and the user's file is kept for inspection. A name already
/// taken (a second quarantine in the same second) gets `-2`, `-3`, … — the
/// file is never deleted and never overwritten. Returns the new path.
pub fn quarantine_bad_config(data_dir: &Path, unix_secs: i64) -> Result<PathBuf, ConfigError> {
    let (year, month, day) = crate::vm::format::civil_from_days(unix_secs.div_euclid(86_400));
    let sod = unix_secs.rem_euclid(86_400);
    let (hh, mm, ss) = (sod / 3_600, (sod % 3_600) / 60, sod % 60);
    let base = format!("gui.toml.bad-{year:04}{month:02}{day:02}-{hh:02}{mm:02}{ss:02}");
    let mut target = data_dir.join(base.clone());
    let mut suffix = 1u32;
    while target.exists() {
        suffix += 1;
        target = data_dir.join(format!("{base}-{suffix}"));
    }
    let src = data_dir.join("gui.toml");
    std::fs::rename(&src, &target).map_err(|e| ConfigError::Io(e.to_string()))?;
    Ok(target)
}

/// `network`: `mainnet`/`main` → mainnet, `regtest` → regtest; absent → the
/// default (mainnet); a present value of the wrong type →
/// [`ConfigError::InvalidValue`]; an unknown name →
/// [`ConfigError::UnknownNetwork`].
fn parse_network(value: &toml::Value) -> Result<Chain, ConfigError> {
    let Some(raw) = value.get("network") else {
        return Ok(Chain::Mainnet);
    };
    let Some(s) = raw.as_str() else {
        return Err(ConfigError::InvalidValue(
            crate::i18n::tr("network must be a string (\"mainnet\", \"main\" or \"regtest\")")
                .into(),
        ));
    };
    match s {
        "mainnet" | "main" => Ok(Chain::Mainnet),
        "regtest" => Ok(Chain::Regtest),
        other => Err(ConfigError::UnknownNetwork(other.to_string())),
    }
}

/// `peer_limit`: a positive integer (default 8 when absent; a present key
/// with the wrong type is an error, never the default).
fn parse_peer_limit(value: &toml::Value) -> Result<u32, ConfigError> {
    let Some(raw) = value.get("peer_limit") else {
        return Ok(8);
    };
    let Some(n) = raw.as_integer() else {
        return Err(ConfigError::InvalidValue(
            crate::i18n::tr("peer_limit must be a positive integer").into(),
        ));
    };
    positive_u32(n, "peer_limit")
}

/// The auto-lock range in minutes (finding 011: the Security screen's
/// 1–60; a hand-edited `gui.toml` clamps into it at load).
pub const AUTO_LOCK_MINUTES: std::ops::RangeInclusive<u32> = 1..=60;

/// `auto_lock_minutes`: an integer (default 10 when absent), clamped to
/// 1–60 — more than an hour loads as 60 (P6-G05), and 0 or less loads as 1
/// (P6-V19a, finding 011): a hand-edited file can never switch auto-lock
/// off. A value that is not an integer stays an error.
fn parse_auto_lock(value: &toml::Value) -> Result<u32, ConfigError> {
    let Some(raw) = value.get("auto_lock_minutes") else {
        return Ok(10);
    };
    let Some(n) = raw.as_integer() else {
        return Err(ConfigError::InvalidValue(
            crate::i18n::tr("auto_lock_minutes must be an integer").into(),
        ));
    };
    let (lo, hi) = (*AUTO_LOCK_MINUTES.start(), *AUTO_LOCK_MINUTES.end());
    Ok(u32::try_from(n.clamp(i64::from(lo), i64::from(hi))).unwrap_or(lo))
}

/// `connect`: an array of `"host:port"` strings (default unset when absent).
/// A non-string entry, a missing `:`, a bad port or an empty host is
/// [`ConfigError::InvalidValue`] — the user wrote that file, so fail loudly.
fn parse_connect(value: &toml::Value) -> Result<Vec<(String, u16)>, ConfigError> {
    let Some(raw) = value.get("connect") else {
        return Ok(Vec::new());
    };
    let Some(list) = raw.as_array() else {
        return Err(ConfigError::InvalidValue(
            crate::i18n::tr("connect must be an array of \"host:port\" strings").into(),
        ));
    };
    let mut out = Vec::new();
    for e in list {
        let Some(s) = e.as_str() else {
            return Err(ConfigError::InvalidValue(
                crate::i18n::tr("connect entries must be \"host:port\" strings").into(),
            ));
        };
        let Some((host, port)) = s.rsplit_once(':') else {
            return Err(ConfigError::InvalidValue(crate::i18n::tr_args(
                "connect entry {} must be \"host:port\"",
                &[&format!("{s:?}")],
            )));
        };
        if host.is_empty() {
            return Err(ConfigError::InvalidValue(crate::i18n::tr_args(
                "connect entry {} has an empty host",
                &[&format!("{s:?}")],
            )));
        }
        let Ok(port) = port.parse::<u16>() else {
            return Err(ConfigError::InvalidValue(crate::i18n::tr_args(
                "connect entry {}: the port is not a 16-bit number",
                &[&format!("{s:?}")],
            )));
        };
        out.push((host.to_string(), port));
    }
    Ok(out)
}

/// A positive `u32` out of a TOML integer (rejects 0, negatives and overflow).
fn positive_u32(n: i64, what: &str) -> Result<u32, ConfigError> {
    match u32::try_from(n) {
        Ok(v) if v > 0 => Ok(v),
        _ => Err(ConfigError::InvalidValue(crate::i18n::tr_args(
            "{} must be a positive integer",
            &[what],
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-V21: the nudge's answer is written by its own save only, and a
    /// settings save (an older in-memory config) never drops it.
    #[test]
    fn the_nudge_answer_survives_a_settings_save() {
        let dir = std::env::temp_dir().join(format!("rl-gui-config-nudge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let stale = GuiConfig::defaults(dir.clone());
        let mut cfg = GuiConfig::defaults(dir.clone());
        cfg.two_step_nudge = TwoStepNudge::Later;
        cfg.save_two_step_nudge().expect("nudge saves");
        assert_eq!(
            GuiConfig::load(&dir).expect("loads").two_step_nudge,
            TwoStepNudge::Later
        );
        stale.save().expect("settings save");
        assert_eq!(
            GuiConfig::load(&dir).expect("loads").two_step_nudge,
            TwoStepNudge::Later
        );
        cfg.two_step_nudge = TwoStepNudge::Dismissed;
        cfg.save_two_step_nudge().expect("nudge saves");
        assert_eq!(
            GuiConfig::load(&dir).expect("loads").two_step_nudge,
            TwoStepNudge::Dismissed
        );
        cfg.two_step_nudge = TwoStepNudge::Unasked;
        cfg.save_two_step_nudge().expect("nudge saves");
        let text = std::fs::read_to_string(dir.join("gui.toml")).expect("file");
        assert!(!text.contains("two_step_nudge"), "unasked leaves no key");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
