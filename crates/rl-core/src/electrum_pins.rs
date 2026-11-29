//! The Electrum TLS pin store: trust on first use per server (P6-V31,
//! The owner, 11-22; PLAN §5.11).
//!
//! One small app-level text file, `<data_dir>/electrum-pins.txt` ([`PIN_FILE`];
//! not in the wallet database: a restore runs before any wallet exists, and
//! the GUI and the CLI share it). Each line is keyed by `host:port`:
//!
//! ```text
//! pin     <host:port> <SPKI SHA-256, 64 lowercase hex> <first seen, YYYY-MM-DD>
//! refused <host:port> <SPKI SHA-256, 64 lowercase hex> <seen, YYYY-MM-DD>
//! ```
//!
//! The rule ([`ElectrumPins`], the [`rl_electrum::TlsPins`] policy every
//! wallet Electrum connection uses):
//! - the keys a server is held to are its `pin` line plus every fingerprint
//!   the app ships for it ([`crate::CURATED_ELECTRUM_PINS`], several per
//!   server since P6-X08), so a shipped key passes even over a stale
//!   recorded one;
//! - no pin at all: the key is recorded (first use) and the connection goes
//!   on — unless it can't be saved, then the server is refused
//!   ([`rl_electrum::CertRefused::PinsUnsaved`], P6-X08: an unrecorded first
//!   use would let any key through every time);
//! - one of its keys: the connection goes on;
//! - another key: refused ([`rl_electrum::CertRefused::Changed`]) and noted
//!   as a `refused` line, which Settings → Network shows with its "Trust the
//!   new certificate" action ([`trust_new`], after a confirm step).
//!
//! Servers are keyed by [`normalize_server`] (lower-case host, one trailing
//! dot dropped), in the file and in every lookup, so another spelling of a
//! curated server still meets its shipped keys (P6-X08).
//!
//! A refused server is handled like an unreachable one (the next server, or
//! the P2P scan): pinning never blocks a restore or a sync.
//!
//! Writes are atomic (a temp file, `sync_all`, then a rename). A damaged file
//! is treated the way P6-G16 treats a damaged `gui.toml`: never silently
//! replaced or overwritten — it stays for the user to inspect or move aside.
//! While it is damaged nothing is recorded, the shipped fingerprints still
//! apply, and a server without one is refused
//! ([`rl_electrum::CertRefused::PinsDamaged`]) rather than trusted unrecorded
//! (fail closed; the restore still falls back).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The refusal reason (re-exported so the front ends need no rl-electrum dep).
pub use rl_electrum::CertRefused;
use rl_electrum::TlsPins;

/// The pin file's name under the data dir.
pub const PIN_FILE: &str = "electrum-pins.txt";

/// A pin file larger than this is damaged (a real one holds a few lines).
const MAX_PIN_FILE_BYTES: usize = 256 * 1024;

/// Every user-facing refusal sentence starts with this, so a front end can
/// pick them out of the warning stream ([`is_refusal_message`]).
const SENTENCE_START: &str = "The certificate of ";

/// Serialises read-modify-write passes inside this process (the GUI's
/// "Trust" and Core's connections share one process).
static PIN_FILE_LOCK: Mutex<()> = Mutex::new(());

/// The pin file under `data_dir`.
#[must_use]
pub fn pin_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PIN_FILE)
}

/// One `pin` or `refused` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinEntry {
    /// `host:port`, [`normalize_server`]d.
    pub server: String,
    /// The key's SPKI SHA-256, lowercase 64-hex.
    pub spki_sha256: String,
    /// `YYYY-MM-DD` (UTC): first seen for a pin, seen for a refusal.
    pub date: String,
}

/// The parsed pin file: at most one `pin` and one `refused` line per server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinFile {
    /// Recorded (first use) or trusted keys.
    pub pins: Vec<PinEntry>,
    /// Keys a server offered that didn't match its pin (shown in Settings →
    /// Network until trusted, or until the server offers its pinned key again).
    pub refused: Vec<PinEntry>,
}

/// A pin store failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PinStoreError {
    /// The file exists but can't be read or doesn't parse (it is left as is).
    #[error("the saved server certificates file is damaged: {0}")]
    Damaged(String),
    /// The new contents couldn't be written (the old file is left as is).
    #[error("the saved server certificates file can't be written: {0}")]
    Io(String),
}

