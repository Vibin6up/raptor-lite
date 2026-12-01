//! `dumpwallet` file parser (spec 13 §"HD wallets and dumps", PLAN §6.9).
//!
//! Parses the exact line format Raptoreum Core's `src/wallet/rpcdump.cpp`
//! `DumpWallet` emits (develop@458a069 — the generated vectors under
//! `test-vectors/dumpwallet/` are captured from the cached reference
//! binary):
//!
//! ```text
//! # Wallet dump created by Raptoreum Core <build>
//! # * Created on <ISO-8601>
//! # * Best block at time of backup was <height> (<hash>| (missing block hash)),
//! #   mined on <ISO-8601>| (missing block time)
//! <blank>
//! [# mnemonic: <words>]                 \
//! [# mnemonic passphrase: <passphrase>]  |  HD block — present only when the
//! [# HD seed: <hex>]                    |  wallet has an HD chain; each line
//! [# extended private masterkey: <xprv>]|  is in this exact order, a blank
//! [# extended public masterkey: <xpub>] /   line after the passphrase/seed/
//! [# external chain counter: <N>          \  xpub and after every counter pair
//!  # internal chain counter: <N>]          |
//! [# WARNING: ACCOUNT <i> IS MISSING!]    /
//! <WIF> <ISO-8601> label=<name>|reserve=1|change=1 # addr=<addr>[ hdkeypath=<path>]
//! ...
//! <script hex> <ISO-8601|0> script=1 # addr=<addr>
//! ...
//! <blank>
//! # End of dump
//! ```
//!
//! Every malformed line is a **typed error carrying its 1-based line
//! number** — this module never panics on input bytes (AGENTS rule 5) and
//! never puts secret material (WIFs, seeds, words, keys) in an error
//! message (rule 8; `Debug` impls below are redacted accordingly).
//!
//! Two entry points:
//! - [`parse_dumpwallet`] — pure structural parse (no network parameters,
//!   no WIF decoding, no key math). This is the fuzz target's surface:
//!   every input yields either a [`DumpFile`] or an [`ImportError`].
//! - [`import_dump`] — the importer: additionally decodes every WIF for
//!   `params`, verifies each line's `# addr=` against the decoded key,
//!   cross-checks the four HD lines against each other, ingests the truly
//!   imported (non-HD-derived) keys into B2's imported pseudo-account, and
//!   computes the birthday / labels / scan ranges carried in the
//!   [`ImportResult`] B4-1 persists (B3 itself never opens the sqlite
//!   store).
//!
//! P6-W1: the parsed secrets live in `Zeroizing` storage — every
//! `DumpKey.wif`, and `HdSection`'s `passphrase` / `seed` / `xprv`, wipe
//! themselves when the `DumpFile` (or its section) drops.

use std::collections::BTreeMap;

use bitcoin::bip32::{Xpriv, Xpub};
use secp256k1::{Secp256k1, SecretKey};
use zeroize::Zeroizing;

use crate::keys::{ImportedAccount, Keychain, MAX_DERIVATION_INDEX, Mnemonic};
use rl_primitives::address::{Address, wif_parse};
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::Params;

use super::birthday::{birthday_from_times, parse_iso8601};
use super::errors::ImportError;

// ---------------------------------------------------------------------------
// Line model
// ---------------------------------------------------------------------------

/// Every line class the dump format has (order is display order, not
/// parse order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LineKind {
    /// `# Wallet dump created by Raptoreum Core …`
    HeaderVersion,
    /// `# * Created on …`
    HeaderCreatedOn,
    /// `# * Best block at time of backup was …`
    HeaderBestBlock,
    /// `#   mined on …`
    HeaderMinedOn,
    /// `# mnemonic: …`
    Mnemonic,
    /// `# mnemonic passphrase: …`
    MnemonicPassphrase,
    /// `# HD seed: …`
    HdSeed,
    /// `# extended private masterkey: …`
    XprvMaster,
    /// `# extended public masterkey: …`
    XpubMaster,
    /// `# external chain counter: …`
    ExternalCounter,
    /// `# internal chain counter: …`
    InternalCounter,
    /// `# WARNING: ACCOUNT … IS MISSING!`
    AccountMissing,
    /// A WIF key line.
    Key,
    /// A `script=1` watch-only script line.
    Script,
    /// `# End of dump`
    EndOfDump,
    /// An empty line.
    Blank,
}

impl std::fmt::Display for LineKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            LineKind::HeaderVersion => "header-version",
            LineKind::HeaderCreatedOn => "header-created",
            LineKind::HeaderBestBlock => "header-best-block",
            LineKind::HeaderMinedOn => "header-mined",
            LineKind::Mnemonic => "mnemonic",
            LineKind::MnemonicPassphrase => "mnemonic-passphrase",
            LineKind::HdSeed => "hd-seed",
            LineKind::XprvMaster => "xprv-master",
            LineKind::XpubMaster => "xpub-master",
            LineKind::ExternalCounter => "ext-counter",
            LineKind::InternalCounter => "int-counter",
            LineKind::AccountMissing => "account-missing",
            LineKind::Key => "wif-key",
            LineKind::Script => "script",
            LineKind::EndOfDump => "end-of-dump",
            LineKind::Blank => "blank",
        };
        write!(f, "{s}")
    }
}

/// Per-file line-type table — the vector tests compare it against the
/// independently generated manifest.
#[derive(Debug, Clone, Default)]
pub struct LineCounts(BTreeMap<LineKind, u32>);

impl LineCounts {
    #[inline]
    pub fn count(&self, k: LineKind) -> u32 {
        self.0.get(&k).copied().unwrap_or(0)
    }

    #[inline]
    pub fn add(&mut self, k: LineKind) {
        *self.0.entry(k).or_insert(0) += 1;
    }

    #[inline]
    pub fn as_map(&self) -> &BTreeMap<LineKind, u32> {
        &self.0
    }
}

impl PartialEq for LineCounts {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for LineCounts {}

/// The four header comment lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpHeader {
    /// Everything after `# Wallet dump created by Raptoreum Core `.
    pub version: String,
    /// `# * Created on <ISO>` → unix seconds.
    pub created_on: i64,
    /// `# * Best block at time of backup was <h> (…)` — -1 for a missing
    /// tip.
    pub best_block_height: i64,
    /// The best-block hash, or `None` when the line says `(missing block
    /// hash)`.
    pub best_block_hash: Option<String>,
    /// `#   mined on <ISO>` → unix seconds, or `None` for `(missing block
    /// time)`.
    pub best_block_time: Option<i64>,
}

/// The middle token of a key line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMarker {
    /// `label=<name>` — an address-book entry (the value may be empty;
    /// percent-decoded per Core's `EncodeDumpString`).
    Label,
    /// `reserve=1` — still in the key pool.
    Reserve,
    /// `change=1` — not in the address book nor the pool (change keys and
    /// unlabelled generated keys).
    Change,
}

/// One key line: `<WIF> <ISO> <marker> # addr=<addr>[ hdkeypath=<path>]`.
#[derive(Clone, PartialEq, Eq)]
pub struct DumpKey {
    /// The WIF-encoded private key (secret — `Debug` prints only its
    /// length, AGENTS rule 8; P6-W1: stored `Zeroizing`, wiped on drop).
    pub wif: Zeroizing<String>,
    /// Key creation time, unix seconds (drives the birthday).
    pub time: i64,
    pub marker: KeyMarker,
    /// Decoded label; `Some` iff [`KeyMarker::Label`] (may be the empty
    /// string — Core writes `label=` for empty-name address-book entries).
    pub label: Option<String>,
    /// The `# addr=` value. Must equal the decoded key's P2PKH — enforced
    /// by [`import_dump`].
    pub address: String,
    /// The `hdkeypath` suffix, e.g. `m/44'/200'/0'/0/0`. `Some` marks an
    /// HD-derived key (covered by the mnemonic restore); `None` marks a
    /// truly imported key (ingested into B2's pseudo-account).
    pub hd_keypath: Option<String>,
    /// 1-based line number (for precise typed errors).
    pub line: usize,
}

impl std::fmt::Debug for DumpKey {
    /// Redacted: the WIF is a private key — only its length is printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DumpKey")
            .field("wif_len", &self.wif.len())
            .field("time", &self.time)
            .field("marker", &self.marker)
            .field("label", &self.label)
            .field("address", &self.address)
            .field("hd_keypath", &self.hd_keypath)
            .field("line", &self.line)
            .finish()
    }
}

/// One script line: `<script hex> <ISO|0> script=1 # addr=<addr>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpScript {
    /// The script bytes.
    pub script: Vec<u8>,
    /// Creation time — `None` when Core wrote `0` (no script metadata).
    pub time: Option<i64>,
    /// The `# addr=` value (the P2SH address of the script — verified by
    /// [`import_dump`]).
    pub address: String,
    /// 1-based line number.
    pub line: usize,
}

