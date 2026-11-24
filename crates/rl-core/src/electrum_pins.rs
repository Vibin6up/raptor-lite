//! The Electrum TLS pin store: trust on first use per server (P6-V31,
//! Michael 11-22; PLAN §5.11).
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
//! - the pin a server is held to is its `pin` line, else the fingerprint the
//!   app ships for it ([`crate::CURATED_ELECTRUM_PINS`]);
//! - no pin at all: the key is recorded (first use) and the connection goes on;
//! - the same key: the connection goes on;
//! - another key: refused ([`rl_electrum::CertRefused::Changed`]) and noted
//!   as a `refused` line, which Settings → Network shows with its "Trust the
//!   new certificate" action ([`trust_new`], after a confirm step).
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
    /// `host:port` as dialed.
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
    /// The pin it is held to (recorded or shipped), lowercase 64-hex.
    pub old: String,
    /// The key it offered instead, lowercase 64-hex.
    pub new: String,
}

/// The shipped fingerprint for `server`, if it is a curated server.
#[must_use]
pub fn shipped_pin(server: &str) -> Option<&'static str> {
    crate::CURATED_ELECTRUM_PINS
        .iter()
        .find(|(s, _)| *s == server)
        .map(|(_, p)| *p)
}

impl PinFile {
    fn pin(&self, server: &str) -> Option<&PinEntry> {
        self.pins.iter().find(|e| e.server == server)
    }

    fn refusal(&self, server: &str) -> Option<&PinEntry> {
        self.refused.iter().find(|e| e.server == server)
    }

    /// The pin `server` is held to: its recorded pin, else the shipped one.
    #[must_use]
    pub fn effective_pin(&self, server: &str) -> Option<String> {
        self.pin(server)
            .map(|e| e.spki_sha256.clone())
            .or_else(|| shipped_pin(server).map(str::to_string))
    }

    /// Every refused server with the pin it is held to, by server name.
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

    /// Apply the trust-on-first-use rule for `server` offering `seen`;
    /// returns the decision and whether the file changed.
    fn decide(&mut self, server: &str, seen: &str, today: &str) -> (Result<(), CertRefused>, bool) {
        match self.effective_pin(server) {
            Some(pinned) if pinned == seen => {
                // The pinned key is back: a stale refusal goes.
                let before = self.refused.len();
                self.refused.retain(|e| e.server != server);
                (Ok(()), self.refused.len() != before)
            }
            Some(pinned) => {
                let changed = match self.refused.iter_mut().find(|e| e.server == server) {
                    Some(e) if e.spki_sha256 == seen => false,
                    Some(e) => {
                        e.spki_sha256 = seen.to_string();
                        e.date = today.to_string();
                        true
                    }
                    None => {
                        self.refused.push(PinEntry {
                            server: server.to_string(),
                            spki_sha256: seen.to_string(),
                            date: today.to_string(),
                        });
                        true
                    }
                };
                (
                    Err(CertRefused::Changed {
                        server: server.to_string(),
                        pinned,
                        seen: seen.to_string(),
                    }),
                    changed,
                )
            }
            None => {
                self.pins.push(PinEntry {
                    server: server.to_string(),
                    spki_sha256: seen.to_string(),
                    date: today.to_string(),
                });
                self.refused.retain(|e| e.server != server);
                (Ok(()), true)
            }
        }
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
        if list.iter().any(|e| e.server == *server) {
            return Err(format!(
                "line {n}: a second {kind} line for the same server"
            ));
        }
        list.push(PinEntry {
            server: (*server).to_string(),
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
        }
    }

    /// The same rule, kept in memory (shipped fingerprints included).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            backing: Backing::Memory(Mutex::new(PinFile::default())),
        }
    }
}

impl TlsPins for ElectrumPins {
    fn check(&self, host: &str, port: u16, spki_sha256: &str) -> Result<(), CertRefused> {
        let server = format!("{host}:{port}");
        let today = today_utc();
        match &self.backing {
            Backing::Memory(m) => {
                let mut file = m.lock().unwrap_or_else(|p| p.into_inner());
                file.decide(&server, spki_sha256, &today).0
            }
            Backing::File(data_dir) => {
                let _guard = PIN_FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                match load(data_dir) {
                    Ok(mut file) => {
                        let (decision, changed) = file.decide(&server, spki_sha256, &today);
                        if changed && let Err(e) = save(data_dir, &file) {
                            // The decision stands for this connection; the
                            // next run decides again from the old file.
                            tracing::warn!("electrum pins: {e}");
                        }
                        decision
                    }
                    // Damaged (G16 rule): nothing is written; the shipped
                    // fingerprints still apply; no pin → refused.
                    Err(_) => match shipped_pin(&server) {
                        Some(p) if p == spki_sha256 => Ok(()),
                        Some(p) => Err(CertRefused::Changed {
                            server,
                            pinned: p.to_string(),
                            seen: spki_sha256.to_string(),
                        }),
                        None => Err(CertRefused::PinsDamaged {
                            server,
                            seen: spki_sha256.to_string(),
                        }),
                    },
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
    fn shipped_fingerprints_are_64_lowercase_hex_one_per_curated_server() {
        // No gap: every curated server ships a fingerprint (fetched
        // 2026-11-24, both reachable). A future gap would be named in the
        // CURATED_ELECTRUM_PINS comment and listed here.
        const NAMED_GAPS: &[&str] = &[];
        for server in crate::CURATED_ELECTRUM_SERVERS {
            let n = crate::CURATED_ELECTRUM_PINS
                .iter()
                .filter(|(s, _)| s == server)
                .count();
            if NAMED_GAPS.contains(server) {
                assert_eq!(n, 0, "{server} is a named gap");
            } else {
                assert_eq!(n, 1, "{server} needs exactly one shipped fingerprint");
            }
        }
        for (server, pin) in crate::CURATED_ELECTRUM_PINS {
            assert!(
                crate::CURATED_ELECTRUM_SERVERS.contains(server),
                "{server} isn't curated"
            );
            assert!(is_hex64(pin), "{server}: {pin} isn't 64 lowercase hex");
        }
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
