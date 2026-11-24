//! `gui.toml` (PLAN §4.6 `<data>/gui.toml`, P5-A1-1): the GUI-side settings —
//! `network`, `peer_limit`, `socks5`, `electrum { enabled, servers }`,
//! `theme`, `auto_lock_minutes` (default 10, PLAN §6.2), `explorer_links`
//! (default on, finding 019), `explorer_notice_seen` (default false) and
//! `connect` (default unset — the normal seeds + address
//! book, as on mainnet; P5-A2-E).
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
/// Michael 11-19). Light and dark stay a separate choice ([`Theme`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    /// Raptoreum Classic: the raptoreum.com palette (the default).
    Classic,
    /// Blue (Fable P6 palette A).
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

    /// A `Theme.scheme` index back to a scheme (out of range → Classic, the default).
    #[must_use]
    pub fn from_index(i: i32) -> Self {
        Self::ALL
            .into_iter()
            .find(|x| x.index() == i)
            .unwrap_or(Scheme::Classic)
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
    /// Optional SOCKS5 proxy URL (`socks5://host:port`, PLAN §5.3).
    pub socks5: Option<String>,
    /// Whether the Electrum fast path is enabled (PLAN §5.11; default off).
    pub electrum_enabled: bool,
    /// Curated Electrum server addresses.
    pub electrum_servers: Vec<String>,
    /// Window theme (default: light).
    pub theme: Theme,
    /// Colour scheme (default: Raptoreum Classic; P6-THEMES).
    pub scheme: Scheme,
    /// Minutes of inactivity before the wallet auto-locks (PLAN §6.2;
    /// default 10).
    pub auto_lock_minutes: u32,
    /// Whether the tx detail's txid and addresses are explorer links
    /// (finding 019, Michael 11-22: default on).
    pub explorer_links: bool,
    /// The one-time explorer notice was accepted (default false: the first
    /// click on an explorer link shows it).
    pub explorer_notice_seen: bool,
    /// Optional P2P endpoint list (`host:port`, PLAN §5.3). Empty means the
    /// normal seeds + address book (mainnet default behaviour); set it to
    /// point the live side at a specific node (the regtest harness ports).
    pub connect: Vec<(String, u16)>,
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
                let hint = "set $RL_DATA_DIR or $APPDATA";
                #[cfg(not(windows))]
                let hint = "set $RL_DATA_DIR, $XDG_DATA_HOME or $HOME";
                write!(f, "cannot resolve the data dir: {hint}")
            }
            ConfigError::Parse(m) => write!(f, "gui.toml is not valid TOML: {m}"),
            ConfigError::UnknownNetwork(n) => {
                write!(
                    f,
                    "gui.toml: unknown network {n:?} (want \"mainnet\", \"main\" or \"regtest\")"
                )
            }
            ConfigError::InvalidValue(m) => write!(f, "gui.toml: {m}"),
            ConfigError::Io(m) => write!(f, "gui.toml: cannot write the file: {m}"),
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
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            theme: Theme::Light,
            scheme: Scheme::Classic,
            auto_lock_minutes: 10,
            explorer_links: true,
            explorer_notice_seen: false,
            connect: Vec::new(),
        }
    }

    /// Load `<data_dir>/gui.toml`: a missing file yields [`Self::defaults`];
    /// each missing key falls back to its default. A key that is PRESENT but
    /// of the wrong type is a [`ConfigError::InvalidValue`] (finding 046: a
    /// wrong-typed proxy must not silently mean "no proxy"), and a present
    /// integer `auto_lock_minutes` clamps to 1–60 (P6-V19a: 0 loads as 1,
    /// above 60 as 60).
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
        cfg.socks5 = match value.get("socks5") {
            // Present but not a string (e.g. `socks5 = 9050`): fail loudly
            // instead of silently dropping a proxy the user configured
            // (finding 046). `""` is an explicit no-proxy.
            Some(v) => match v.as_str() {
                Some("") => None,
                Some(s) => Some(s.to_string()),
                None => {
                    return Err(ConfigError::InvalidValue(
                        "socks5 must be a string (a \"socks5://host:port\" URL or \"\" for no proxy)"
                            .into(),
                    ));
                }
            },
            None => None,
        };
        if let Some(electrum) = value.get("electrum") {
            if let Some(enabled) = electrum.get("enabled") {
                match enabled.as_bool() {
                    Some(b) => cfg.electrum_enabled = b,
                    // Present but not a boolean: an error, never a default.
                    None => {
                        return Err(ConfigError::InvalidValue(
                            "electrum.enabled must be a boolean".into(),
                        ));
                    }
                }
            }
            if let Some(servers) = electrum.get("servers").and_then(toml::Value::as_array) {
                for s in servers {
                    match s.as_str() {
                        Some(s) => cfg.electrum_servers.push(s.to_string()),
                        None => {
                            return Err(ConfigError::InvalidValue(
                                "electrum.servers entries must be strings".into(),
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
                    return Err(ConfigError::InvalidValue(format!(
                        "theme must be \"light\", \"dark\" or \"system\" (got {other:?})"
                    )));
                }
            };
        }
        if let Some(scheme) = value.get("scheme").and_then(toml::Value::as_str) {
            cfg.scheme = Scheme::from_name(scheme).ok_or_else(|| {
                ConfigError::InvalidValue(format!(
                    "scheme must be \"classic\", \"blue\" or \"ink\" (got {scheme:?})"
                ))
            })?;
        }
        cfg.auto_lock_minutes = parse_auto_lock(&value)?;
        cfg.explorer_links = match value.get("explorer_links") {
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => {
                    return Err(ConfigError::InvalidValue(
                        "explorer_links must be a boolean".into(),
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
                        "explorer_notice_seen must be a boolean".into(),
                    ));
                }
            },
            None => false,
        };
        cfg.connect = parse_connect(&value)?;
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
    /// `socks5` is written only while set; clearing it removes the key
    /// (absence = no proxy, the default). A file that exists but is not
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
        match &self.socks5 {
            Some(s) => {
                table.insert("socks5".into(), toml::Value::String(s.clone()));
            }
            // Cleared in the GUI → drop any stale key so absence means "no
            // proxy" (the default), matching a freshly-written file.
            None => {
                table.remove("socks5");
            }
        }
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
        match existing.as_deref() {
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
            socks5: self.socks5.clone(),
            electrum_enabled: self.electrum_enabled,
            electrum_servers: self.electrum_servers.clone(),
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
            "network must be a string (\"mainnet\", \"main\" or \"regtest\")".into(),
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
            "peer_limit must be a positive integer".into(),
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
            "auto_lock_minutes must be an integer".into(),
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
            "connect must be an array of \"host:port\" strings".into(),
        ));
    };
    let mut out = Vec::new();
    for e in list {
        let Some(s) = e.as_str() else {
            return Err(ConfigError::InvalidValue(
                "connect entries must be \"host:port\" strings".into(),
            ));
        };
        let Some((host, port)) = s.rsplit_once(':') else {
            return Err(ConfigError::InvalidValue(format!(
                "connect entry {s:?} must be \"host:port\""
            )));
        };
        if host.is_empty() {
            return Err(ConfigError::InvalidValue(format!(
                "connect entry {s:?} has an empty host"
            )));
        }
        let Ok(port) = port.parse::<u16>() else {
            return Err(ConfigError::InvalidValue(format!(
                "connect entry {s:?}: the port is not a 16-bit number"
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
        _ => Err(ConfigError::InvalidValue(format!(
            "{what} must be a positive integer"
        ))),
    }
}