/// One pair of chain-counter lines — the exact scan range for one BIP44
/// account (spec 13: "chain counters give the exact scan range").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DumpCounters {
    /// `# external chain counter: N` — external keys `0..N` exist.
    pub external: u32,
    /// `# internal chain counter: N` — internal keys `0..N` exist.
    pub internal: u32,
}

/// The HD block of the dump (absent for legacy wallets). P6-W1: `passphrase`,
/// `seed` and `xprv` are `Zeroizing` — erased when the section (or the
/// enclosing `DumpFile`) drops; `mnemonic` erases through its own `Drop`.
#[derive(Clone)]
pub struct HdSection {
    /// `# mnemonic:` — validated via B2's `Mnemonic` (its `Debug` is
    /// redacted).
    pub mnemonic: Mnemonic,
    /// `# mnemonic passphrase:` (may be empty — Core's default).
    pub passphrase: Zeroizing<String>,
    /// `# HD seed:` decoded (16–64 bytes, BIP32's 128–512-bit range).
    pub seed: Zeroizing<Vec<u8>>,
    /// `# extended private masterkey:` (secret — redacted `Debug` below).
    pub xprv: Zeroizing<String>,
    /// `# extended public masterkey:` (public material).
    pub xpub: String,
    /// One entry per counter pair, in file order (one per account).
    pub accounts: Vec<DumpCounters>,
    /// Accounts Core flagged `# WARNING: ACCOUNT <i> IS MISSING!`.
    pub missing_accounts: Vec<u32>,
    /// 1-based line numbers (for precise typed errors from
    /// [`import_dump`]).
    pub mnemonic_line: usize,
    pub passphrase_line: usize,
    pub seed_line: usize,
    pub xprv_line: usize,
    pub xpub_line: usize,
}

impl std::fmt::Debug for HdSection {
    /// Redacted: mnemonic words, passphrase, seed bytes and the xprv are
    /// secrets — only lengths and the public xpub are printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HdSection")
            .field("mnemonic_words", &self.mnemonic.word_count())
            .field("passphrase_len", &self.passphrase.len())
            .field("seed_len", &self.seed.len())
            .field("xprv_len", &self.xprv.len())
            .field("xpub", &self.xpub)
            .field("accounts", &self.accounts)
            .field("missing_accounts", &self.missing_accounts)
            .finish()
    }
}

/// The fully parsed dump.
#[derive(Clone)]
pub struct DumpFile {
    pub header: DumpHeader,
    /// `None` for legacy (non-HD) wallets.
    pub hd: Option<HdSection>,
    /// All key lines, in file order (Core sorts by creation time).
    pub keys: Vec<DumpKey>,
    /// All script lines, in file order.
    pub scripts: Vec<DumpScript>,
    /// The line-type table (vector-test oracle input).
    pub line_counts: LineCounts,
}

impl std::fmt::Debug for DumpFile {
    /// Redacted transitively: keys print their WIF length only.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DumpFile")
            .field("header", &self.header)
            .field("hd", &self.hd)
            .field("keys", &self.keys)
            .field("scripts", &self.scripts)
            .field("line_counts", &self.line_counts)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Structural parse
// ---------------------------------------------------------------------------

/// Parse a whole dumpwallet byte buffer. Typed error (with 1-based line
/// number) on any deviation; never a panic. This is the fuzz surface:
/// every input yields either a [`DumpFile`] or an [`ImportError`].
pub fn parse_dumpwallet(bytes: &[u8]) -> Result<DumpFile, ImportError> {
    let text = std::str::from_utf8(bytes).map_err(|e| ImportError::InvalidUtf8 {
        offset: e.valid_up_to(),
    })?;
    parse_dump(text)
}

/// Parse a UTF-8 dump string (same contract as [`parse_dumpwallet`]).
pub fn parse_dump(text: &str) -> Result<DumpFile, ImportError> {
    Parser {
        lines: text.lines().map(String::from).collect(),
        pos: 0,
        phase: Phase::Header,
        header_step: 0,
        header: None,
        hd: None,
        hd_stage: 0,
        pending_ext: None,
        keys: Vec::new(),
        scripts: Vec::new(),
        counts: LineCounts::default(),
    }
    .run()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Lines 1–4: the four header comments.
    Header,
    /// The optional HD block; keys begin at the first non-comment line.
    HdOrKeys,
    /// Key lines and script-hex lines (in Core's order: keys first, then
    /// watch-only scripts) until the `# End of dump` terminator.
    Keys,
    /// After `# End of dump` — only blanks may remain.
    End,
}

struct Parser {
    lines: Vec<String>,
    pos: usize,
    phase: Phase,
    /// 0–3 within [`Phase::Header`].
    header_step: usize,
    header: Option<DumpHeader>,
    hd: Option<HdSection>,
    /// Order index within the HD block: 0 mnemonic → 1 passphrase →
    /// 2 seed → 3 xprv → 4 xpub → 5+ counters/warnings/end.
    hd_stage: usize,
    /// A pending `# external chain counter:` awaiting its internal pair.
    pending_ext: Option<u32>,
    keys: Vec<DumpKey>,
    scripts: Vec<DumpScript>,
    counts: LineCounts,
}

impl Parser {
    fn run(mut self) -> Result<DumpFile, ImportError> {
        while self.pos < self.lines.len() {
            let line_no = self.pos + 1;
            let line = self.lines[self.pos].clone();
            self.pos += 1;
            self.classify(line_no, &line)?;
        }
        if self.phase != Phase::End {
            return Err(ImportError::MalformedLine {
                line: self.lines.len() + 1,
                detail: "missing `# End of dump` terminator".into(),
            });
        }
        let header = self.header.ok_or_else(|| ImportError::MalformedLine {
            line: 1,
            detail: "header missing".into(),
        })?;
        Ok(DumpFile {
            header,
            hd: self.hd,
            keys: self.keys,
            scripts: self.scripts,
            line_counts: self.counts,
        })
    }

    fn classify(&mut self, line_no: usize, line: &str) -> Result<(), ImportError> {
        if line.is_empty() {
            self.counts.add(LineKind::Blank);
            return Ok(());
        }
        match self.phase {
            Phase::Header => self.header_line(line_no, line),
            Phase::HdOrKeys => self.hd_or_keys_line(line_no, line),
            Phase::Keys => self.key_line(line_no, line),
            Phase::End => Err(ImportError::MalformedLine {
                line: line_no,
                detail: "content after `# End of dump`".into(),
            }),
        }
    }

    // -- phase: header -------------------------------------------------------

    fn header_line(&mut self, line_no: usize, line: &str) -> Result<(), ImportError> {
        match self.header_step {
            0 => match line.strip_prefix("# Wallet dump created by Raptoreum Core ") {
                Some(rest) if !rest.is_empty() => {
                    self.counts.add(LineKind::HeaderVersion);
                    self.header = Some(DumpHeader {
                        version: rest.to_string(),
                        created_on: 0,
                        best_block_height: 0,
                        best_block_hash: None,
                        best_block_time: None,
                    });
                    self.header_step = 1;
                    Ok(())
                }
                _ => Err(bad(
                    line_no,
                    "expected the `# Wallet dump created by Raptoreum Core …` header",
                )),
            },
            1 => match line.strip_prefix("# * Created on ") {
                Some(rest) => {
                    let Some(h) = self.header.as_mut() else {
                        return Err(bad(line_no, "internal: header missing before this line"));
                    };
                    h.created_on = parse_iso8601(rest).map_err(|_| {
                        ts_err(line_no, rest, "not a YYYY-MM-DDTHH:MM:SSZ timestamp")
                    })?;
                    self.counts.add(LineKind::HeaderCreatedOn);
                    self.header_step = 2;
                    Ok(())
                }
                None => Err(bad(line_no, "expected the `# * Created on …` line")),
            },
            2 => match line.strip_prefix("# * Best block at time of backup was ") {
                Some(rest) => {
                    let (height, hash) = parse_best_block(rest, line_no)?;
                    let Some(h) = self.header.as_mut() else {
                        return Err(bad(line_no, "internal: header missing before this line"));
                    };
                    h.best_block_height = height;
                    h.best_block_hash = hash;
                    self.counts.add(LineKind::HeaderBestBlock);
                    self.header_step = 3;
                    Ok(())
                }
                None => Err(bad(
                    line_no,
                    "expected the `# * Best block at time of backup was …` line",
                )),
            },
            _ => match line.strip_prefix("#   mined on ") {
                Some(rest) => {
                    let time = if rest == "(missing block time)" {
                        None
                    } else {
                        Some(parse_iso8601(rest).map_err(|_| {
                            ts_err(line_no, rest, "not a YYYY-MM-DDTHH:MM:SSZ timestamp")
                        })?)
                    };
                    let Some(h) = self.header.as_mut() else {
                        return Err(bad(line_no, "internal: header missing before this line"));
                    };
                    h.best_block_time = time;
                    self.phase = Phase::HdOrKeys;
                    self.counts.add(LineKind::HeaderMinedOn);
                    Ok(())
                }
                None => Err(bad(line_no, "expected the `#   mined on …` line")),
            },
        }
    }