/// A refused server as Settings → Network shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// `host:port`.
    pub server: String,
    /// The first key it is held to (its recorded pin, else its first shipped
    /// one), lowercase 64-hex.
    pub old: String,
    /// The key it offered instead, lowercase 64-hex.
    pub new: String,
}

/// A shipped pin table: `(server, SPKI SHA-256)` lines, several per server
/// allowed ([`crate::CURATED_ELECTRUM_PINS`]; unit tests pass their own).
type Shipped = &'static [(&'static str, &'static str)];

/// The pin-store spelling of `server` (`host:port`): the host lower-cased
/// (ASCII) with one trailing dot dropped, the port as is. `X1.Raptoreum.com.:50002`
/// and `x1.raptoreum.com:50002` reach the same server, so they share one
/// pin and the shipped keys (P6-X08, finding 216).
#[must_use]
pub fn normalize_server(server: &str) -> String {
    match server.rsplit_once(':') {
        Some((host, port)) => server_key(host, port),
        None => server.to_ascii_lowercase(),
    }
}

/// [`normalize_server`] of `host:port`.
fn server_key(host: &str, port: impl std::fmt::Display) -> String {
    let host = host.strip_suffix('.').unwrap_or(host);
    format!("{}:{port}", host.to_ascii_lowercase())
}

/// The keys `table` ships for the (normalised) `server`, in table order.
fn shipped_in(table: Shipped, server: &str) -> Vec<&'static str> {
    table
        .iter()
        .filter(|(s, _)| *s == server)
        .map(|(_, p)| *p)
        .collect()
}

/// Every fingerprint the app ships for `server` (any spelling of a curated
/// server; empty for any other), in [`crate::CURATED_ELECTRUM_PINS`] order.
#[must_use]
pub fn shipped_pins(server: &str) -> Vec<&'static str> {
    shipped_in(crate::CURATED_ELECTRUM_PINS, &normalize_server(server))
}

/// The first shipped fingerprint for `server`, if it is a curated server
/// (any of [`shipped_pins`] passes; this one is what a confirm step shows).
#[must_use]
pub fn shipped_pin(server: &str) -> Option<&'static str> {
    shipped_pins(server).first().copied()
}

/// What a [`PinFile::decide`] pass changed in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Write {
    /// Nothing to save.
    Nothing,
    /// A first-use pin was recorded: the decision holds only once it is saved.
    FirstUse,
    /// A refusal line was added, updated or dropped.
    Refusals,
}

impl PinFile {
    /// `server` must already be [`normalize_server`]d.
    fn pin(&self, server: &str) -> Option<&PinEntry> {
        self.pins.iter().find(|e| e.server == server)
    }

    /// `server` must already be [`normalize_server`]d.
    fn refusal(&self, server: &str) -> Option<&PinEntry> {
        self.refused.iter().find(|e| e.server == server)
    }

    /// The keys the (normalised) `server` is held to: its recorded pin
    /// first, then each key `table` ships for it (repeats dropped).
    fn accepted(&self, table: Shipped, server: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .pin(server)
            .map(|e| e.spki_sha256.clone())
            .into_iter()
            .collect();
        for key in shipped_in(table, server) {
            if !out.iter().any(|k| k == key) {
                out.push(key.to_string());
            }
        }
        out
    }

    /// Every key `server` is held to: its recorded pin first, then each
    /// shipped one. Any of them passes; empty means first use.
    #[must_use]
    pub fn accepted_pins(&self, server: &str) -> Vec<String> {
        self.accepted(crate::CURATED_ELECTRUM_PINS, &normalize_server(server))
    }

    /// The first key `server` is held to: its recorded pin, else its first
    /// shipped one ([`Self::accepted_pins`] lists them all).
    #[must_use]
    pub fn effective_pin(&self, server: &str) -> Option<String> {
        self.accepted_pins(server).into_iter().next()
    }