    // -- phase: HD block / keys ----------------------------------------------

    fn hd_or_keys_line(&mut self, line_no: usize, line: &str) -> Result<(), ImportError> {
        if line.starts_with('#') {
            return self.hd_comment(line_no, line);
        }
        // The first non-comment line: keys begin.
        self.phase = Phase::Keys;
        self.key_line(line_no, line)
    }

    /// What the HD block expects next, for error messages.
    fn hd_expectation(&self) -> &'static str {
        match self.hd_stage {
            0 => "`# mnemonic:`",
            1 => "`# mnemonic passphrase:`",
            2 => "`# HD seed:`",
            3 => "`# extended private masterkey:`",
            4 => "`# extended public masterkey:`",
            _ => "a `# external chain counter:` line",
        }
    }

    fn hd_comment(&mut self, line_no: usize, line: &str) -> Result<(), ImportError> {
        if let Some(rest) = line.strip_prefix("# mnemonic: ") {
            if self.hd_stage != 0 {
                return Err(bad(line_no, "second `# mnemonic:` line"));
            }
            let mnemonic = Mnemonic::from_words(rest).map_err(|e| ImportError::Mnemonic {
                line: line_no,
                detail: e.to_string(),
            })?;
            self.hd = Some(HdSection {
                mnemonic,
                passphrase: Zeroizing::new(String::new()),
                seed: Zeroizing::new(Vec::new()),
                xprv: Zeroizing::new(String::new()),
                xpub: String::new(),
                accounts: Vec::new(),
                missing_accounts: Vec::new(),
                mnemonic_line: line_no,
                passphrase_line: 0,
                seed_line: 0,
                xprv_line: 0,
                xpub_line: 0,
            });
            self.hd_stage = 1;
            self.counts.add(LineKind::Mnemonic);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# mnemonic passphrase: ") {
            let hd = hd_at_stage(self, line_no, 1)?;
            hd.passphrase = Zeroizing::new(rest.to_string());
            hd.passphrase_line = line_no;
            self.hd_stage = 2;
            self.counts.add(LineKind::MnemonicPassphrase);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# HD seed: ") {
            let hd = hd_at_stage(self, line_no, 2)?;
            let seed = hex_decode(rest, line_no, "HD seed")?;
            if !(16..=64).contains(&seed.len()) {
                return Err(ImportError::Seed {
                    line: line_no,
                    detail: format!(
                        "seed is {} bytes; BIP32 allows 128–512 bits (16–64 bytes)",
                        seed.len()
                    ),
                });
            }
            hd.seed = Zeroizing::new(seed);
            hd.seed_line = line_no;
            self.hd_stage = 3;
            self.counts.add(LineKind::HdSeed);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# extended private masterkey: ") {
            let hd = hd_at_stage(self, line_no, 3)?;
            rest.parse::<Xpriv>().map_err(|e| ImportError::XKey {
                line: line_no,
                detail: e.to_string(),
            })?;
            hd.xprv = Zeroizing::new(rest.to_string());
            hd.xprv_line = line_no;
            self.hd_stage = 4;
            self.counts.add(LineKind::XprvMaster);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# extended public masterkey: ") {
            let hd = hd_at_stage(self, line_no, 4)?;
            rest.parse::<Xpub>().map_err(|e| ImportError::XKey {
                line: line_no,
                detail: e.to_string(),
            })?;
            hd.xpub = rest.to_string();
            hd.xpub_line = line_no;
            self.hd_stage = 5;
            self.counts.add(LineKind::XpubMaster);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# external chain counter: ") {
            if self.hd_stage < 5 || self.pending_ext.is_some() {
                return Err(bad(line_no, "external chain counter out of place"));
            }
            self.pending_ext = Some(counter_value(rest, line_no)?);
            self.counts.add(LineKind::ExternalCounter);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# internal chain counter: ") {
            let n = counter_value(rest, line_no)?;
            let ext = self.pending_ext.take().ok_or_else(|| {
                bad(
                    line_no,
                    "internal chain counter without a preceding external one",
                )
            })?;
            let hd = hd_at_stage(self, line_no, 5)?;
            hd.accounts.push(DumpCounters {
                external: ext,
                internal: n,
            });
            self.counts.add(LineKind::InternalCounter);
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix("# WARNING: ACCOUNT ") {
            if self.hd_stage < 5 {
                return Err(bad(line_no, "WARNING line out of place"));
            }
            let rest = rest
                .strip_suffix(" IS MISSING!")
                .ok_or_else(|| bad(line_no, "malformed `# WARNING: ACCOUNT … IS MISSING!` line"))?;
            let n = parse_u32(rest, line_no, "account index")?;
            if let Some(hd) = self.hd.as_mut() {
                hd.missing_accounts.push(n);
            }
            self.counts.add(LineKind::AccountMissing);
            return Ok(());
        }
        if line == "# End of dump" {
            if self.pending_ext.is_some() {
                return Err(bad(
                    line_no,
                    "external chain counter without a matching internal one",
                ));
            }
            self.phase = Phase::End;
            self.counts.add(LineKind::EndOfDump);
            return Ok(());
        }
        Err(bad(
            line_no,
            &format!(
                "unrecognised comment line (expected {})",
                self.hd_expectation()
            ),
        ))
    }

    // -- phase: keys ---------------------------------------------------------

    /// A non-comment line of the keys section. Core's `importwallet` gate is
    /// mirrored exactly: `DecodeSecret(first token)` first — a WIF with a valid
    /// base58check checksum wins — and only a non-WIF hex token falls through
    /// to a script line (`IsHex(first token)`). The dispatch must not use the
    /// `script=1` marker: labels are URL-encoded so a marker can never appear
    /// in a WIF line, but a hex script can share every character class with a
    /// WIF, and the checksum is what Core relies on to tell them apart.
    fn key_line(&mut self, line_no: usize, line: &str) -> Result<(), ImportError> {
        if line.starts_with('#') {
            if line == "# End of dump" {
                if self.pending_ext.is_some() {
                    return Err(bad(
                        line_no,
                        "external chain counter without a matching internal one",
                    ));
                }
                self.phase = Phase::End;
                self.counts.add(LineKind::EndOfDump);
                return Ok(());
            }
            return Err(bad(line_no, "unrecognised comment line in the key section"));
        }
        let first = line.split(' ').next().unwrap_or("");
        if wif_shape_ok(first) {
            self.keys.push(parse_key_line(line_no, line)?);
            self.counts.add(LineKind::Key);
            return Ok(());
        }
        if !first.is_empty()
            && first.len().is_multiple_of(2)
            && first.bytes().all(|b| b.is_ascii_hexdigit())
        {
            self.scripts.push(parse_script_line(line_no, line)?);
            self.counts.add(LineKind::Script);
            return Ok(());
        }
        Err(ImportError::Wif {
            line: line_no,
            detail: "first token is neither a WIF nor an even-length hex script".into(),
        })
    }
}

/// `hd` at exactly `want` stage, or a typed order error.
fn hd_at_stage(p: &mut Parser, line_no: usize, want: usize) -> Result<&mut HdSection, ImportError> {
    if p.hd_stage != want {
        return Err(bad(
            line_no,
            &format!("out-of-order HD line (expected {})", p.hd_expectation()),
        ));
    }
    let Some(hd) = p.hd.as_mut() else {
        return Err(bad(
            line_no,
            "internal: hd section missing after the mnemonic line",
        ));
    };
    Ok(hd)
}

fn bad(line_no: usize, detail: &str) -> ImportError {
    ImportError::MalformedLine {
        line: line_no,
        detail: detail.to_string(),
    }
}

fn ts_err(line_no: usize, ts: &str, detail: &str) -> ImportError {
    ImportError::Timestamp {
        line: line_no,
        ts: ts.to_string(),
        detail: detail.to_string(),
    }
}

/// `# * Best block at time of backup was <h> (<hash>| (missing block hash)),`
/// tail → (height, hash).
fn parse_best_block(rest: &str, line_no: usize) -> Result<(i64, Option<String>), ImportError> {
    let sp = rest
        .find(' ')
        .ok_or_else(|| bad(line_no, "best-block line: height missing"))?;
    let height = parse_signed_i64(&rest[..sp], line_no, "best-block height")?;
    let tail = &rest[sp + 1..];
    let inner = tail
        .strip_prefix("(")
        .and_then(|t| t.strip_suffix("),"))
        .ok_or_else(|| {
            bad(
                line_no,
                "best-block line: expected `(<hash>),` after the height",
            )
        })?;
    if inner == "missing block hash" {
        return Ok((height, None));
    }
    if inner.len() != 64 || !inner.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad(
            line_no,
            "best-block line: hash is not 64 hex characters",
        ));
    }
    Ok((height, Some(inner.to_string())))
}