    /// Every refused server with the first key it is held to, by server name.
    #[must_use]
    pub fn refusals(&self) -> Vec<Refusal> {
        let mut out: Vec<Refusal> = self
            .refused
            .iter()
            .filter_map(|r| {
                self.effective_pin(&r.server).map(|old| Refusal {
                    server: r.server.clone(),
                    old,
                    new: r.spki_sha256.clone(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.server.cmp(&b.server));
        out
    }

    /// Apply the trust-on-first-use rule for the (normalised) `server`
    /// offering `seen`, against the shipped keys in `table`; returns the
    /// decision and what changed in the file.
    fn decide(
        &mut self,
        table: Shipped,
        server: &str,
        seen: &str,
        today: &str,
    ) -> (Result<(), CertRefused>, Write) {
        let accepted = self.accepted(table, server);
        if accepted.iter().any(|k| k == seen) {
            // One of its keys (a shipped one wins over a stale recorded
            // pin): a stale refusal goes.
            let before = self.refused.len();
            self.refused.retain(|e| e.server != server);
            let write = if self.refused.len() == before {
                Write::Nothing
            } else {
                Write::Refusals
            };
            return (Ok(()), write);
        }
        let Some(pinned) = accepted.into_iter().next() else {
            self.pins.push(PinEntry {
                server: server.to_string(),
                spki_sha256: seen.to_string(),
                date: today.to_string(),
            });
            self.refused.retain(|e| e.server != server);
            return (Ok(()), Write::FirstUse);
        };
        let write = match self.refused.iter_mut().find(|e| e.server == server) {
            Some(e) if e.spki_sha256 == seen => Write::Nothing,
            Some(e) => {
                e.spki_sha256 = seen.to_string();
                e.date = today.to_string();
                Write::Refusals
            }
            None => {
                self.refused.push(PinEntry {
                    server: server.to_string(),
                    spki_sha256: seen.to_string(),
                    date: today.to_string(),
                });
                Write::Refusals
            }
        };
        (
            Err(CertRefused::Changed {
                server: server.to_string(),
                pinned,
                seen: seen.to_string(),
            }),
            write,
        )
    }
}

/// Load `<data_dir>/electrum-pins.txt`: a missing file is an empty store; an
/// unreadable or unparsable one is [`PinStoreError::Damaged`] (and is left
/// untouched).
pub fn load(data_dir: &Path) -> Result<PinFile, PinStoreError> {
    let bytes = match std::fs::read(pin_path(data_dir)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PinFile::default()),
        Err(e) => return Err(PinStoreError::Damaged(format!("it can't be read ({e})"))),
    };
    if bytes.len() > MAX_PIN_FILE_BYTES {
        return Err(PinStoreError::Damaged("it is too large".into()));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| PinStoreError::Damaged("it is not text".into()))?;
    parse(&text).map_err(PinStoreError::Damaged)
}

fn parse(text: &str) -> Result<PinFile, String> {
    let mut file = PinFile::default();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let n = i + 1;
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [kind, server, spki, date] = fields.as_slice() else {
            return Err(format!("line {n} doesn't have 4 fields"));
        };
        if !valid_server(server) {
            return Err(format!("line {n}: the server isn't host:port"));
        }
        if !is_hex64(spki) {
            return Err(format!("line {n}: the fingerprint isn't 64 lowercase hex"));
        }
        if !valid_date(date) {
            return Err(format!("line {n}: the date isn't YYYY-MM-DD"));
        }
        let list = match *kind {
            "pin" => &mut file.pins,
            "refused" => &mut file.refused,
            _ => return Err(format!("line {n}: unknown kind")),
        };
        // P6-X08: one spelling per server (a hand-typed `X1.Example.com.`
        // line is the same server as `x1.example.com`).
        let server = normalize_server(server);
        if list.iter().any(|e| e.server == server) {
            return Err(format!(
                "line {n}: a second {kind} line for the same server"
            ));
        }
        list.push(PinEntry {
            server,
            spki_sha256: (*spki).to_string(),
            date: (*date).to_string(),
        });
    }
    Ok(file)
}

fn render(file: &PinFile) -> String {
    let mut out = String::from(
        "# Raptor Lite: Electrum server certificate pins (trust on first use, PLAN 5.11).\n\
         # pin     <host:port> <SPKI SHA-256> <first seen>\n\
         # refused <host:port> <SPKI SHA-256> <seen>: changed; Settings > Network can trust it\n",
    );
    let mut pins: Vec<&PinEntry> = file.pins.iter().collect();
    pins.sort_by(|a, b| a.server.cmp(&b.server));
    for e in pins {
        out.push_str(&format!("pin {} {} {}\n", e.server, e.spki_sha256, e.date));
    }
    let mut refused: Vec<&PinEntry> = file.refused.iter().collect();
    refused.sort_by(|a, b| a.server.cmp(&b.server));
    for e in refused {
        out.push_str(&format!(
            "refused {} {} {}\n",
            e.server, e.spki_sha256, e.date
        ));
    }
    out
}

/// Write `file` atomically: a temp file beside it, `sync_all`, then a rename
/// over the live file (a crash mid-write leaves the old file whole).
fn save(data_dir: &Path, file: &PinFile) -> Result<(), PinStoreError> {
    let path = pin_path(data_dir);
    let tmp = data_dir.join(format!("{PIN_FILE}.tmp-{}", std::process::id()));
    let text = render(file);
    let written = (|| -> std::io::Result<()> {
        let mut out = std::fs::File::create(&tmp)?;
        out.write_all(text.as_bytes())?;
        out.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        PinStoreError::Io(e.to_string())
    })
}

/// Settings → Network's confirmed "Trust the new certificate": replace
/// `server`'s pin with the refused key `new_spki` (the one the confirm step
/// showed) and drop the refusal. `Ok(false)` when the file no longer holds
/// that refusal (nothing changes); a damaged file is an error and stays as is.
pub fn trust_new(data_dir: &Path, server: &str, new_spki: &str) -> Result<bool, PinStoreError> {
    let server = normalize_server(server);
    let server = server.as_str();
    let _guard = PIN_FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut file = load(data_dir)?;
    if file.refusal(server).map(|e| e.spki_sha256.as_str()) != Some(new_spki) {
        return Ok(false);
    }
    let today = today_utc();
    file.refused.retain(|e| e.server != server);
    file.pins.retain(|e| e.server != server);
    file.pins.push(PinEntry {
        server: server.to_string(),
        spki_sha256: new_spki.to_string(),
        date: today,
    });
    save(data_dir, &file)?;
    Ok(true)
}

/// A short form of a fingerprint for the confirm step: the first 16 hex
/// characters in groups of 4 (`f687 6f9d 1279 6b97`).
#[must_use]
pub fn short_fingerprint(hex: &str) -> String {
    hex.chars()
        .take(16)
        .collect::<Vec<char>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<String>>()
        .join(" ")
}

/// The plain sentence for a refused server (P6-V29a style: what happened,
/// what it may mean; one line, no trailing period). The GUI and the CLI both
/// show it.
#[must_use]
pub fn refusal_sentence(refused: &CertRefused) -> String {
    match refused {
        CertRefused::Changed { server, .. } => format!(
            "{SENTENCE_START}{server} changed, so the wallet doesn't use this server: the server may have a new key, or someone may be intercepting the connection"
        ),
        CertRefused::PinsDamaged { server, .. } => format!(
            "{SENTENCE_START}{server} can't be checked because the saved certificates file ({PIN_FILE} in the data folder) is damaged, so the wallet doesn't use this server: move that file aside to start over"
        ),
        CertRefused::PinsUnsaved { server, .. } => format!(
            "{SENTENCE_START}{server} can't be recorded because the saved certificates file ({PIN_FILE} in the data folder) can't be written, so the wallet doesn't use this server: check that the data folder is writable and not full"
        ),
    }
}

/// The plain sentence Settings → Network shows for a damaged pin file.
pub const DAMAGED_SENTENCE: &str = "The saved server certificates file (electrum-pins.txt in the data folder) is damaged, so the wallet only uses servers whose certificates it ships with: move that file aside to start over";

/// Whether a warning text is one of [`refusal_sentence`]'s (the CLI prints
/// these from the event stream).
#[must_use]
pub fn is_refusal_message(text: &str) -> bool {
    text.starts_with(SENTENCE_START)
}

/// The pin policy every wallet Electrum connection uses (TLS and
/// SOCKS5+TLS). [`Self::open`] is backed by the data dir's pin file, read
/// afresh on every check (so a "Trust" from Settings applies to the next
/// connection); [`Self::in_memory`] keeps the same rule for this process only
/// (runtimes built without a data dir, such as unit-test seams).
#[derive(Debug)]
pub struct ElectrumPins {
    backing: Backing,
    /// The shipped keys ([`crate::CURATED_ELECTRUM_PINS`]; unit tests swap
    /// in a table with several keys per server).
    shipped: Shipped,
}

#[derive(Debug)]
enum Backing {
    File(PathBuf),
    Memory(Mutex<PinFile>),
}

impl ElectrumPins {
    /// The store in `data_dir` (the file is created at the first recorded pin).
    #[must_use]
    pub fn open(data_dir: &Path) -> Self {
        Self {
            backing: Backing::File(data_dir.to_path_buf()),
            shipped: crate::CURATED_ELECTRUM_PINS,
        }
    }

    /// The same rule, kept in memory (shipped fingerprints included).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            backing: Backing::Memory(Mutex::new(PinFile::default())),
            shipped: crate::CURATED_ELECTRUM_PINS,
        }
    }