/// A signed decimal integer (optional leading `-`, digits only) bounded so
/// no overflow path exists.
fn parse_signed_i64(s: &str, line_no: usize, what: &str) -> Result<i64, ImportError> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad(
            line_no,
            &format!("{what}: `{s}` is not a signed integer"),
        ));
    }
    if digits.len() > 18 {
        return Err(bad(line_no, &format!("{what}: too large")));
    }
    match s.parse::<i64>() {
        Ok(v) => Ok(v),
        Err(_) => Err(bad(line_no, &format!("{what}: out of range"))),
    }
}

/// A non-negative decimal integer (digits only, no sign, ≤ u32).
fn parse_u32(s: &str, line_no: usize, what: &str) -> Result<u32, ImportError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad(
            line_no,
            &format!("{what}: `{s}` is not a non-negative integer"),
        ));
    }
    if s.len() > 9 {
        return Err(bad(line_no, &format!("{what}: too large for u32")));
    }
    match s.parse::<u32>() {
        Ok(v) => Ok(v),
        Err(_) => Err(bad(line_no, &format!("{what}: out of range"))),
    }
}

/// Counter value for a chain-counter line (typed error variant carries the
/// line number).
///
/// P6-X62: a counter past [`MAX_DERIVATION_INDEX`] is out of range, the
/// same refusal as one past `u32`. The restored wallet seeds its scan range
/// from the counter, and the wallet never derives that far (a Core keypool
/// is 1,000 keys); before the cap the watch set derived every address up to
/// it.
fn counter_value(s: &str, line_no: usize) -> Result<u32, ImportError> {
    let v = parse_u32(s, line_no, "chain counter")?;
    if v > MAX_DERIVATION_INDEX {
        return Err(bad(line_no, "chain counter: out of range"));
    }
    Ok(v)
}

/// Even-length hex → bytes (typed error on non-ASCII, odd length / non-hex).
fn hex_decode(s: &str, line_no: usize, what: &str) -> Result<Vec<u8>, ImportError> {
    // Non-ASCII first: a multi-byte character can hold an even byte count
    // and would otherwise panic the byte-indexed slice below on a char
    // boundary (P6-G08, Fable 042). The detail names the problem, never
    // the content (rule 8).
    if !s.is_ascii() {
        return Err(ImportError::Seed {
            line: line_no,
            detail: format!("{what}: non-ASCII characters"),
        });
    }
    if s.is_empty() || !s.len().is_multiple_of(2) {
        return Err(ImportError::Seed {
            line: line_no,
            detail: format!("{what}: empty or odd-length hex"),
        });
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| ImportError::Seed {
                line: line_no,
                detail: format!("{what}: non-hex byte"),
            })
        })
        .collect()
}

/// One hex nibble; callers gate on `is_ascii_hexdigit` first.
fn hex_nibble(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    }
}

/// Decode Core's `EncodeDumpString` percent-escapes: bytes ≤ 32, ≥ 128 and
/// `%` itself travel as `%XX`; everything else is literal.
fn decode_dump_string(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
        {
            out.push(hex_nibble(b[i + 1]) * 16 + hex_nibble(b[i + 2]));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse one key line (see module docs for the shape).
fn parse_key_line(line_no: usize, line: &str) -> Result<DumpKey, ImportError> {
    let sp1 = line
        .find(' ')
        .ok_or_else(|| bad(line_no, "key line: WIF missing"))?;
    let wif = &line[..sp1];
    if !is_base58(wif) {
        return Err(ImportError::Wif {
            line: line_no,
            detail: "not base58 characters (or empty)".into(),
        });
    }
    let rest = &line[sp1 + 1..];
    let sp2 = rest
        .find(' ')
        .ok_or_else(|| bad(line_no, "key line: timestamp missing"))?;
    let ts = &rest[..sp2];
    let time = parse_iso8601(ts)
        .map_err(|_| ts_err(line_no, ts, "not a YYYY-MM-DDTHH:MM:SSZ timestamp"))?;
    let rest = &rest[sp2 + 1..];
    let sp3 = rest
        .find(' ')
        .ok_or_else(|| bad(line_no, "key line: marker missing"))?;
    let marker_token = &rest[..sp3];
    let (marker, label) = match marker_token.strip_prefix("label=") {
        Some(l) => (KeyMarker::Label, Some(decode_dump_string(l))),
        None if marker_token == "reserve=1" => (KeyMarker::Reserve, None),
        None if marker_token == "change=1" => (KeyMarker::Change, None),
        None => {
            return Err(bad(
                line_no,
                &format!("marker `{marker_token}` is not label=… | reserve=1 | change=1"),
            ));
        }
    };
    let rest = &rest[sp3 + 1..];
    let addr_rest = rest.strip_prefix("# addr=").ok_or_else(|| {
        bad(
            line_no,
            "key line: expected `# addr=<address>` after the marker",
        )
    })?;
    let (addr, hd_keypath) = match addr_rest.split_once(" hdkeypath=") {
        Some((a, path)) => {
            if path.is_empty() || !path.starts_with("m/") {
                return Err(bad(line_no, "hdkeypath is not of the form `m/…`"));
            }
            (a, Some(path.to_string()))
        }
        None => (addr_rest, None),
    };
    if addr.is_empty() || addr.contains(' ') {
        return Err(bad(line_no, "bad `# addr=` value on the key line"));
    }
    Ok(DumpKey {
        wif: Zeroizing::new(wif.to_string()),
        time,
        marker,
        label,
        address: addr.to_string(),
        hd_keypath,
        line: line_no,
    })
}

/// Parse one script line: `<hex> <ISO|0> script=1 # addr=<addr>`.
fn parse_script_line(line_no: usize, line: &str) -> Result<DumpScript, ImportError> {
    let sp1 = line
        .find(' ')
        .ok_or_else(|| bad(line_no, "script line: hex missing"))?;
    let hex = &line[..sp1];
    if hex.is_empty() || !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(bad(line_no, "script line: not even-length hex"));
    }
    let script = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| bad(line_no, "script line: non-hex byte"))?;
    let rest = &line[sp1 + 1..];
    let sp2 = rest
        .find(' ')
        .ok_or_else(|| bad(line_no, "script line: time missing"))?;
    let t = &rest[..sp2];
    let time = if t == "0" {
        None
    } else {
        Some(
            parse_iso8601(t)
                .map_err(|_| ts_err(line_no, t, "not a YYYY-MM-DDTHH:MM:SSZ timestamp"))?,
        )
    };
    let rest = &rest[sp2 + 1..];
    let sp3 = rest
        .find(' ')
        .ok_or_else(|| bad(line_no, "script line: `script=1` missing"))?;
    if &rest[..sp3] != "script=1" {
        return Err(bad(
            line_no,
            &format!("marker `{}` is not `script=1`", &rest[..sp3]),
        ));
    }
    let addr_rest = rest[sp3 + 1..]
        .strip_prefix("# addr=")
        .ok_or_else(|| bad(line_no, "script line: expected `# addr=<address>`"))?;
    if addr_rest.is_empty() || addr_rest.contains(' ') {
        return Err(bad(line_no, "bad `# addr=` value on the script line"));
    }
    Ok(DumpScript {
        script,
        time,
        address: addr_rest.to_string(),
        line: line_no,
    })
}

fn is_base58(s: &str) -> bool {
    const ALPHABET: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    !s.is_empty() && s.bytes().all(|b| ALPHABET.as_bytes().contains(&b))
}

/// Base58-decode `s` (leading `'1'`s → leading zero bytes). `None` on a
/// non-alphabet character.
fn base58_decode_to_bytes(s: &str) -> Option<Vec<u8>> {
    let mut acc: Vec<u8> = Vec::new(); // big-endian, empty == 0
    for c in s.bytes() {
        // Bitcoin base58 digit values (ALPHABET skips 0, O, I, l):
        // 1-9 → 0-8, A-H → 9-16, J-N → 17-21, P-Z → 22-32,
        // a-k → 33-43, m-z → 44-57.
        let d = match c {
            b'1'..=b'9' => c - b'1',
            b'A'..=b'H' => c - b'A' + 9,
            b'J'..=b'N' => c - b'J' + 17,
            b'P'..=b'Z' => c - b'P' + 22,
            b'a'..=b'k' => c - b'a' + 33,
            b'm'..=b'z' => c - b'm' + 44,
            _ => return None,
        } as u64;
        let mut carry = d;
        for b in acc.iter_mut().rev() {
            let v = (*b as u64) * 58 + carry;
            *b = (v & 0xff) as u8;
            carry = v >> 8;
        }
        while carry > 0 {
            acc.insert(0, (carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let zeros = s.bytes().take_while(|&b| b == b'1').count();
    let mut out = vec![0u8; zeros];
    out.extend_from_slice(&acc);
    Some(out)
}

/// Core's `DecodeSecret` gate, params-free: base58check-decodes to a
/// 37- or 38-byte payload (WIF prefix + 32-byte key + [0x01 flag] + 4-byte
/// checksum). The network prefix itself is checked later by `wif_parse`
/// with params — this only decides WIF-vs-script routing in the structural
/// parse.
fn wif_shape_ok(s: &str) -> bool {
    let Some(data) = base58_decode_to_bytes(s) else {
        return false;
    };
    if data.len() < 5 || data.len() != 37 && data.len() != 38 {
        return false;
    }
    let split = data.len() - 4;
    let digest = sha256d(&data[..split]);
    data[split..] == digest[..4]
}

/// Double SHA-256 (the base58check digest) — reuses the frozen primitives helper.
fn sha256d(b: &[u8]) -> [u8; 32] {
    rl_primitives::hash::sha256d(b)
}

// ---------------------------------------------------------------------------
// Importer: parse + decode + ingest
// ---------------------------------------------------------------------------

/// An address-book entry B4-1 writes through B1's store API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressLabel {
    pub address: String,
    pub label: String,
}

/// Structural import result (PLAN §6.9 / card contract): B4-1 persists it
/// via B1's store API at restore time. **B3 does not open the sqlite
/// file** — this struct is the whole hand-off.
#[derive(Clone)]
pub struct ImportResult {
    /// Labels for the address book (`label=` values paired with their
    /// `# addr=` addresses), in file order.
    pub labels: Vec<AddressLabel>,
    /// Exact scan ranges from the chain-counter lines (one per account);
    /// empty for legacy (non-HD) files.
    pub scan_ranges: Vec<DumpCounters>,
    /// Earliest key-creation time − 1 day; `None` = full history (no
    /// timestamps in the file).
    pub birthday: Option<i64>,
    /// The HD restore material (mnemonic + passphrase + seed + master
    /// keys) — `None` for legacy files. B4-1 feeds the mnemonic into B2's
    /// key layer.
    pub hd: Option<HdSection>,
    /// Truly imported WIF keys, already ingested into B2's imported
    /// pseudo-account. A line carrying `hdkeypath=` is skipped (covered by
    /// the mnemonic restore) only when the restored seed provably
    /// regenerates it — the HD block exists, the path has the default
    /// account shape `m/44'/<coin>'/0'/{0,1}/<index>`, and the derived
    /// leaf has the same public key; everything else is ingested here
    /// (card P3-H10, Fable F1: restore keeps every key).
    pub imported: ImportedAccount,
    /// Watch-only script lines (`script=1`), carried for B4-1.
    pub scripts: Vec<DumpScript>,
    /// Restore warning lines (card P3-H10, Fable F6): one per account Core
    /// flagged `# WARNING: ACCOUNT <i> IS MISSING!` ("Core reported account
    /// N missing") and, when script lines are present, the count of P2SH
    /// scripts this wallet version cannot restore. User-safe: account
    /// numbers and counts only. B4-1 carries them into the CLI result
    /// (`WalletInfo.warnings`).
    pub warnings: Vec<String>,
}

impl std::fmt::Debug for ImportResult {
    /// Redacted: the HD section prints lengths only; the imported account's
    /// Debug is B2's redacted one.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportResult")
            .field("labels", &self.labels)
            .field("scan_ranges", &self.scan_ranges)
            .field("birthday", &self.birthday)
            .field("hd", &self.hd)
            .field("imported", &self.imported)
            .field("scripts", &self.scripts)
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// The full import: parse the dump, decode every WIF for `params`, verify
/// each line's `# addr=`, cross-check the HD lines, ingest imported keys,
/// and assemble the [`ImportResult`] (labels / scan ranges / birthday + HD
/// material).
pub fn import_dump(bytes: &[u8], params: &Params) -> Result<ImportResult, ImportError> {
    let file = parse_dumpwallet(bytes)?;
    // The birthday's time set: every key line's timestamp plus every
    // script line that carries one.
    let mut times: Vec<i64> = Vec::new();
    for key in &file.keys {
        times.push(key.time);
    }
    for sc in &file.scripts {
        if let Some(t) = sc.time {
            times.push(t);
        }
    }
    import_file(&file, params, &times)
}

/// The shared ingest half of every importer (P7-W1b): decode every WIF
/// for `params`, verify each key's `# addr=`, cross-check the HD block,
/// ingest the keys the restored mnemonic does not cover, and assemble the
/// [`ImportResult`] from a parsed [`DumpFile`] (either source). `times` is
/// the creation-time set driving the birthday — the dump passes its lines'
/// times; the wallet.dat reader passes its keymeta times (`1` = unknown
/// excluded).
pub(crate) fn import_file(
    file: &DumpFile,
    params: &Params,
    times: &[i64],
) -> Result<ImportResult, ImportError> {
    let mut imported = ImportedAccount::new();
    let mut labels = Vec::new();
    let secp = Secp256k1::new();

    // HD cross-checks (only when present): the four HD lines must agree
    // with each other — mnemonic(+passphrase) → seed → master xprv → xpub.
    // `seed_keychain` keeps the seed-derived keychain for the per-key
    // coverage check below (card P3-H10, Fable F1).
    let mut seed_keychain: Option<Keychain> = None;
    if let Some(hd) = &file.hd {
        let file_xprv: Xpriv =
            hd.xprv
                .parse()
                .map_err(|e: bitcoin::bip32::Error| ImportError::XKey {
                    line: hd.xprv_line,
                    detail: e.to_string(),
                })?;
        let want_network = crate::keys::network_kind(params);
        if file_xprv.network != want_network {
            return Err(ImportError::XKey {
                line: hd.xprv_line,
                detail: format!(
                    "master xprv is a {kind:?} key; the wallet is {chain}",
                    kind = file_xprv.network,
                    chain = params.chain
                ),
            });
        }
        let from_mnemonic = Keychain::from_mnemonic(&hd.mnemonic, hd.passphrase.as_str(), params)
            .map_err(|e| ImportError::Mnemonic {
            line: hd.mnemonic_line,
            detail: e.to_string(),
        })?;
        if from_mnemonic.xprv() != file_xprv {
            return Err(ImportError::XKey {
                line: hd.xprv_line,
                detail: "extended private masterkey does not match the mnemonic-derived master"
                    .into(),
            });
        }
        let from_seed = Keychain::from_seed(&hd.seed, params).map_err(|e| ImportError::Seed {
            line: hd.seed_line,
            detail: e.to_string(),
        })?;
        if from_seed.xprv() != file_xprv {
            return Err(ImportError::Seed {
                line: hd.seed_line,
                detail: "HD seed does not match the mnemonic-derived seed".into(),
            });
        }
        let file_xpub: Xpub =
            hd.xpub
                .parse()
                .map_err(|e: bitcoin::bip32::Error| ImportError::XKey {
                    line: hd.xpub_line,
                    detail: e.to_string(),
                })?;
        if file_xpub != from_seed.xpub() {
            return Err(ImportError::XKey {
                line: hd.xpub_line,
                detail: "extended public masterkey does not match the mnemonic-derived master"
                    .into(),
            });
        }
        seed_keychain = Some(from_seed);
    }

    for key in &file.keys {
        // Decode the WIF for this network (typed; no material echoed).
        let (payload, compressed) =
            wif_parse(key.wif.as_str(), params).map_err(|e| ImportError::Wif {
                line: key.line,
                detail: e.to_string(),
            })?;
        let key32: [u8; 32] = payload
            .as_slice()
            .try_into()
            .map_err(|_| ImportError::Wif {
                line: key.line,
                detail: "WIF payload is not 32 key bytes".into(),
            })?;
        let secret = SecretKey::from_slice(&key32).map_err(|_| ImportError::Wif {
            line: key.line,
            detail: "invalid key scalar (zero or out of range)".into(),
        })?;
        // The `# addr=` value must be this key's P2PKH, per the WIF's own
        // compression flag (Core stores imported keys in that form).
        let pk = secp256k1::PublicKey::from_secret_key(&secp, &secret);
        let ser: &[u8] = if compressed {
            &pk.serialize()
        } else {
            &pk.serialize_uncompressed()
        };
        let expected = Address::p2pkh(Hash160::from_stored(hash160(ser))).display(params);
        if expected != key.address {
            return Err(ImportError::AddressMismatch { line: key.line });
        }
        // Label → address book (B4-1 writes it).
        if let Some(label) = key.label.as_deref()
            && !label.is_empty()
        {
            labels.push(AddressLabel {
                address: key.address.clone(),
                label: label.to_string(),
            });
        }
        // Card P3-H10 (Fable F1): a key with an `hdkeypath` is skipped
        // only when the restored mnemonic provably covers it — the HD
        // block exists, the path has the default-account shape
        // `m/44'/<coin>'/0'/{0,1}/<index>`, and the leaf derived from the
        // restored seed has the same public key (compressed — `pk` above
        // is the compressed point of this WIF's scalar). P6-G08 (Fable
        // 067): the coverage test therefore applies ONLY to compressed
        // WIFs — an uncompressed WIF lives on a different address that
        // the seed never regenerates, so it is never covered and is
        // always ingested (the old point comparison matched across forms
        // and wrongly skipped it). Anything else — another account, a
        // non-BIP44 path, no HD block, a key the seed cannot regenerate
        // — is ingested: restore keeps every key.
        let covered = if compressed {
            seed_keychain.as_ref().and_then(|kc| {
                key.hd_keypath
                    .as_deref()
                    .and_then(|path| default_account_leaf(path, params.bip44_coin_type))
                    .and_then(|(internal, index)| kc.pubkey_at(0, internal, index).ok())
                    .map(|derived| derived == pk)
            })
        } else {
            None
        };
        if covered != Some(true) {
            imported
                .ingest(&key32, compressed)
                .map_err(|e| ImportError::Wif {
                    line: key.line,
                    detail: e.to_string(),
                })?;
        }
    }

    for sc in &file.scripts {
        // The `# addr=` value must be the P2SH address of the script.
        let expected = Address::p2sh(Hash160::from_stored(hash160(&sc.script))).display(params);
        if expected != sc.address {
            return Err(ImportError::ScriptAddressMismatch { line: sc.line });
        }
    }

    let scan_ranges = file
        .hd
        .as_ref()
        .map(|h| h.accounts.clone())
        .unwrap_or_default();

    // Fable F6 / card P3-H10 decision 2: restore warning lines for what
    // this wallet version cannot carry — accounts Core flagged missing,
    // and P2SH script lines (v0 has no P2SH). B4-1 surfaces them in the
    // CLI result (`WalletInfo.warnings`).
    let mut warnings = Vec::new();
    if let Some(hd) = &file.hd {
        for n in &hd.missing_accounts {
            warnings.push(format!("Core reported account {n} missing"));
        }
    }
    if !file.scripts.is_empty() {
        warnings.push(format!(
            "{} P2SH scripts not restored (v0 has no P2SH)",
            file.scripts.len()
        ));
    }

    Ok(ImportResult {
        labels,
        scan_ranges,
        birthday: birthday_from_times(times),
        hd: file.hd.clone(),
        imported,
        scripts: file.scripts.clone(),
        warnings,
    })
}

/// Card P3-H10 (Fable F1): parse an `hdkeypath` value as the
/// default-account leaf shape `m/44'/<coin>'/0'/{0,1}/<index>` — returns
/// `(internal chain, index)`. Any other value (wrong coin, another
/// account, hardened leaf steps, a non-numeric index, …) returns
/// `None`: the restored seed cannot be assumed to cover the key, so the
/// importer keeps it instead of skipping it. Core writes the `'`
/// hardened suffix (develop@458a069 `rpcdump.cpp`, e.g.
/// `m/44'/200'/0'/1/320`).
fn default_account_leaf(path: &str, coin: u32) -> Option<(bool, u32)> {
    let segs: Vec<&str> = path.split('/').collect();
    if segs.len() != 6 {
        return None;
    }
    if segs[0] != "m" || segs[1] != "44'" || segs[3] != "0'" {
        return None;
    }
    if segs[2] != format!("{coin}'") {
        return None;
    }
    let internal = match segs[4] {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let index = segs[5].parse::<u32>().ok()?;
    if index >= 0x8000_0000 {
        return None;
    }
    Some((internal, index))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::birthday::DAY_SECONDS;
    use super::*;
    use rl_primitives::address::wif_encode;
    use rl_primitives::network::Params;

    /// The classic BIP39 128-bit zero-entropy vector.
    const M12: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    /// The four header lines (shared by every test dump) plus the trailing
    /// blank line Core emits after them.
    fn header() -> String {
        let mut s = String::new();
        for l in [
            "# Wallet dump created by Raptoreum Core v2.0.04.01-unk",
            "# * Created on 2026-10-29T05:00:00Z",
            "# * Best block at time of backup was 0 (9a685f3d5201c30013268d19837e82e4c7b2c2e0d2b9a8f7e6d5c4b3a2918076),",
            "#   mined on 2018-06-01T00:00:00Z",
            "",
        ] {
            s.push_str(l);
            s.push('\n');
        }
        s
    }

    /// WIF + the P2PKH address of its key (per the compression flag) —
    /// computed the same way `import_dump` does, so generated dumps are
    /// always internally consistent.
    fn wif_pair(key: [u8; 32], compressed: bool) -> (String, String) {
        let wif = wif_encode(&key, compressed, &Params::MAINNET);
        let secp = Secp256k1::new();
        let secret = SecretKey::from_slice(&key).expect("test scalar is valid");
        let pk = secp256k1::PublicKey::from_secret_key(&secp, &secret);
        let ser: &[u8] = if compressed {
            &pk.serialize()
        } else {
            &pk.serialize_uncompressed()
        };
        (
            wif,
            Address::p2pkh(Hash160::from_stored(hash160(ser))).display(&Params::MAINNET),
        )
    }

    /// A valid HD dump: mnemonic (12-word vector), empty passphrase,
    /// matching seed/xprv/xpub (derived via B2), one counter pair, three
    /// key lines (all imported under F1: the two keyed ones are synthetic
    /// keys the seed cannot regenerate), one script line.
    fn hd_dump() -> String {
        let m = Mnemonic::from_words(M12).expect("fixed vector");
        let kc = Keychain::from_mnemonic(&m, "", &Params::MAINNET).expect("derive");
        let xprv = kc.xprv().to_string();
        let xpub = kc.xpub().to_string();
        let seed_hex: String = m.seed("").iter().map(|b| format!("{b:02x}")).collect();
        let (w1, a1) = wif_pair([1u8; 32], true);
        let (w2, a2) = wif_pair([2u8; 32], true);
        let (w3, a3) = wif_pair([3u8; 32], true);
        // 22-byte P2SH-ish script: OP_0, PUSH20, 20 bytes of 0x07
        let mut script: Vec<u8> = vec![0x00, 0x14];
        script.extend([7u8; 20]);
        let script_hex: String = script.iter().map(|b| format!("{b:02x}")).collect();
        let saddr = Address::p2sh(Hash160::from_stored(hash160(&script))).display(&Params::MAINNET);
        let mut out = String::new();
        out.push_str(&header());
        out.push_str(&format!("# mnemonic: {}\n", m.words().as_str()));
        out.push_str("# mnemonic passphrase: \n");
        out.push('\n');
        out.push_str(&format!("# HD seed: {seed_hex}\n"));
        out.push('\n');
        out.push_str(&format!("# extended private masterkey: {xprv}\n"));
        out.push_str(&format!("# extended public masterkey: {xpub}\n"));
        out.push('\n');
        out.push_str("# external chain counter: 6\n");
        out.push_str("# internal chain counter: 1\n");
        out.push('\n');
        out.push_str(&format!(
            "{w1} 2026-10-01T00:00:00Z label=t%20one # addr={a1} hdkeypath=m/44'/200'/0'/0/5\n"
        ));
        out.push_str(&format!(
            "{w2} 2026-09-15T12:30:00Z reserve=1 # addr={a2} hdkeypath=m/44'/200'/0'/0/0\n"
        ));
        out.push_str(&format!("{w3} 2026-08-01T00:00:00Z change=1 # addr={a3}\n"));
        out.push('\n');
        out.push_str(&format!(
            "{script_hex} 2026-07-01T00:00:00Z script=1 # addr={saddr}\n"
        ));
        out.push('\n');
        out.push_str("# End of dump\n");
        out
    }

    /// Replace the 1-based line `n` with `f` applied to it.
    fn replace_nth_line(text: &str, n: usize, f: impl Fn(&str) -> String) -> String {
        text.lines()
            .enumerate()
            .map(|(i, l)| if i + 1 == n { f(l) } else { l.to_string() })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hd_dump_parses_and_imports() {
        let dump = hd_dump();
        let f = parse_dumpwallet(dump.as_bytes()).expect("parse");
        assert_eq!(f.header.version, "v2.0.04.01-unk");
        assert_eq!(
            f.header.created_on,
            parse_iso8601("2026-10-29T05:00:00Z").unwrap()
        );
        assert_eq!(f.header.best_block_height, 0);
        assert_eq!(
            f.header.best_block_time,
            Some(parse_iso8601("2018-06-01T00:00:00Z").unwrap())
        );
        let hd = f.hd.as_ref().expect("hd section");
        assert_eq!(hd.mnemonic.word_count(), 12);
        assert!(hd.passphrase.is_empty());
        assert_eq!(hd.seed.len(), 64);
        assert_eq!(
            hd.accounts,
            vec![DumpCounters {
                external: 6,
                internal: 1
            }]
        );
        assert!(hd.missing_accounts.is_empty());
        assert_eq!(f.keys.len(), 3);
        assert_eq!(f.keys[0].marker, KeyMarker::Label);
        assert_eq!(f.keys[0].label.as_deref(), Some("t one"));
        assert_eq!(f.keys[1].marker, KeyMarker::Reserve);
        assert_eq!(f.keys[2].marker, KeyMarker::Change);
        assert!(f.keys[2].hd_keypath.is_none());
        assert_eq!(f.scripts.len(), 1);
        assert_eq!(
            f.scripts[0].time,
            Some(parse_iso8601("2026-07-01T00:00:00Z").unwrap())
        );
        // line-type table
        let c = &f.line_counts;
        assert_eq!(c.count(LineKind::HeaderVersion), 1);
        assert_eq!(c.count(LineKind::HeaderCreatedOn), 1);
        assert_eq!(c.count(LineKind::HeaderBestBlock), 1);
        assert_eq!(c.count(LineKind::HeaderMinedOn), 1);
        assert_eq!(c.count(LineKind::Mnemonic), 1);
        assert_eq!(c.count(LineKind::MnemonicPassphrase), 1);
        assert_eq!(c.count(LineKind::HdSeed), 1);
        assert_eq!(c.count(LineKind::XprvMaster), 1);
        assert_eq!(c.count(LineKind::XpubMaster), 1);
        assert_eq!(c.count(LineKind::ExternalCounter), 1);
        assert_eq!(c.count(LineKind::InternalCounter), 1);
        assert_eq!(c.count(LineKind::Key), 3);
        assert_eq!(c.count(LineKind::Script), 1);
        assert_eq!(c.count(LineKind::EndOfDump), 1);

        let r = import_dump(dump.as_bytes(), &Params::MAINNET).expect("import");
        assert_eq!(
            r.scan_ranges,
            vec![DumpCounters {
                external: 6,
                internal: 1
            }]
        );
        // earliest = 2026-07-01 (the script line) → minus one day
        assert_eq!(
            r.birthday,
            Some(parse_iso8601("2026-07-01T00:00:00Z").unwrap() - DAY_SECONDS)
        );
        assert_eq!(r.labels.len(), 1);
        assert_eq!(r.labels[0].label, "t one");
        // F1 (card P3-H10): the two keys carrying `hdkeypath` have the
        // default-account shape, BUT they are synthetic keys the restored
        // seed cannot regenerate (their pubkeys don't match the derived
        // leaves), so they are imported, not skipped — restore keeps every
        // key. Only a key the seed actually regenerates would be skipped
        // (covered by the `import_vectors` integration test).
        assert_eq!(r.imported.len(), 3);
        assert!(r.hd.is_some());
        assert_eq!(r.scripts.len(), 1);
    }

    #[test]
    fn legacy_dump_imports_all_keys() {
        let (w1, a1) = wif_pair([1u8; 32], true);
        let (w2, a2) = wif_pair([2u8; 32], false); // uncompressed WIF
        let mut out = String::new();
        out.push_str(&header());
        out.push_str(&format!(
            "{w1} 2026-10-01T00:00:00Z label=old # addr={a1}\n"
        ));
        out.push_str(&format!("{w2} 2026-09-01T00:00:00Z change=1 # addr={a2}\n"));
        out.push('\n');
        out.push_str("# End of dump\n");
        let dump = out;

        let f = parse_dumpwallet(dump.as_bytes()).expect("parse");
        assert!(f.hd.is_none(), "no HD block");
        assert_eq!(f.keys.len(), 2);
        let r = import_dump(dump.as_bytes(), &Params::MAINNET).expect("import");
        assert_eq!(r.imported.len(), 2, "no hdkeypath → both ingested");
        assert_eq!(
            r.birthday,
            Some(parse_iso8601("2026-09-01T00:00:00Z").unwrap() - DAY_SECONDS)
        );
        assert_eq!(
            r.labels,
            vec![AddressLabel {
                address: a1,
                label: "old".into()
            }]
        );
        assert!(r.scan_ranges.is_empty());
        assert!(r.hd.is_none());
    }

    #[test]
    fn empty_wallet_dump() {
        let mut out = String::new();
        out.push_str(&header());
        out.push_str("# End of dump\n");
        let dump = out;
        let f = parse_dumpwallet(dump.as_bytes()).expect("parse");
        assert!(f.keys.is_empty() && f.scripts.is_empty() && f.hd.is_none());
        let r = import_dump(dump.as_bytes(), &Params::MAINNET).expect("import");
        assert_eq!(r.birthday, None, "no timestamps → full history");
    }

    #[test]
    fn hd_order_enforced() {
        // swap mnemonic ↔ passphrase → passphrase arrives at stage 0
        let mut ls: Vec<String> = hd_dump().lines().map(String::from).collect();
        let mn = ls
            .iter()
            .position(|l| l.starts_with("# mnemonic: "))
            .unwrap();
        let pp = ls
            .iter()
            .position(|l| l.starts_with("# mnemonic passphrase:"))
            .unwrap();
        let tmp = ls[mn].clone();
        ls[mn] = ls[pp].clone();
        ls[pp] = tmp;
        assert!(matches!(
            parse_dumpwallet(ls.join("\n").as_bytes()),
            Err(ImportError::MalformedLine { .. })
        ));
        // skip the passphrase line entirely → seed at stage 1
        let ls: Vec<String> = hd_dump()
            .lines()
            .filter(|l| !l.starts_with("# mnemonic passphrase:"))
            .map(String::from)
            .collect();
        assert!(matches!(
            parse_dumpwallet(ls.join("\n").as_bytes()),
            Err(ImportError::MalformedLine { .. })
        ));
    }

    #[test]
    fn counter_pairs_must_alternate() {
        let m = Mnemonic::from_words(M12).expect("fixed vector");
        let kc = Keychain::from_mnemonic(&m, "", &Params::MAINNET).expect("derive");
        let xprv = kc.xprv().to_string();
        let xpub = kc.xpub().to_string();
        let mut out = String::new();
        out.push_str(&header());
        out.push_str(&format!("# mnemonic: {}\n", m.words().as_str()));
        out.push_str("# mnemonic passphrase: \n");
        out.push('\n');
        out.push_str(&format!("# HD seed: {}\n", "aa".repeat(32)));
        out.push('\n');
        out.push_str(&format!("# extended private masterkey: {xprv}\n"));
        out.push_str(&format!("# extended public masterkey: {xpub}\n"));
        out.push('\n');
        out.push_str("# external chain counter: 5\n");
        out.push_str("# external chain counter: 6\n");
        out.push('\n');
        out.push_str("# End of dump\n");
        let dump = out;
        assert!(matches!(
            parse_dumpwallet(dump.as_bytes()),
            Err(ImportError::MalformedLine { line, .. }) if line >= 1
        ));
    }

    /// P6-X62: a chain counter past the derivation cap is out of range (the
    /// restored wallet would seed its scan range from it); the cap itself
    /// and a real keypool's counters still restore.
    #[test]
    fn a_chain_counter_past_the_derivation_cap_is_out_of_range() {
        let base = hd_dump();
        let line = base
            .lines()
            .position(|l| l.starts_with("# external chain counter:"))
            .unwrap()
            + 1;
        for (ext, int) in [(MAX_DERIVATION_INDEX + 1, 1), (6, MAX_DERIVATION_INDEX + 1)] {
            let dump = base
                .replace(
                    "# external chain counter: 6\n",
                    &format!("# external chain counter: {ext}\n"),
                )
                .replace(
                    "# internal chain counter: 1\n",
                    &format!("# internal chain counter: {int}\n"),
                );
            match parse_dumpwallet(dump.as_bytes()) {
                Err(ImportError::MalformedLine { line: l, detail }) => {
                    let want = if ext > 6 { line } else { line + 1 };
                    assert_eq!(l, want, "the counter's own line");
                    assert_eq!(detail, "chain counter: out of range");
                }
                Err(e) => panic!("({ext}, {int}): unexpected error {e}"),
                Ok(_) => panic!("({ext}, {int}): parsed"),
            }
        }
        let at_cap = base.replace(
            "# external chain counter: 6\n",
            &format!("# external chain counter: {MAX_DERIVATION_INDEX}\n"),
        );
        let r = import_dump(at_cap.as_bytes(), &Params::MAINNET).expect("import");
        assert_eq!(
            r.scan_ranges,
            vec![DumpCounters {
                external: MAX_DERIVATION_INDEX,
                internal: 1
            }]
        );
    }

    #[test]
    fn malformed_lines_are_typed_with_line_numbers() {
        let base = hd_dump();
        let lines: Vec<&str> = base.lines().collect();
        let l = |prefix: &str| -> usize {
            lines.iter().position(|l| l.starts_with(prefix)).unwrap() + 1
        };
        let key_line = lines
            .iter()
            .position(|x| x.contains("label=t%20one"))
            .unwrap()
            + 1;

        // 1. missing terminator (file ends on the blank line before it)
        let no_end = base.replace("# End of dump\n", "");
        assert!(matches!(
            parse_dumpwallet(no_end.as_bytes()),
            Err(ImportError::MalformedLine { line, .. }) if line == lines.len()
        ));
        // 2. content after end
        let after_end = format!("{base}\n# surprise\n");
        assert!(matches!(
            parse_dumpwallet(after_end.as_bytes()),
            Err(ImportError::MalformedLine { line, .. }) if line == lines.len() + 2
        ));
        // 3. bad WIF checksum (flip the last base58 char of the WIF token)
        let corrupt = replace_nth_line(&base, key_line, |x| {
            let wif_end = x.find(' ').unwrap();
            let mut v: Vec<char> = x.chars().collect();
            let idx = wif_end - 1;
            v[idx] = if v[idx] == 'z' { 'y' } else { 'z' };
            v.into_iter().collect()
        });
        match import_dump(corrupt.as_bytes(), &Params::MAINNET) {
            Err(ImportError::Wif { line, .. }) | Err(ImportError::MalformedLine { line, .. }) => {
                assert_eq!(line, key_line);
            }
            other => panic!("expected a line-{key_line} error, got {other:?}"),
        }
        // 4. bad timestamp on the first key line
        let bad_ts = replace_nth_line(&base, key_line, |x| {
            x.replacen("2026-10-01T00:00:00Z", "2026-13-40T99:99:99Z", 1)
        });
        assert!(matches!(
            parse_dumpwallet(bad_ts.as_bytes()),
            Err(ImportError::Timestamp { line, .. }) if line == key_line
        ));
        // 5. unknown marker
        let bad_marker = replace_nth_line(&base, key_line, |x| {
            x.replacen("label=t%20one", "pool=1", 1)
        });
        assert!(matches!(
            parse_dumpwallet(bad_marker.as_bytes()),
            Err(ImportError::MalformedLine { line, .. }) if line == key_line
        ));
        // 6. missing `# addr=`
        let no_addr = replace_nth_line(&base, key_line, |x| {
            x.split(" # addr=").next().unwrap().to_string()
        });
        assert!(matches!(
            parse_dumpwallet(no_addr.as_bytes()),
            Err(ImportError::MalformedLine { line, .. }) if line == key_line
        ));
        // 7. non-hex seed
        let bad_seed = replace_nth_line(&base, l("# HD seed: "), |x| format!("{x} zz"));
        assert!(matches!(
            parse_dumpwallet(bad_seed.as_bytes()),
            Err(ImportError::Seed { line, .. }) if line == l("# HD seed: ")
        ));
        // 8. non-UTF8
        let mut bad = base.into_bytes();
        bad.push(0xFF);
        assert!(matches!(
            parse_dumpwallet(&bad),
            Err(ImportError::InvalidUtf8 { .. })
        ));
        // 9. missing header
        assert!(matches!(
            parse_dumpwallet(b"# mnemonic: abandon\n# End of dump\n"),
            Err(ImportError::MalformedLine { line: 1, .. })
        ));
        // 10. wrong-network WIF (regtest key in a mainnet import)
        let reg = wif_encode(&[9u8; 32], true, &Params::REGTEST);
        let mut out = String::new();
        out.push_str(&header());
        out.push_str(&format!(
            "{reg} 2026-10-01T00:00:00Z change=1 # addr=Rxxxx\n"
        ));
        out.push('\n');
        out.push_str("# End of dump\n");
        assert!(matches!(
            import_dump(out.as_bytes(), &Params::MAINNET),
            Err(ImportError::Wif { line, .. }) if line >= 5
        ));
    }

    #[test]
    fn address_mismatch_is_typed() {
        // Corrupt the `# addr=` value of the truly imported key (the
        // change=1 line has no hdkeypath suffix).
        let base = hd_dump();
        let key_line = base.lines().position(|x| x.contains("change=1")).unwrap() + 1;
        let corrupted = replace_nth_line(&base, key_line, |x| {
            let addr_idx = x.rfind("# addr=").unwrap() + 7;
            let (pre, addr) = x.split_at(addr_idx);
            let mut av: Vec<char> = addr.chars().collect();
            let last = av.len() - 1;
            av[last] = if av[last] == '1' { '2' } else { '1' };
            format!("{pre}{}", av.into_iter().collect::<String>())
        });
        assert!(matches!(
            import_dump(corrupted.as_bytes(), &Params::MAINNET),
            Err(ImportError::AddressMismatch { line }) if line == key_line
        ));
    }

    #[test]
    fn script_address_mismatch_is_typed() {
        let base = hd_dump();
        let script_line = base.lines().position(|x| x.contains("script=1")).unwrap() + 1;
        let corrupted = replace_nth_line(&base, script_line, |x| {
            let addr_idx = x.rfind("# addr=").unwrap() + 7;
            let (pre, addr) = x.split_at(addr_idx);
            let mut av: Vec<char> = addr.chars().collect();
            let last = av.len() - 1;
            av[last] = if av[last] == '1' { '2' } else { '1' };
            format!("{pre}{}", av.into_iter().collect::<String>())
        });
        assert!(matches!(
            import_dump(corrupted.as_bytes(), &Params::MAINNET),
            Err(ImportError::ScriptAddressMismatch { line }) if line == script_line
        ));
    }

    #[test]
    fn hd_cross_checks_catch_corruption() {
        // xprv line from a different mnemonic → mismatch
        let other = Mnemonic::generate_core_default().expect("CSPRNG");
        let other_kc = Keychain::from_mnemonic(&other, "", &Params::MAINNET).expect("derive");
        let base = hd_dump();
        let xprv_line = base
            .lines()
            .position(|x| x.starts_with("# extended private masterkey:"))
            .unwrap()
            + 1;
        let corrupted = replace_nth_line(&base, xprv_line, |x| {
            let pre = x.split_once("masterkey: ").unwrap().0;
            format!("{pre}masterkey: {}", other_kc.xprv())
        });
        assert!(matches!(
            import_dump(corrupted.as_bytes(), &Params::MAINNET),
            Err(ImportError::XKey { line, .. }) if line == xprv_line
        ));
        // seed line from the other mnemonic → seed mismatch
        let base2 = hd_dump();
        let seed_line = base2
            .lines()
            .position(|x| x.starts_with("# HD seed:"))
            .unwrap()
            + 1;
        let other_seed_hex: String = other.seed("").iter().map(|b| format!("{b:02x}")).collect();
        let corrupted2 = replace_nth_line(&base2, seed_line, |x| {
            let pre = x.split_once("HD seed: ").unwrap().0;
            format!("{pre}HD seed: {other_seed_hex}")
        });
        assert!(matches!(
            import_dump(corrupted2.as_bytes(), &Params::MAINNET),
            Err(ImportError::Seed { line, .. }) if line == seed_line
        ));
    }

    #[test]
    fn debug_never_leaks_secrets() {
        let dump = hd_dump();
        let f = parse_dumpwallet(dump.as_bytes()).expect("parse");
        let dbg = format!("{f:?}");
        let r = import_dump(dump.as_bytes(), &Params::MAINNET).expect("import");
        let dbg_r = format!("{r:?}");
        // the mnemonic words
        assert!(!dbg.contains("abandon abandon"), "{dbg}");
        assert!(!dbg_r.contains("abandon abandon"), "{dbg_r}");
        // the xprv
        let xprv = f.hd.as_ref().unwrap().xprv.clone();
        assert!(!dbg.contains(xprv.as_str()), "{dbg}");
        assert!(!dbg_r.contains(xprv.as_str()), "{dbg_r}");
        // the WIFs
        for k in &f.keys {
            assert!(!dbg.contains(k.wif.as_str()));
            assert!(!dbg_r.contains(k.wif.as_str()));
        }
        // the seed hex (first 8 bytes)
        let seed_prefix: String =
            f.hd.as_ref()
                .unwrap()
                .seed
                .iter()
                .take(4)
                .map(|b| format!("{b:02x}"))
                .collect();
        assert!(!dbg.contains(&seed_prefix));
    }
}