    /// Test seam: hold servers to `table`'s keys instead of the curated ones.
    #[cfg(test)]
    fn with_shipped(mut self, table: Shipped) -> Self {
        self.shipped = table;
        self
    }
}

impl TlsPins for ElectrumPins {
    fn check(&self, host: &str, port: u16, spki_sha256: &str) -> Result<(), CertRefused> {
        let server = server_key(host, port);
        let today = today_utc();
        match &self.backing {
            Backing::Memory(m) => {
                let mut file = m.lock().unwrap_or_else(|p| p.into_inner());
                file.decide(self.shipped, &server, spki_sha256, &today).0
            }
            Backing::File(data_dir) => {
                let _guard = PIN_FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                match load(data_dir) {
                    Ok(mut file) => {
                        let (decision, write) =
                            file.decide(self.shipped, &server, spki_sha256, &today);
                        if write == Write::Nothing {
                            return decision;
                        }
                        match save(data_dir, &file) {
                            Ok(()) => decision,
                            // P6-X08 (finding 216): a first-use key that
                            // isn't on disk would be "first use" again next
                            // time, for any key: refused (fail closed).
                            Err(e) if write == Write::FirstUse => {
                                tracing::warn!("electrum pins: {e}");
                                Err(CertRefused::PinsUnsaved {
                                    server,
                                    seen: spki_sha256.to_string(),
                                })
                            }
                            // Only a refusal line was lost: the decision
                            // stands; the next run decides again.
                            Err(e) => {
                                tracing::warn!("electrum pins: {e}");
                                decision
                            }
                        }
                    }
                    // Damaged (G16 rule): nothing is written; the shipped
                    // fingerprints still apply; no pin → refused.
                    Err(_) => {
                        let shipped = shipped_in(self.shipped, &server);
                        if shipped.contains(&spki_sha256) {
                            Ok(())
                        } else if let Some(p) = shipped.first() {
                            Err(CertRefused::Changed {
                                server,
                                pinned: (*p).to_string(),
                                seen: spki_sha256.to_string(),
                            })
                        } else {
                            Err(CertRefused::PinsDamaged {
                                server,
                                seen: spki_sha256.to_string(),
                            })
                        }
                    }
                }
            }
        }
    }
}

fn valid_server(s: &str) -> bool {
    match s.rsplit_once(':') {
        Some((host, port)) => !host.is_empty() && port.parse::<u16>().is_ok(),
        None => false,
    }
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

/// Today's UTC date as `YYYY-MM-DD`.
fn today_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian (Howard
/// Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    const KEY_A: &str = "f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659";
    const KEY_B: &str = "9a66a77eb6d7338f5f81d8d140eb8b6c0fb6d4c5f044ec7766978b1f30a9184a";

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rl-core-pins-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_781), (2026, 11, 24));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert!(valid_date(&today_utc()));
    }

    #[test]
    fn shipped_fingerprints_are_well_formed() {
        // No gap: every curated server ships at least one fingerprint
        // (fetched 2026-11-24, both reachable). A future gap would be named
        // in the CURATED_ELECTRUM_PINS comment and listed here. Several per
        // server are fine (P6-X08): adding a key is one data line.
        const NAMED_GAPS: &[&str] = &[];
        for server in crate::CURATED_ELECTRUM_SERVERS {
            let n = crate::CURATED_ELECTRUM_PINS
                .iter()
                .filter(|(s, _)| s == server)
                .count();
            if NAMED_GAPS.contains(server) {
                assert_eq!(n, 0, "{server} is a named gap");
            } else {
                assert!(n >= 1, "{server} needs a shipped fingerprint");
            }
        }
        for (i, (server, pin)) in crate::CURATED_ELECTRUM_PINS.iter().enumerate() {
            assert!(
                crate::CURATED_ELECTRUM_SERVERS.contains(server),
                "{server} isn't curated"
            );
            assert_eq!(
                normalize_server(server),
                *server,
                "{server}: write the lower-case host, no trailing dot"
            );
            assert!(is_hex64(pin), "{server}: {pin} isn't 64 lowercase hex");
            assert!(
                !crate::CURATED_ELECTRUM_PINS[..i].contains(&(*server, *pin)),
                "{server}: {pin} is listed twice"
            );
        }
    }

    /// P6-X08 (finding 214): a table with two keys for one server.
    const TWO_KEYS: &[(&str, &str)] = &[("two.example:50002", KEY_A), ("two.example:50002", KEY_B)];
    const KEY_C: &str = "0c5e2f7a41b9d38e6f05a7c2d94b1e8f3a6c0d5b7e9f1a2c4d6e8f0a1b3c5d7e";

    #[test]
    fn several_shipped_keys_for_one_server_either_passes() {
        let dir = temp_dir("twokeys");
        let pins = ElectrumPins::open(&dir).with_shipped(TWO_KEYS);
        pins.check("two.example", 50002, KEY_A)
            .expect("the first shipped key");
        pins.check("two.example", 50002, KEY_B)
            .expect("the second shipped key");
        let err = pins.check("two.example", 50002, KEY_C).unwrap_err();
        assert_eq!(
            err,
            CertRefused::Changed {
                server: "two.example:50002".into(),
                pinned: KEY_A.into(),
                seen: KEY_C.into(),
            },
            "a key outside every pin is still refused"
        );
        // Neither shipped key is recorded as a first use.
        assert!(load(&dir).unwrap().pins.is_empty());
        // The same in memory, and with a damaged file (shipped keys apply).
        let mem = ElectrumPins::in_memory().with_shipped(TWO_KEYS);
        mem.check("two.example", 50002, KEY_B).expect("in memory");
        assert!(mem.check("two.example", 50002, KEY_C).is_err());
        std::fs::write(pin_path(&dir), "pin nonsense\n").unwrap();
        pins.check("two.example", 50002, KEY_B)
            .expect("damaged file");
        assert!(matches!(
            pins.check("two.example", 50002, KEY_C),
            Err(CertRefused::Changed { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_matching_shipped_key_passes_over_a_stale_recorded_pin() {
        // The user trusted KEY_A (or it was a first use); a later release
        // ships KEY_B and KEY_C for the server, which now offers KEY_C.
        let dir = temp_dir("stale");
        std::fs::write(
            pin_path(&dir),
            format!("pin two.example:50002 {KEY_A} 2026-11-01\n"),
        )
        .unwrap();
        const LATER: &[(&str, &str)] =
            &[("two.example:50002", KEY_B), ("two.example:50002", KEY_C)];
        let pins = ElectrumPins::open(&dir).with_shipped(LATER);
        pins.check("two.example", 50002, KEY_C)
            .expect("a shipped key wins over the stale recorded one");
        pins.check("two.example", 50002, KEY_A)
            .expect("the recorded key still passes");
        let f = load(&dir).unwrap();
        assert!(f.refused.is_empty(), "nothing was refused");
        assert_eq!(
            f.pins[0].spki_sha256, KEY_A,
            "the recorded line is left as is"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_first_use_key_that_cannot_be_saved_is_refused() {
        // A data folder the pin file can't be written in: here one that
        // doesn't exist (portable; a read-only folder takes the same path:
        // `save` fails), so nothing can be recorded.
        let parent = temp_dir("unsaved");
        let dir = parent.join("missing");
        let pins = ElectrumPins::open(&dir);
        for key in [KEY_A, KEY_B] {
            let err = pins.check("example.org", 50002, key).unwrap_err();
            assert_eq!(
                err,
                CertRefused::PinsUnsaved {
                    server: "example.org:50002".into(),
                    seen: key.into(),
                },
                "an unsaved first use is never trusted"
            );
        }
        assert!(!pin_path(&dir).exists());
        // A curated server whose shipped key matches needs no write: passes.
        let (server, shipped) = crate::CURATED_ELECTRUM_PINS[0];
        let (host, port) = server.rsplit_once(':').unwrap();
        pins.check(host, port.parse().unwrap(), shipped)
            .expect("shipped key, nothing to save");
        // A changed key on a curated server is still Changed (the refusal
        // line is lost, the decision stands).
        let other = if shipped == KEY_A { KEY_B } else { KEY_A };
        assert!(matches!(
            pins.check(host, port.parse().unwrap(), other),
            Err(CertRefused::Changed { .. })
        ));
        let s = refusal_sentence(&CertRefused::PinsUnsaved {
            server: "example.org:50002".into(),
            seen: KEY_A.into(),
        });
        assert!(is_refusal_message(&s), "{s}");
        assert!(s.contains(PIN_FILE) && !s.contains('/'), "no path: {s}");
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_data_folder_refuses_a_first_use_key() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("readonly");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the mode; only assert where the folder really is
        // read-only for this process.
        let probe = dir.join("probe");
        if std::fs::write(&probe, b"x").is_err() {
            let pins = ElectrumPins::open(&dir);
            let err = pins.check("example.org", 50002, KEY_A).unwrap_err();
            assert!(matches!(err, CertRefused::PinsUnsaved { .. }), "{err:?}");
            assert!(pins.check("example.org", 50002, KEY_B).is_err());
            let (server, shipped) = crate::CURATED_ELECTRUM_PINS[0];
            let (host, port) = server.rsplit_once(':').unwrap();
            pins.check(host, port.parse().unwrap(), shipped)
                .expect("shipped key still passes");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_spellings_share_one_pin_and_the_shipped_keys() {
        let x1 = crate::CURATED_ELECTRUM_PINS[0];
        assert_eq!(x1.0, "x1.raptoreum.com:50002");
        for spelling in [
            "x1.raptoreum.com:50002",
            "X1.Raptoreum.com:50002",
            "x1.raptoreum.com.:50002",
            "X1.RAPTOREUM.COM.:50002",
        ] {
            assert_eq!(shipped_pin(spelling), Some(x1.1), "{spelling}");
            assert_eq!(normalize_server(spelling), x1.0, "{spelling}");
        }
        assert_eq!(
            shipped_pin("x1.raptoreum.com:50001"),
            None,
            "the port counts"
        );
        // Through the policy: another spelling meets the shipped key, and a
        // first use under one spelling pins every spelling.
        let dir = temp_dir("spelling");
        let pins = ElectrumPins::open(&dir);
        let other = if x1.1 == KEY_A { KEY_B } else { KEY_A };
        assert!(matches!(
            pins.check("X1.Raptoreum.com.", 50002, other),
            Err(CertRefused::Changed { ref server, .. }) if server == x1.0
        ));
        pins.check("X1.Raptoreum.com.", 50002, x1.1)
            .expect("shipped key");
        pins.check("Example.ORG.", 50002, KEY_A).expect("first use");
        assert!(pins.check("example.org", 50002, KEY_B).is_err());
        let f = load(&dir).unwrap();
        assert_eq!(f.pins[0].server, "example.org:50002");
        assert!(trust_new(&dir, "EXAMPLE.org.:50002", KEY_B).unwrap());
        pins.check("example.org", 50002, KEY_B)
            .expect("trusted under another spelling");
        // A hand-typed line is read in the same spelling; two spellings of
        // one server are a second line (damaged).
        let f = parse(&format!("pin Example.ORG.:1 {KEY_A} 2026-11-24\n")).unwrap();
        assert_eq!(f.pins[0].server, "example.org:1");
        assert!(
            parse(&format!(
                "pin example.org:1 {KEY_A} 2026-11-24\npin EXAMPLE.org:1 {KEY_A} 2026-11-24\n"
            ))
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_fingerprint_groups_the_first_16() {
        assert_eq!(short_fingerprint(KEY_A), "f2dd 0d6e bc5d 8a0d");
    }

    #[test]
    fn file_store_records_first_use_refuses_a_change_and_trusts_on_request() {
        let dir = temp_dir("rule");
        let pins = ElectrumPins::open(&dir);
        assert!(!pin_path(&dir).exists());
        pins.check("example.org", 50002, KEY_A).expect("first use");
        let f = load(&dir).unwrap();
        assert_eq!(f.pins.len(), 1);
        assert_eq!(f.pins[0].server, "example.org:50002");
        assert_eq!(f.pins[0].spki_sha256, KEY_A);
        pins.check("example.org", 50002, KEY_A).expect("same key");
        let err = pins.check("example.org", 50002, KEY_B).unwrap_err();
        assert!(matches!(err, CertRefused::Changed { .. }), "{err:?}");
        let f = load(&dir).unwrap();
        assert_eq!(
            f.refusals(),
            vec![Refusal {
                server: "example.org:50002".into(),
                old: KEY_A.into(),
                new: KEY_B.into(),
            }]
        );
        // A trust for a key the confirm step didn't show changes nothing.
        assert!(!trust_new(&dir, "example.org:50002", KEY_A).unwrap());
        assert!(trust_new(&dir, "example.org:50002", KEY_B).unwrap());
        pins.check("example.org", 50002, KEY_B)
            .expect("trusted key");
        assert!(
            pins.check("example.org", 50002, KEY_A).is_err(),
            "old key now refused"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pinned_key_coming_back_clears_the_refusal() {
        let dir = temp_dir("back");
        let pins = ElectrumPins::open(&dir);
        pins.check("h", 1, KEY_A).unwrap();
        assert!(pins.check("h", 1, KEY_B).is_err());
        assert_eq!(load(&dir).unwrap().refused.len(), 1);
        pins.check("h", 1, KEY_A).unwrap();
        assert!(load(&dir).unwrap().refused.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shipped_fingerprints_act_as_the_pin_until_trusted() {
        let (server, shipped) = crate::CURATED_ELECTRUM_PINS[0];
        let (host, port) = server.rsplit_once(':').unwrap();
        let port: u16 = port.parse().unwrap();
        let other = if shipped == KEY_A { KEY_B } else { KEY_A };
        let dir = temp_dir("shipped");
        let pins = ElectrumPins::open(&dir);
        pins.check(host, port, shipped)
            .expect("the shipped key matches");
        let err = pins.check(host, port, other).unwrap_err();
        assert_eq!(
            err,
            CertRefused::Changed {
                server: server.into(),
                pinned: shipped.into(),
                seen: other.into(),
            }
        );
        assert!(trust_new(&dir, server, other).unwrap());
        pins.check(host, port, other)
            .expect("trusted over the shipped one");
        // In memory, the same rule.
        let mem = ElectrumPins::in_memory();
        assert!(mem.check(host, port, other).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_are_atomic_and_leave_no_temp_file() {
        let dir = temp_dir("atomic");
        let pins = ElectrumPins::open(&dir);
        pins.check("a.example", 50002, KEY_A).unwrap();
        pins.check("b.example", 50002, KEY_B).unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![PIN_FILE.to_string()],
            "only the live file remains"
        );
        let text = std::fs::read_to_string(pin_path(&dir)).unwrap();
        assert_eq!(parse(&text).unwrap().pins.len(), 2);
        // A stale temp file from a crashed write is ignored by the loader.
        std::fs::write(dir.join(format!("{PIN_FILE}.tmp-1")), "garbage").unwrap();
        assert_eq!(load(&dir).unwrap().pins.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_is_never_overwritten_and_fails_closed() {
        let dir = temp_dir("damaged");
        let junk = "pin example.org:50002 not-hex 2026-11-24\n";
        std::fs::write(pin_path(&dir), junk).unwrap();
        assert!(matches!(load(&dir), Err(PinStoreError::Damaged(_))));
        let pins = ElectrumPins::open(&dir);
        let err = pins.check("example.org", 50002, KEY_A).unwrap_err();
        assert!(matches!(err, CertRefused::PinsDamaged { .. }), "{err:?}");
        // Shipped fingerprints still apply.
        let (server, shipped) = crate::CURATED_ELECTRUM_PINS[0];
        let (host, port) = server.rsplit_once(':').unwrap();
        pins.check(host, port.parse().unwrap(), shipped)
            .expect("shipped key");
        assert!(trust_new(&dir, "example.org:50002", KEY_A).is_err());
        assert_eq!(
            std::fs::read_to_string(pin_path(&dir)).unwrap(),
            junk,
            "left as is"
        );
        for bad in [
            "pin a:1 short 2026-11-24\n",
            "pin a:x f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659 2026-11-24\n",
            "nope a:1 f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659 2026-11-24\n",
            "pin a:1 F2DD0D6EBC5D8A0D23227E0ACEF5CF49A3D1668C7E126D63234874DC916BC659 2026-11-24\n",
            "pin a:1 f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659 24-11-2026\n",
            "pin a:1 f2dd0d6ebc5d8a0d23227e0acef5cf49a3d1668c7e126d63234874dc916bc659\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        std::fs::write(pin_path(&dir), [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(load(&dir), Err(PinStoreError::Damaged(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusal_sentences_are_plain_and_recognisable() {
        let changed = CertRefused::Changed {
            server: "x1.raptoreum.com:50002".into(),
            pinned: KEY_A.into(),
            seen: KEY_B.into(),
        };
        let s = refusal_sentence(&changed);
        assert_eq!(
            s,
            "The certificate of x1.raptoreum.com:50002 changed, so the wallet doesn't use this server: the server may have a new key, or someone may be intercepting the connection"
        );
        assert!(is_refusal_message(&s));
        let damaged = CertRefused::PinsDamaged {
            server: "a:1".into(),
            seen: KEY_A.into(),
        };
        assert!(is_refusal_message(&refusal_sentence(&damaged)));
        assert!(!is_refusal_message(
            "electrum fast restore: completeness not cross-checked"
        ));
    }
}
